//! Headless accuracy test runner. See accuracy/README.md.
//!
//! Runs the GBEmulatorShootout ROMs in emulated time, compares the final frame with
//! the reference images, and reports every difference from accuracy/baseline.tsv.

use rboy::device::Device;
use rboy::{AudioPlayer, SerialCallback, SCREEN_H, SCREEN_W};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const CLOCKS_PER_SECOND: f64 = 4194304.0;
/// Extra emulated time, matching the Shootout's allowance for startup and slow tests.
const EXTRA_SECONDS: f64 = 6.0;
/// The Shootout's own rule: greyscale brightness may differ by this much per pixel.
const LUMA_TOLERANCE: u8 = 50;
/// Extra rule for color references, whose palettes differ slightly between emulators.
const CHANNEL_TOLERANCE: u8 = 90;

const USAGE: &str = "\
Usage: cargo run --release --example accuracy -- [options] [filter...]

A test runs if its name contains any filter. With no filter, every test runs.

Options:
  --shootout <dir>    GBEmulatorShootout checkout. Default: $SHOOTOUT_DIR,
                      then ../GBEmulatorShootout
  --update-baseline   Record the results of the tests that ran as the new baseline
  --frames <dir>      Save each test's final frame as a PNG
  --verbose           Print every result, not only changes and a summary

Exit code: 0 if results match the baseline, 1 if any differ, 2 on a setup error.";

struct Test {
    name: String,
    rom: String,
    model: String,
    runtime: f64,
    references: Vec<String>,
}

struct Outcome {
    status: String,
    detail: String,
    frame: Vec<u8>,
}

struct NullAudio;

impl AudioPlayer for NullAudio {
    fn play(&mut self, _left: &[f32], _right: &[f32]) {}
    fn samples_rate(&self) -> u32 {
        44100
    }
    fn underflowed(&self) -> bool {
        false
    }
}

struct SerialLog(Arc<Mutex<Vec<u8>>>);

impl SerialCallback for SerialLog {
    fn call(&mut self, value: u8) -> Option<u8> {
        self.0.lock().unwrap().push(value);
        None
    }
}

fn load_png(path: &Path) -> Result<Vec<u8>, String> {
    let fail = |e: String| format!("{}: {}", path.display(), e);
    let mut decoder = png::Decoder::new(std::io::BufReader::new(
        File::open(path).map_err(|e| fail(e.to_string()))?,
    ));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|e| fail(e.to_string()))?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| fail("image too large".into()))?;
    let mut data = vec![0; size];
    let info = reader
        .next_frame(&mut data)
        .map_err(|e| fail(e.to_string()))?;
    if (info.width as usize, info.height as usize) != (SCREEN_W, SCREEN_H) {
        return Err(fail(format!("size is {}x{}", info.width, info.height)));
    }
    let samples = info.color_type.samples();
    Ok(data[..info.buffer_size()]
        .chunks(samples)
        .flat_map(|p| {
            if samples < 3 {
                [p[0]; 3]
            } else {
                [p[0], p[1], p[2]]
            }
        })
        .collect())
}

