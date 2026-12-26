# rboy

A Game Boy and Game Boy Color emulator in Rust. The current goal is hardware accuracy.

## Commands

```sh
make test                                              # unit tests; unpacks roms/cpu_instrs.gb.gz first
cargo run --release --example accuracy                 # 264 accuracy ROMs, about 10 seconds
cargo run --release --example accuracy -- <filter>     # tests whose name contains the filter
cargo run --release --example accuracy -- --verbose --frames /tmp/frames <filter>
cargo build --release --features gui                   # windowed version; needs libasound2-dev
```

Use `make test`, not a bare `cargo test`, on a fresh checkout. Otherwise two tests fail
because their ROM is still compressed.

The accuracy runner needs GBEmulatorShootout checked out next to this repository, at the
commit in `accuracy/SHOOTOUT_REV`. `accuracy/README.md` explains the statuses and limits.

## Working on accuracy

1. Find the documented behavior first, and cite the source in the commit or pull request.
2. Run the accuracy tests before and after. Report every test that changed, in both directions.
3. If the changes are intended, run with `--update-baseline` and commit `accuracy/baseline.tsv`
   with the fix. Never update it to hide a regression: explain any test that got worse.
4. A test that already fails cannot reveal a new bug. Check its frame with `--frames`.

Reference documents: Pan Docs (https://gbdev.io/pandocs/) for behavior, and gbctr, the
"Game Boy: Complete Technical Reference" by gekkio, for cycle-level timing. If you have
local copies, search them with `pdftotext` or `grep` instead of reading them whole.

## Code map

| File | Contents |
|---|---|
| `src/cpu.rs` | Instructions, interrupt dispatch, HALT, IME delay, `cpu_instrs` tests |
| `src/mmu.rs` | Address decoding, OAM DMA, HDMA, speed switch, power-on register values |
| `src/gpu.rs` | PPU modes, STAT interrupts, rendering |
| `src/timer.rs` | DIV and TIMA |
| `src/sound.rs` | APU |
| `src/serial.rs` | Serial port, which only transfers when a callback is attached |
| `src/mbc/` | Cartridge types: none, MBC1, MBC2, MBC3 with RTC, MBC5 |
| `src/device.rs` | Public API used by the window and the accuracy runner |
| `src/main.rs` | Window, sound output, command line |

## Things that are easy to get wrong

- `CPU::do_cycle` runs a whole instruction, then advances the other hardware by its full
  length. Memory accesses are therefore not at their real cycle within an instruction.
- `GPU` draws a whole line when mode 0 starts, and mode 3 has a fixed length. Register
  writes in the middle of a line have no mid-line effect.
- OAM DMA copies all 160 bytes at once.
- DIV and TIMA use separate counters. On hardware both come from one 16-bit counter.
- Sound registers do nothing until `Device::enable_audio` is called, even for a silent player.
- The hardware state is saved with serde. New fields change the save-state format.
- The README says all timings are correct. The accuracy baseline shows that they are not.
