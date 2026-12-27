# Development guide: nds-recomp

How the recompiler works, where each part lives, how to check a change, and how to do the
remaining work. Read `RESUME.md` first if you are picking up interrupted work.

## 1. The big picture

```
ROM (.nds) ─ rom.rs, blz.rs ─> segments (ARM9 static, ITCM/DTCM autoloads, 19 overlays)
           ─ analyse.rs ─────> functions (instructions, block starts)
           ─ codegen.rs ─────> Rust crates (one per segment) + game/main.rs
           ─ cargo ──────────> game.exe
game.exe + ROM ─ runtime.rs ─> boot state, function table, run loop
                 cpu.rs ─────> ARM9 and ARM7 (native functions + interpreter fallback; the
                               ARM7's native code is a player option, off by default)
                 bus.rs ─────> memory map, I/O, timers, DMA, cartridge, IPC
                 gpu.rs, sound.rs, arm7.rs, hle.rs ─> the DS hardware
                 window.rs, audio.rs ─> the Windows side
```

Two rules hold everything together:
1. **One implementation of every instruction.** `Cpu::ex_*` (cpu.rs) define what each
   instruction form does. The interpreter calls them; generated code either calls them or (for
   the common forms in `codegen.rs` `fast_alu` / `fast_mem`) writes the same thing out directly.
2. **Deterministic time.** Time is counted in ticks: one per ARM9 instruction, two per ARM7
   instruction (`Cpu::tick`), at roughly the 33.5 MHz bus clock. Interrupts and the time limit
   are only acted on at *event check points*: calls (`Cpu::call`) and taken backward branches
   (`Cpu::ex_branch`), both shared by the interpreter and generated code. So a native run and an
   interpreter-only run of the same input end in **byte-identical states**: the main test.

## 2. Files

Two crates (2026-12-15): **`core/` (`nds-core`)** holds what the generated game code needs
(processors, hardware, ROM loading, analysis, the core run loop); the generated crates depend
only on it, so changing the window, menus or tools doesn't recompile the game code. The
**root crate (`nds-recomp`)** holds the app and tools and re-exports the core modules under
their old names (`nds_recomp::cpu` etc.). Files below marked (core) live in `core/src/`.

| File | What it does |
|---|---|
| `core/src/rom.rs` (core) | Header, ARM9/ARM7 binaries, module params, autoloads, FAT, overlays |
| `core/src/blz.rs` (core) | Backward LZ decompression (ARM9 binary, overlays) |
| `core/src/decode.rs` (core) | Control-flow classification for analysis (lengths, branches, literals) |
| `core/src/analyse.rs` (core) | Segments, function discovery in stages, coverage, `analyse_with` (+ recorded code) |
| `src/report.rs` | Text summaries for `info` / `analyse` |
| `core/src/arm.rs` (core) | Full ARMv5TE + Thumb decoding into `Ins`; its `Debug` output is valid Rust for codegen |
| `core/src/cpu.rs` (core) | Registers, modes, `ex_*` semantics, interpreter, `call`, `events`, IRQ entry/exit, `sync_arm7` |
| `core/src/bus.rs` (core) | Memory map, I/O, timers, DMA, divider/sqrt, cartridge, IPC, the two CPU `Side`s, `poke` |
| `core/src/gpu.rs` (core) | VRAM banks and mapping, scanline renderer for both 2D engines, capture, PNG |
| `core/src/arm7.rs` (core) | ARM7 memory map and I/O; SPI (power, firmware, touch), RTC, save EEPROM |
| `core/src/sound.rs` (core) | 16 sound channels and the mixer (32,768 Hz stereo) |
| `core/src/hle.rs` (core) | BIOS calls (both CPUs), halt, and the old ARM7 stand-in (`--arm7 hle`) |
| `core/src/harvest.rs` (core) | Recording code the game creates at run time (ITCM) for the next build |
| `src/arm7code.rs` | Capturing the ARM7's code (it copies itself into WRAM) during the build's intro run, and mapping it |
| `core/src/runtime.rs` (core) | `Runtime` (function tables, validity), `lookup`, boot, `run_until`/`run_one`, `run_window_frame`, `state_hash` |
| `core/src/history.rs` (core) | Ring of recent code starts per CPU, for diagnostic reports |
| `src/diag.rs` | Diagnostic reports (crash/stop/hang/manual), replay input log, minidumps |
| `src/runtime.rs` | Boot state, `Runtime` (function table + validity checks), run loop, report, options |
| `src/codegen.rs` | Writes the generated cargo workspace |
| `src/window.rs` | Window, input, frame pacing (emulation thread), GDI drawing |
| `src/audio.rs` | Windows wave-out output |
| `src/main.rs` | Command line: `info`, `analyse`, `dump`, `disasm`, `disasm-raw`, `run`, `play`, `gen`, `build` |
| `tests/it/` | Loader, decompressor, decoder, analysis and instruction-semantics tests |

## 3. How control flow works in generated code

- Each function is `loop { match c.pc { label => { ... } ... _ => return } }`. Labels are
  the entry, every block start and every call return point, so a function can be entered
  anywhere a label is (needed after a thread switch or a pause).