fn save_png(path: &Path, frame: &[u8]) -> Result<(), String> {
    let fail = |e: String| format!("{}: {}", path.display(), e);
    let file = File::create(path).map_err(|e| fail(e.to_string()))?;
    let mut encoder = png::Encoder::new(file, SCREEN_W as u32, SCREEN_H as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder
        .write_header()
        .and_then(|mut w| w.write_image_data(frame))
        .map_err(|e| fail(e.to_string()))
}

/// Greyscale conversion as Pillow does it, so verdicts agree with the Shootout.
fn luma(p: &[u8]) -> u8 {
    ((p[0] as u32 * 19595 + p[1] as u32 * 38470 + p[2] as u32 * 7471 + 0x8000) >> 16) as u8
}

#[derive(PartialEq, Clone, Copy)]
enum Match {
    Yes,
    WrongColor,
    No,
}

fn compare(frame: &[u8], reference: &[u8]) -> Match {
    let mut color_ok = true;
    for (a, b) in frame.chunks(3).zip(reference.chunks(3)) {
        if luma(a).abs_diff(luma(b)) > LUMA_TOLERANCE {
            return Match::No;
        }
        color_ok &= a
            .iter()
            .zip(b)
            .all(|(x, y)| x.abs_diff(*y) <= CHANNEL_TOLERANCE);
    }
    if color_ok {
        Match::Yes
    } else {
        Match::WrongColor
    }
}

/// The verdict some ROMs report themselves, independent of the picture.
fn self_report(serial: &[u8], ram: &[u8]) -> Option<bool> {
    // Mooneye and SameSuite: Fibonacci numbers on success, repeated 0x42 on failure.
    const PASS: [u8; 6] = [3, 5, 8, 13, 21, 34];
    if !serial.is_empty() && serial.len() <= PASS.len() {
        if PASS.starts_with(serial) {
            return Some(true);
        }
        if serial.iter().all(|b| *b == 0x42) {
            return Some(false);
        }
    }
    // Blargg: text on the serial port, or a status byte and signature in cartridge RAM.
    let text = String::from_utf8_lossy(serial);
    if text.contains("Passed") {
        return Some(true);
    }
    if text.contains("Failed") {
        return Some(false);
    }
    match ram {
        [0x80, 0xDE, 0xB0, 0x61, ..] => None, // still running
        [code, 0xDE, 0xB0, 0x61, ..] => Some(*code == 0),
        _ => None,
    }
}

fn run(test: &Test, rom: Vec<u8>, references: &[Vec<u8>]) -> Outcome {
    let created = if test.model == "DMG" {
        Device::new_from_buffer(rom, true, None)
    } else {
        Device::new_cgb_from_buffer(rom, true, None)
    };
    let mut device = match created {
        Ok(d) => d,
        Err(e) => {
            return Outcome {
                status: "noload".into(),
                detail: e.into(),
                frame: vec![],
            }
        }
    };
    let serial = Arc::new(Mutex::new(Vec::new()));
    device.set_serial_callback(Box::new(SerialLog(serial.clone())));
    // Without a player the sound registers do not exist and sound tests are meaningless.
    device.enable_audio(Box::new(NullAudio), false);

    let end = ((test.runtime + EXTRA_SECONDS) * CLOCKS_PER_SECOND) as u64;
    let mut clock = 0;
    while clock < end {
        clock += device.do_cycle() as u64;
    }

    let frame = device.get_gpu_data().to_vec();
    let matches: Vec<Match> = references.iter().map(|r| compare(&frame, r)).collect();
    let picture = matches.contains(&Match::Yes);
    let report = self_report(&serial.lock().unwrap(), &device.dumpram());
    let (status, detail) = if references.is_empty() {
        ("unjudged", "no reference image")
    } else {
        match (picture, report) {
            (true, Some(false)) => ("conflict", "picture matches but the ROM reports failure"),
            (false, Some(true)) => ("conflict", "ROM reports success but the picture differs"),
            (true, _) => ("pass", ""),
            (false, _) if matches.contains(&Match::WrongColor) => ("fail", "wrong colors"),
            (false, _) => ("fail", ""),
        }
    };
    Outcome {
        status: status.into(),
        detail: detail.into(),
        frame,
    }
}

fn read_tsv(path: &Path) -> Result<Vec<Vec<String>>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {}", path.display(), e))?;
    Ok(text
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .map(|l| l.split('\t').map(String::from).collect())
        .collect())
}

fn read_tests(path: &Path) -> Result<Vec<Test>, String> {
    read_tsv(path)?
        .into_iter()
        .map(|f| match f.as_slice() {
            [name, rom, model, runtime, refs] => Ok(Test {
                name: name.clone(),
                rom: rom.clone(),
                model: model.clone(),
                runtime: runtime
                    .parse()
                    .map_err(|_| format!("bad runtime for {}", name))?,
                references: refs
                    .split(';')
                    .filter(|r| !r.is_empty())
                    .map(String::from)
                    .collect(),
            }),
            _ => Err(format!("{}: malformed line {:?}", path.display(), f)),
        })
        .collect()
}

fn suite(name: &str) -> String {
    let parts: Vec<&str> = name.split('/').collect();
    if parts.len() > 2 {
        parts[..2].join("/")
    } else {
        parts[0].to_string()
    }
}

fn check_revision(shootout: &Path, expected: &str) {
    let actual = Command::new("git")
        .arg("-C")
        .arg(shootout)
        .args(["rev-parse", "HEAD"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if actual != expected {
        eprintln!(
            "warning: Shootout checkout is at {:?}, but the baseline was made at {}",
            actual, expected
        );
    }
}

fn real_main() -> Result<bool, String> {
    let mut shootout = std::env::var_os("SHOOTOUT_DIR").map(PathBuf::from);
    let mut frames: Option<PathBuf> = None;
    let mut update = false;
    let mut verbose = false;
    let mut filters = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{} needs a value", arg));
        match arg.as_str() {
            "--shootout" => shootout = Some(value()?.into()),
            "--frames" => frames = Some(value()?.into()),
            "--update-baseline" => update = true,
            "--verbose" => verbose = true,
            "--help" | "-h" => {
                println!("{}", USAGE);
                return Ok(true);
            }
            a if a.starts_with('-') => return Err(format!("unknown option {}\n\n{}", a, USAGE)),
            _ => filters.push(arg),
        }
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let shootout = shootout.unwrap_or_else(|| root.join("../GBEmulatorShootout"));
    if !shootout.join("testroms").is_dir() {
        return Err(format!(
            "no test ROMs at {}\nClone GBEmulatorShootout there, or pass --shootout <dir>. See accuracy/README.md.",
            shootout.display()
        ));
    }
    let revision = fs::read_to_string(root.join("accuracy/SHOOTOUT_REV"))
        .map_err(|e| format!("accuracy/SHOOTOUT_REV: {}", e))?;
    check_revision(&shootout, revision.trim());

    let tests: Vec<Test> = read_tests(&root.join("accuracy/tests.tsv"))?
        .into_iter()
        .filter(|t| filters.is_empty() || filters.iter().any(|f| t.name.contains(f.as_str())))
        .collect();
    if tests.is_empty() {
        return Err("no test matches the filter".into());
    }
    if let Some(dir) = &frames {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
    }

    // Load everything first, so a missing file is a setup error and never a test result.
    let mut inputs = Vec::new();
    for t in &tests {
        let rom_path = shootout.join(&t.rom);
        let rom = fs::read(&rom_path).map_err(|e| format!("{}: {}", rom_path.display(), e))?;
        let references = t
            .references
            .iter()
            .map(|r| load_png(&shootout.join(r)))
            .collect::<Result<Vec<_>, _>>()?;
        inputs.push((rom, references));
    }

    let next = AtomicUsize::new(0);
    let outcomes = Mutex::new(BTreeMap::new());
    std::panic::set_hook(Box::new(|_| {})); // crashes are reported as results
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= tests.len() {
                    break;
                }
                let (rom, references) = &inputs[i];
                let outcome = std::panic::catch_unwind(|| run(&tests[i], rom.clone(), references))
                    .unwrap_or_else(|p| Outcome {
                        status: "crash".into(),
                        detail: p
                            .downcast_ref::<String>()
                            .cloned()
                            .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                            .unwrap_or_default(),
                        frame: vec![],
                    });
                outcomes.lock().unwrap().insert(i, outcome);
            });
        }
    });
    let _ = std::panic::take_hook();
    let outcomes = outcomes.into_inner().unwrap();

    let baseline_path = root.join("accuracy/baseline.tsv");
    let mut baseline: BTreeMap<String, String> = if baseline_path.exists() {
        read_tsv(&baseline_path)?
            .into_iter()
            .filter_map(|f| match f.as_slice() {
                [name, status] => Some((name.clone(), status.clone())),
                _ => None,
            })
            .collect()
    } else {
        BTreeMap::new()
    };

    let mut suites: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut changes = 0;
    for (i, outcome) in &outcomes {
        let name = &tests[*i].name;
        if !tests[*i].references.is_empty() {
            let entry = suites.entry(suite(name)).or_default();
            entry.0 += (outcome.status == "pass") as usize;
            entry.1 += 1;
        }
        if let (Some(dir), false) = (&frames, outcome.frame.is_empty()) {
            save_png(
                &dir.join(name.replace(['/', ' '], "_") + ".png"),
                &outcome.frame,
            )?;
        }
        let detail = if outcome.detail.is_empty() {
            String::new()
        } else {
            format!(" ({})", outcome.detail)
        };
        let before = baseline.get(name).map_or("missing", |s| s.as_str());
        if before != outcome.status {
            changes += 1;
            println!(
                "CHANGED {}: {} -> {}{}",
                name, before, outcome.status, detail
            );
        } else if verbose || outcome.status == "conflict" {
            println!("{} {}{}", outcome.status, name, detail);
        }
    }

    println!("\n{:<32} passed", "suite");
    for (name, (passed, total)) in &suites {
        println!("{:<32} {} of {}", name, passed, total);
    }
    let passed: usize = suites.values().map(|s| s.0).sum();
    let total: usize = suites.values().map(|s| s.1).sum();
    println!("{:<32} {} of {}", "total", passed, total);

    if update {
        for (i, outcome) in &outcomes {
            baseline.insert(tests[*i].name.clone(), outcome.status.clone());
        }
        if filters.is_empty() {
            baseline.retain(|name, _| tests.iter().any(|t| &t.name == name));
        }
        let mut text =
            String::from("# Written by the accuracy runner. Update with --update-baseline.\n");
        for (name, status) in &baseline {
            text += &format!("{}\t{}\n", name, status);
        }
        fs::write(&baseline_path, text).map_err(|e| e.to_string())?;
        println!("\nBaseline updated: {} changed", changes);
        return Ok(true);
    }
    if changes == 0 {
        println!("\nNo changes from the baseline.");
    } else {
        println!("\n{} changed. If intended, rerun with --update-baseline and commit accuracy/baseline.tsv.", changes);
    }
    Ok(changes == 0)
}

fn main() -> ExitCode {
    match real_main() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("error: {}", e);
            ExitCode::from(2)
        }
    }
}