- `bl`/`blx` call `Cpu::call(ret)`, which runs the callee (native or interpreted) until control
  returns to `ret`. Returns and register jumps `return` to that loop; plain branches and
  PC-relative jump tables `continue` inside the function.
- **Unwinding:** `Cpu::unwind` makes every nested `call` return at once; the outermost loop
  (`runtime::run_one`) carries on from `pc`. Used for thread switches (the SDK rewrites the
  interrupt stack frame or does an exception return), and for pausing at a time limit.
- **Validity:** a function is used only if memory still holds the bytes it was translated from
  (`runtime::lookup`, per-1 KB write counters). Covers self-decompression at boot, overlays
  sharing addresses, copy-protection code decrypted in place, and recorded run-time code.

## 4. The two CPUs

- With the real ARM7 (default), the bus holds the running CPU's `Side` (I/O, timers, DMA,
  clock) and parks the other; `Bus::switch_side` swaps them.
- `Cpu::sync_arm7` runs the ARM7 up to the ARM9's time *from inside the ARM9's event check*,
  so the ARM9's native stack is untouched. It runs every `SLICE` (512) ticks, or when the
  ARM7 is asleep, at its next timer, or as soon as the ARM9 requests an ARM7 interrupt.
- Display lines are processed by the ARM9 (`Bus::advance`), which also raises the ARM7's line
  interrupts from the ARM7's own DISPSTAT.
- DMA decode differs per CPU: the ARM9's word count is 21 bits with 3-bit start timing at
  bits 27-29 (immediate 0, V-blank 1, cartridge 5, GX FIFO 7); the ARM7's is 14 bits (16 on
  channel 3; 0 = max) with 2-bit timing at bits 28-29 (immediate 0, V-blank 1, cartridge 2).
  The ARM9 flags V-blank for the parked ARM7 (`Bus::vblank7`); the ARM7 runs its V-blank DMA
  on its own registers at its next `advance`. This game's ARM7 uses none of these, so state
  hashes are unchanged (audit B6, 2026-12-25).
- **The ARM7's recompiled code** (2026-12-15). Its code isn't laid out in the ROM as it runs,
  so `build` step 1 (the interpreter intro run) also records every ARM7 block start and then
  snapshots the memory it ran from, as the ARM7 sees it (`arm7code::take`: WRAM
  0x037F8000-0x0380FFFF and 64 KB windows of main RAM). Those snapshots are analysed like
  segments (`a7_wram`, `a7_m<addr>`) and generated with **two ticks per instruction**
  (`codegen::emit_ins` `tick`). The game binary lists them with the ARM9's; `Runtime::new(..,
  arm7)` splits them by the `a7_` prefix, and the ARM7's `Runtime` has a WRAM slot table.
  Validity is the same byte check as the ARM9's, with new write counters for the shared and
  ARM7 WRAM (`Bus::wram_gen`, `wram7_gen`). Off by default: *Advanced → Sound processor*, or
  `--arm7-native` on the command line. `nds-recomp analyse7 <rom>` shows the capture.
- `--arm7 hle` uses the old stand-in (`hle.rs`), which answers the ARM9's messages directly and
  has no sound.

## 5. Checking a change

Build and test (from `tools/nds-recomp`):

```powershell
cargo build --release --offline
```
```powershell
$env:CARGO_TARGET_DIR="target/check"; cargo clippy --offline --workspace --all-targets; cargo test --offline --workspace
```

Behaviour must not change by accident. Compare state hashes with a known good run:

```powershell
target\release\nds-recomp.exe run "<your rom.nds>" --frames 900 --arm7 hle
```

After a full `build`, native must equal interpreter on the new exe:

```powershell
& "<exe>" "<rom>" --frames 2400 --touch 960-975:128,150 --interp
```
```powershell
& "<exe>" "<rom>" --frames 2400 --touch 960-975:128,150
```

And the sound processor's recompiled code must equal its interpreter:

```powershell
& "<exe>" "<rom>" --frames 2400 --touch 960-975:128,150 --arm7-native
```

All "State hash" lines must be identical. A difference means the generated code disagrees
with the interpreter: bisect by frame count, then by `--trace-from`, to find the instruction.

**Low-end check (owner's rule, every exe):** run the window held to one CPU core for 30 s and
read its session report. It must show **0 sound gaps and 0 late frames**; otherwise the build
is not handed to the owner. Don't run it while anything else is compiling, or right after a
build: OneDrive syncs the fresh exe and version copies for a minute or two and competes for
the core (seen 2026-12-15: 5 late frames, then 0 on two reruns).

```powershell
$p = Start-Process -FilePath "<exe>" -ArgumentList "--quit-after","30" -PassThru; Start-Sleep -Milliseconds 300; $p.ProcessorAffinity = 1; $p.WaitForExit()
```

Then the newest `reports\session-*.txt` next to the exe.

**Security check (every exe):** `dumpbin /dependents <exe>` lists no `VCRUNTIME140.dll` or
`api-ms-win-crt-*`, and `dumpbin /loadconfig <exe>` shows `0800 Dependent Load Flag`.

## 6. Tools for finding problems

| Option / command | Use |
|---|---|
| `--frames N` | Run headless for N frames and print a report |
| `--screenshot f.png` | Draw the screens and save the last frame |
| `--press A-B:keys`, `--touch A-B:x,y` | Scripted input (frames A to B) |
| `--trace`, `--trace-from N` | Count executed addresses (interpreted ones in native mode) |
| `--frame-times f.txt` | Host time per frame, with median / 95% / worst |
| `--wav f.wav` | Record the sound output |
| `--dump-ram f` | Write main RAM, DTCM, both WRAMs and every VRAM bank |
| `--harvest dir` | Record run-time code |
| `--arm7 hle` | Use the old ARM7 stand-in |
| `disasm <rom> <segment> <addr> [n] [--thumb]` | Disassemble ROM code |
| `disasm-raw <file> <base> <addr> [n] [--thumb]` | Disassemble a dump (e.g. WRAM) |

The report prints: where it stopped, registers, execution counts, thread switches, ARM7
status and cost, interrupts, BIOS calls, busiest I/O, unhandled I/O, display registers,
timers, VRAM use, the 3D engine line, and the state hash.

**Finding what the game waits on** (the method used for every fix so far):
1. Run to the point where it hangs or misbehaves; read "At:" and "Busiest I/O".
2. `--trace` shows the hot loop's addresses; `disasm` them.
3. Find which memory or register the loop polls, and who is supposed to change it (search the
   segment dumps for the address as a literal; read that code).
4. Implement the missing hardware behaviour in `bus.rs` / `arm7.rs` / `sound.rs` / `gpu.rs`.
5. Check hashes and screenshots; commit; update the docs.

## 7. How to do the remaining work

**Owner play-test fixes (milestone 4).** Reproduce with scripted input, or ask for the save
file and add save loading to a headless run (`--save` already loads one). Use section 6.

**Sound capture (milestone 5).** Registers `0x04000508` (SNDCAP0CNT/1CNT), `0x04000510`
(SNDCAP0DAD), `0x04000514` (LEN), `0x04000518`/`0x0400051C`. In `sound.rs`, after mixing each
output sample, write the selected source (mixer output or channel 0/2) to the destination
buffer in RAM, looping or one-shot, and let channels 1/3 read it. Check with `--wav` on a scene
that uses echo.

**Main-memory display (milestone 5).** DISPCNT mode 3 (engine A): the picture comes from main
RAM through a DMA-fed FIFO (DMA timing mode 4). In `gpu.rs`, `render_engine` mode 3: take
256 pixels per line from a FIFO filled by that DMA channel.

**3D (only if needed).** Only if the report's "3D engine" line shows thousands of writes per
frame or BG0-as-3D on. That is a geometry engine (command FIFO, matrices, lighting) and a
rasteriser feeding engine A's BG0: a large piece, comparable to `gpu.rs`.

**More run-time code.** `harvest.rs` records ITCM only. If `--trace` in native mode shows hot
interpreted addresses in main RAM (`0x02xxxxxx`) that no translation covers, extend
`Cpu::interp_block` to record those too (snapshot the surrounding 64 KB), and `harvest::load`
to restore them at their base.

**Console window (milestone 6).** Add `#![windows_subsystem = "windows"]` to the generated
`game/src/main.rs` (in `codegen.rs`), and when `--frames` is given call `AttachConsole` so
headless reports still print.

**Controller (milestone 6).** Read XInput in `window.rs` (windows-sys `Win32_UI_Input_XboxController`)
each frame and merge it into `Shared::keys` (same bit layout as `runtime::key_bit`).

**Fullscreen and layouts (milestone 6).** `window.rs` `fit()` decides the picture's placement;
add layouts (stacked, side by side) by drawing the two 256x192 halves separately in `gdi::present`.

**Save states (milestone 6).** Pause at a frame edge (already the normal stop), then serialise
`Cpu` (registers, banks, flags), both `Side`s, `Bus` memories, `Gpu` VRAM, `Hw7`, `Spu`, IPC,
timers. The run is deterministic, so a state hash before and after a save/load round trip
must match.

**Shorter builds (milestone 6).** Generated crates depend on the whole `nds-recomp` crate, so
any runtime change rebuilds all of them. Split the parts generated code uses (`Cpu`, `Bus`
fast paths, `arm` types) into a small crate that rarely changes.

## 8. Conventions

- Snapshot every working step: commit in `tools/nds-recomp` (a hook mirrors it to
  `%USERPROFILE%\Backups\nds-recomp\nds-recomp.git`); tag milestones (`m3-pacing`, `m5-sound`).
- Don't edit the runtime while a `build` is compiling: the exe would be labelled `-dirty`.
- Never commit ROMs, saves, generated source, `target/` or harvest folders.
- No game data in the exe: only translated code (and recorded run-time code bytes, which are
  code too). Keep the exe private: it is derived from the game's code.
- Update `CHANGELOG.md`, `PROGRESS.md` and `RESUME.md` in the same commit as the change.
