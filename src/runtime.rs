//! Running the game: boot state, the table of recompiled functions, the check that a function's
//! code in memory still matches what was translated, and the run report.

pub use nds_core::runtime::*;

use crate::bus::TICKS_PER_FRAME;
use crate::cpu::Cpu;
use crate::rom::Rom;
use std::collections::HashMap;
use std::fmt::Write;

/// A save file's contents, if it looks like one: a DS save chip holds 512 bytes to 8 MiB.
/// Anything else (an empty file from a failed copy, or something that isn't a save) is left
/// alone and the game starts as if there were no save.
pub fn read_save(path: &std::path::Path) -> Option<Vec<u8>> {
    let len = std::fs::metadata(path).ok()?.len();
    if !(512..=8 << 20).contains(&len) {
        return None;
    }
    std::fs::read(path).ok()
}

/// Current UTC time as `YYYY-MM-DD_HHMMSS`.
pub fn utc_stamp() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Days since 1970-01-01 to a civil date (proleptic Gregorian).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}_{:02}{:02}{:02}", rem / 3600, (rem / 60) % 60, rem % 60)
}

/// Write `data` to `path` so power loss can't leave a truncated file: write a sibling
/// `<name>.tmp`, flush it to disk, then rename it over the original (atomic on NTFS).
pub fn write_atomic(path: &std::path::Path, data: &[u8]) -> Result<(), String> {
    use std::io::Write as _;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    let tmp = path.with_file_name(name);
    (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        // Antivirus or a backup tool can hold either file briefly; retry the swap before giving up.
        let mut tries = 0;
        loop {
            match std::fs::rename(&tmp, path) {
                Ok(()) => return Ok(()),
                Err(_) if tries < 10 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(e) => return Err(e),
            }
        }
    })()
    .map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("can't write {}: {e}", path.display())
    })
}

/// 16-bit stereo PCM at the mixer's rate.
pub fn write_wav(path: &std::path::Path, samples: &[i16]) -> Result<(), String> {
    let rate = crate::sound::OUT_RATE as u32;
    let data_len = (samples.len() * 2) as u32;
    let mut b = Vec::with_capacity(44 + data_len as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes()); // PCM
    b.extend_from_slice(&2u16.to_le_bytes()); // stereo
    b.extend_from_slice(&rate.to_le_bytes());
    b.extend_from_slice(&(rate * 4).to_le_bytes());
    b.extend_from_slice(&4u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        b.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(path, b).map_err(|e| format!("can't write {}: {e}", path.display()))
}

/// Input held from frame `from` until before frame `to`.
#[derive(Clone, Debug)]
pub struct Scripted {
    pub from: u64,
    pub to: u64,
    pub keys: u16,
    pub touch: Option<(u8, u8)>,
}

/// Parse `--press 900-910:start,a` and `--touch 960-970:128,150` options.
pub fn parse_script(args: &[String]) -> Result<Vec<Scripted>, String> {
    let mut out = Vec::new();
    for (i, a) in args.iter().enumerate() {
        if a != "--press" && a != "--touch" {
            continue;
        }
        let spec = args.get(i + 1).ok_or(format!("{a} needs FROM-TO:WHAT"))?;
        let (range, what) = spec.split_once(':').ok_or(format!("bad {a} {spec}"))?;
        let (from, to) = range.split_once('-').ok_or(format!("bad frame range {range}"))?;
        let from: u64 = from.parse().map_err(|_| format!("bad frame {from}"))?;
        let to: u64 = to.parse().map_err(|_| format!("bad frame {to}"))?;
        let mut item = Scripted { from, to, keys: 0x0FFF, touch: None };
        if a == "--touch" {
            let (x, y) = what.split_once(',').ok_or(format!("bad touch point {what}"))?;
            item.touch = Some((x.parse().map_err(|_| "bad x")?, y.parse().map_err(|_| "bad y")?));
        } else {
            for name in what.split(',') {
                item.keys &= !key_bit(name).ok_or(format!("unknown button {name}"))?;
            }
        }
        out.push(item);
    }
    Ok(out)
}

pub fn key_bit(name: &str) -> Option<u16> {
    let names = ["a", "b", "select", "start", "right", "left", "up", "down", "r", "l", "x", "y"];
    names.iter().position(|n| *n == name).map(|i| 1 << i)
}

pub struct RunOptions {
    pub frames: u64,
    /// Save-memory file to load before and write after the run (none: a blank chip in memory).
    pub save: Option<std::path::PathBuf>,
    /// Draw the screens and write the last frame here as a PNG.
    pub screenshot: Option<std::path::PathBuf>,
    /// Scripted input for headless runs.
    pub script: Vec<Scripted>,
    /// With `trace`: start counting executed addresses from this frame.
    pub trace_from: u64,
    /// Run the ARM7's real code instead of the stand-in.
    pub real7: bool,
    /// Run the ARM7's recompiled code where there is some (otherwise it is interpreted).
    pub native7: bool,
    /// Record the sound output to this WAV file (needs the real ARM7).
    pub wav: Option<std::path::PathBuf>,
    /// Write how long each frame took to run (milliseconds, one per line) to this file.
    pub frame_times: Option<std::path::PathBuf>,
    /// Record code the game creates at run time into this folder (see `harvest`).
    pub harvest: Option<std::path::PathBuf>,
    pub native: bool,
    pub trace: bool,
    /// Print `@progress 1 <frame> <frames>` lines as it goes (the builder window's intro bar).
    /// Runs frame by frame either way for `build` (`frame_by_frame`), so a build is the same
    /// with or without the progress lines.
    pub progress: bool,
    pub frame_by_frame: bool,
}

/// Run a recorded session again (`--replay <report folder>`): the same save, the same inputs
/// at the same frames, to the same frame. Returns a short report with the state hash.
pub fn replay(cpu: &mut Cpu, folder: &std::path::Path, rom_hash: u64) -> Result<String, String> {
    let text = std::fs::read_to_string(folder.join("replay.txt")).map_err(|e| format!("can't read the replay: {e}"))?;
    let (hash, frames, log) = crate::diag::InputLog::parse(&text)?;
    if rom_hash != 0 && hash != rom_hash {
        return Err("this replay was recorded with a different ROM".into());
    }
    if let Ok(save) = std::fs::read(folder.join("save-at-start.sav")) {
        cpu.bus.arm7.save = save;
    }
    cpu.bus.gpu.enabled = true; // as in the window (display capture writes to VRAM)
    for f in 1..=frames {
        let (keys, touch) = log.at(f);
        cpu.bus.keys = keys;
        cpu.bus.arm7.touch = touch;
        run_window_frame(cpu, f);
        if cpu.stopping {
            return Ok(format!("Replayed to frame {f} of {frames}: the game stopped: {}\nState hash:     {:016x}\n", cpu.stop_reason, state_hash(cpu)));
        }
    }
    Ok(format!("Replayed {frames} frames.\nState hash:     {:016x}\n", state_hash(cpu)))
}

pub fn run(cpu: &mut Cpu, opts: &RunOptions) -> String {
    cpu.rt.enabled = opts.native && cpu.rt.function_count() > 0;
    if let Some(a7) = cpu.arm7.as_mut() {
        a7.rt.enabled = opts.native7 && a7.rt.function_count() > 0;
    }
    cpu.bus.gpu.enabled = opts.screenshot.is_some();
    if cpu.bus.gpu.enabled {
        cpu.bus.gpu.picture_hash = Some(0xCBF2_9CE4_8422_2325);
    }
    cpu.bus.hw7.sound.capture = opts.wav.is_some();
    if opts.harvest.is_some() {
        cpu.harvest = Some(Box::default());
    }
    if opts.trace && opts.trace_from == 0 {
        cpu.trace_interp = Some(HashMap::new());
    }
    if let Some(bytes) = opts.save.as_ref().and_then(|p| crate::runtime::read_save(p)) {
        cpu.bus.arm7.save = bytes;
    }
    let started = std::time::Instant::now();
    let mut times: Vec<f64> = Vec::new();
    if opts.script.is_empty() && opts.trace_from == 0 && opts.frame_times.is_none() && !opts.progress && !opts.frame_by_frame {
        run_until(cpu, opts.frames * TICKS_PER_FRAME);
    } else {
        for f in 0..opts.frames {
            let held: Vec<&Scripted> = opts.script.iter().filter(|s| (s.from..s.to).contains(&f)).collect();
            cpu.bus.keys = held.iter().fold(0x0FFF, |k, s| k & s.keys);
            cpu.bus.arm7.touch = held.iter().find_map(|s| s.touch);
            if opts.trace && f == opts.trace_from {
                cpu.trace_interp = Some(HashMap::new());
            }
            let t = std::time::Instant::now();
            run_until(cpu, (f + 1) * TICKS_PER_FRAME);
            times.push(t.elapsed().as_secs_f64() * 1000.0);
            if opts.progress && (f + 1) % 25 == 0 {
                println!("@progress 1 {} {}", f + 1, opts.frames);
            }
            if cpu.stopping {
                break;
            }
        }
    }
    let secs = started.elapsed().as_secs_f64();
    let mut out = report(cpu, secs);
    if let (Some(dir), Some(h)) = (&opts.harvest, &cpu.harvest) {
        match h.save(dir) {
            Ok(()) => out.push_str(&format!("Recorded run-time code: {} entry points in {} snapshots, in {}\n", h.entry_count(), h.snapshots.len(), dir.display())),
            Err(e) => out.push_str(&format!("Couldn't save recorded code: {e}\n")),
        }
    }
    if let Some(path) = &opts.frame_times {
        let text: String = times.iter().map(|t| format!("{t:.3}\n")).collect();
        let mut sorted = times.clone();
        sorted.sort_by(f64::total_cmp);
        let pick = |q: f64| sorted.get(((sorted.len() as f64 - 1.0) * q) as usize).copied().unwrap_or(0.0);
        let over = times.iter().filter(|&&t| t > 16.7).count();
        match std::fs::write(path, text) {
            Ok(()) => out.push_str(&format!(
                "Frame times:    median {:.1} ms, 95% {:.1} ms, worst {:.1} ms; {over} frames over 16.7 ms (written to {})\n",
                pick(0.5),
                pick(0.95),
                pick(1.0),
                path.display()
            )),
            Err(e) => out.push_str(&format!("Couldn't write frame times: {e}\n")),
        }
    }
    if let Some(path) = &opts.wav {
        let samples: Vec<i16> = cpu.bus.hw7.sound.out.drain(..).collect();
        let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        match write_wav(path, &samples) {
            Ok(()) => out.push_str(&format!("Sound written to {} ({:.1} s, peak {peak})\n", path.display(), samples.len() as f64 / 2.0 / 32768.0)),
            Err(e) => out.push_str(&format!("Couldn't write the sound: {e}\n")),
        }
    }
    if let Some(path) = &opts.screenshot {
        let swap = cpu.bus.io16(0x0400_0304) & 0x8000 != 0;
        match crate::gpu::save_png(&cpu.bus.gpu, swap, path) {
            Ok(()) => out.push_str(&format!("Screens written to {}\n", path.display())),
            Err(e) => out.push_str(&format!("Couldn't write the screens: {e}\n")),
        }
    }
    if let Some(path) = opts.save.as_ref().filter(|_| cpu.bus.arm7.save_dirty) {
        {
            match write_atomic(path, &cpu.bus.arm7.save) {
                Ok(()) => out.push_str(&format!("Save memory written to {}\n", path.display())),
                Err(e) => out.push_str(&format!("Couldn't write save memory: {e}\n")),
            }
        }
    }
    out
}

pub fn report(cpu: &Cpu, secs: f64) -> String {
    let mut s = String::new();
    let b = &cpu.bus;
    let why = if cpu.stopping { cpu.stop_reason.as_str() } else { "reached the time limit" };
    let _ = writeln!(s, "Stopped:        {why}");
    let _ = writeln!(s, "Emulated time:  {} frames ({} ticks), in {:.2} s real time", b.frame, b.now, secs);
    let _ = writeln!(s, "At:             {:#010x} ({}), mode {:#04x}, call depth {}", cpu.pc, if cpu.t { "Thumb" } else { "ARM" }, cpu.mode, cpu.depth);
    let regs: Vec<String> = (0..16).map(|i| format!("r{i}={:08x}", cpu.r[i])).collect();
    let _ = writeln!(s, "Registers:      {}", regs[..8].join(" "));
    let _ = writeln!(s, "                {}", regs[8..].join(" "));
    let _ = writeln!(
        s,
        "Execution:      {} recompiled-function entries, {} interpreted instructions, deepest call {}",
        cpu.stats.native_entries, cpu.stats.interp_insns, cpu.stats.max_depth
    );
    let _ = writeln!(s, "Code checks:    {} checked, {} didn't match memory (run by the interpreter)", cpu.rt.checks, cpu.rt.mismatches);
    let _ = writeln!(s, "Thread switches: {}", cpu.stats.switches);
    if let Some(a7) = &cpu.arm7 {
        let _ = writeln!(
            s,
            "ARM7 (real):    at {:#010x} ({}), {} instructions, {} interrupts, {} BIOS calls; IE={:#010x} IF={:#010x}",
            a7.pc,
            if a7.t { "Thumb" } else { "ARM" },
            a7.stats.interp_insns,
            a7.stats.irqs,
            a7.stats.swis.values().sum::<u64>(),
            u32::from_le_bytes([b.other_io()[0x210], b.other_io()[0x211], b.other_io()[0x212], b.other_io()[0x213]]),
            u32::from_le_bytes([b.other_io()[0x214], b.other_io()[0x215], b.other_io()[0x216], b.other_io()[0x217]])
        );
        let _ = writeln!(
            s,
            "  ARM7 cost:    {:.2} s real time in {} catch-ups",
            cpu.stats.arm7_nanos as f64 / 1e9,
            cpu.stats.arm7_syncs
        );
        let _ = writeln!(
            s,
            "  ARM7 code:    {}; {} recompiled-function entries; {} checked, {} didn't match memory",
            if a7.rt.enabled { format!("recompiled ({} functions)", a7.rt.function_count()) } else { "interpreted".to_string() },
            a7.stats.native_entries,
            a7.rt.checks,
            a7.rt.mismatches
        );
        let swis: Vec<String> = a7.stats.swis.iter().map(|(k, v)| format!("{k:#04x}×{v}")).collect();
        let _ = writeln!(s, "  ARM7 BIOS:    {}", swis.join(", "));
    }
    let _ = writeln!(s, "Interrupts:     {} taken; IE={:#010x} IF={:#010x} IME={}", cpu.stats.irqs, b.io32(0x0400_0210), b.io32(0x0400_0214), b.io32(0x0400_0208) & 1);
    let swis: Vec<String> = cpu.stats.swis.iter().map(|(k, v)| format!("{k:#04x}×{v}")).collect();
    let _ = writeln!(s, "BIOS calls:     {}", if swis.is_empty() { "none".into() } else { swis.join(", ") });
    let _ = writeln!(s, "ARM7 messages:  {} received from the ARM9; sync out {} in {}", b.arm7.messages, b.arm7.sync_out, b.arm7.sync_in);
    if !b.arm7.log.is_empty() {
        let first: Vec<String> = b.arm7.log.iter().take(24).map(|m| format!("{m:08x}")).collect();
        let _ = writeln!(s, "  first:        {}", first.join(" "));
    }
    if !b.arm7.unanswered.is_empty() {
        let list: Vec<String> = b.arm7.unanswered.iter().take(16).map(|m| format!("tag {} data {:#x}", m & 0x1F, m >> 6)).collect();
        let _ = writeln!(s, "  unanswered:   {}", list.join("; "));
    }
    for (data, words) in b.arm7.backup_log.iter().take(40) {
        let w: Vec<String> = words.iter().map(|v| format!("{v:08x}")).collect();
        let _ = writeln!(s, "  save request  data {data:#x}: {}", w.join(" "));
    }
    for (id, args) in b.arm7.sound_log.iter().rev().take(40).rev() {
        let _ = writeln!(s, "  sound cmd     id {id:#x} args {:08x} {:08x} {:08x} {:08x}", args[0], args[1], args[2], args[3]);
    }
    let mut io: Vec<(&u32, &u64)> = b.io_reads.iter().collect();
    io.sort_by_key(|(_, n)| std::cmp::Reverse(**n));
    let top: Vec<String> = io.iter().take(10).map(|(a, n)| format!("{a:#010x}×{n}")).collect();
    let _ = writeln!(s, "Busiest I/O:    {}", top.join(", "));
    if !b.unhandled.is_empty() {
        let list: Vec<String> = b.unhandled.iter().take(20).map(|(k, n)| format!("{k} ×{n}")).collect();
        let _ = writeln!(s, "Not handled:    {}", list.join("; "));
    }
    if let Some(t) = &cpu.trace_interp {
        let mut hot: Vec<(&u32, &u64)> = t.iter().collect();
        hot.sort_by_key(|(_, n)| std::cmp::Reverse(**n));
        let list: Vec<String> = hot.iter().take(40).map(|(a, n)| format!("{a:#010x}×{n}")).collect();
        let _ = writeln!(s, "Hottest interpreted: {}", list.join(", "));
    }
    for (name, base) in [("A", 0x0400_0000u32), ("B", 0x0400_1000)] {
        let bgs: Vec<String> = (0..4).map(|n| format!("{:04x}", b.io16(base + 8 + 2 * n))).collect();
        let _ = writeln!(
            s,
            "Display {name}:      DISPCNT={:08x} BGCNT={} BLDCNT={:04x} BLDY={:02x} MASTER_BRIGHT={:04x}",
            b.io32(base),
            bgs.join(","),
            b.io16(base + 0x50),
            b.io16(base + 0x54),
            b.io16(base + 0x6C)
        );
    }
    let vcnt: Vec<String> = (0..10).map(|i| format!("{:02x}", b.io[0x240 + i])).collect();
    let _ = writeln!(s, "POWCNT1={:04x} DISPCAPCNT={:08x} VRAMCNT A-I(+WRAM)={}", b.io16(0x0400_0304), b.io32(0x0400_0064), vcnt.join(" "));
    let _ = writeln!(
        s,
        "3D engine:      {} writes to its registers; POWCNT1 3D bits {:#x}; BG0-as-3D {}",
        b.gx_writes,
        b.io16(0x0400_0304) & 0x000C,
        if b.io32(0x0400_0000) & 8 != 0 { "on" } else { "off" }
    );
    let tm: Vec<String> = (0..4).map(|n| format!("{:08x}", b.io32(0x0400_0100 + 4 * n))).collect();
    let _ = writeln!(s, "Timers (reload|ctrl): {}", tm.join(" "));
    let used: Vec<String> = b.gpu.banks().zip("ABCDEFGHI".chars()).map(|(bank, n)| format!("{n}:{}", bank.iter().filter(|&&x| x != 0).count())).collect();
    let _ = writeln!(s, "VRAM non-zero bytes per bank: {}", used.join(" "));
    let _ = writeln!(s, "State hash:     {:016x}", state_hash(cpu));
    if let Some(h) = b.gpu.picture_hash {
        let _ = writeln!(s, "Picture hash:   {h:016x} (every frame drawn, {} frames)", b.gpu.frames_drawn);
        let _ = writeln!(s, "Drawing:        {:.2} ms per frame", b.gpu.draw_nanos as f64 / 1e6 / b.gpu.frames_drawn.max(1) as f64);
    }
    s
}

/// Entry point for a generated game: `<exe> <rom.nds>` plays in a window (saving next to the
/// ROM); add `--frames N` to run headless and print a report instead.
/// Tell the player about a problem: in a message box when playing (the program has no console
/// then), and as text for command-line runs.
fn fail(msg: &str, windowed: bool) -> std::process::ExitCode {
    eprintln!("{msg}");
    #[cfg(windows)]
    if windowed {
        crate::menubar::message(0, "Can't start the game", msg);
    }
    let _ = windowed;
    std::process::ExitCode::FAILURE
}

/// Which recompiler build made this program ("<commit>, built <UTC time>"), for About.
static BUILD: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn build_info() -> &'static str {
    BUILD.get().map_or("", String::as_str)
}

pub fn game_main(funcs: Tables, extras: Extras, rom_hash: u64, default_rom: Option<&str>, build: &str) -> std::process::ExitCode {
    let _ = BUILD.set(build.to_string());
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let windowed = !args.iter().any(|a| a == "--frames" || a == "--replay");
    // The program is a windowed one; when started from a terminal, write text there.
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE};
        // SAFETY: plain calls; attaching only when no output handle was given (not piped).
        unsafe {
            if GetStdHandle(STD_OUTPUT_HANDLE) == 0 {
                AttachConsole(ATTACH_PARENT_PROCESS);
            }
        }
    }
    // Started with no ROM (double-clicked): use the one it was built from, or a .nds file
    // in the exe's own folder.
    if args.first().is_none_or(|a| a.starts_with("--")) {
        let beside = std::env::current_exe().ok().and_then(|exe| {
            let dir = exe.parent()?.to_path_buf();
            std::fs::read_dir(dir).ok()?.filter_map(Result::ok).map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("nds")))
        });
        let found = default_rom.map(std::path::PathBuf::from).filter(|p| p.exists()).or(beside);
        if let Some(rom) = found {
            args.insert(0, rom.display().to_string());
        }
    }
    let Some(path) = args.first().filter(|a| !a.starts_with("--")) else {
        return fail(
            "The game's ROM wasn't found. Put the .nds file this program was built from next to it (or where it was when it was built), or start it with the ROM's path.\n\nCommand line: <exe> <rom.nds> [--interp] [--frames N] [--save F] [--screenshot F.png] [--press A-B:keys] [--touch A-B:x,y]",
            windowed,
        );
    };
    let frames = args.iter().position(|a| a == "--frames").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(60);
    let save = args.iter().position(|a| a == "--save").and_then(|i| args.get(i + 1)).map(std::path::PathBuf::from);
    let screenshot = args.iter().position(|a| a == "--screenshot").and_then(|i| args.get(i + 1)).map(std::path::PathBuf::from);
    let script = match parse_script(&args) {
        Ok(s) => s,
        Err(e) => return fail(&e, windowed),
    };
    let trace_from = args.iter().position(|a| a == "--trace-from").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(0);
    let real7 = !args.iter().position(|a| a == "--arm7").and_then(|i| args.get(i + 1)).is_some_and(|v| v == "hle");
    let wav = args.iter().position(|a| a == "--wav").and_then(|i| args.get(i + 1)).map(std::path::PathBuf::from);
    let frame_times = args.iter().position(|a| a == "--frame-times").and_then(|i| args.get(i + 1)).map(std::path::PathBuf::from);
    let harvest = args.iter().position(|a| a == "--harvest").and_then(|i| args.get(i + 1)).map(std::path::PathBuf::from);
    let opts = RunOptions { frames, save, screenshot, script, trace_from, real7, wav, frame_times, harvest, native: !args.iter().any(|a| a == "--interp"), native7: args.iter().any(|a| a == "--arm7-native"), trace: args.iter().any(|a| a == "--trace"), progress: false, frame_by_frame: false };
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => return fail(&format!("Can't read the ROM {path}: {e}"), windowed),
    };
    if rom_hash != 0 && fnv(&bytes, FNV_START) != rom_hash {
        return fail(
            &format!("{path} isn't the ROM this program was built from (its contents differ).\n\nEach recompiled program belongs to the exact ROM it was made from. To play a different dump or region, build a program from that ROM."),
            windowed,
        );
    }
    if let Some(folder) = args.iter().position(|a| a == "--replay").and_then(|i| args.get(i + 1)).map(std::path::PathBuf::from) {
        let (native, native7) = (opts.native, opts.native7);
        return run_on_big_stack(move || {
            let result = boot_with(bytes, funcs, extras, true).and_then(|mut cpu| {
                cpu.rt.enabled = native && cpu.rt.function_count() > 0;
                if let Some(a7) = cpu.arm7.as_mut() {
                    a7.rt.enabled = native7 && a7.rt.function_count() > 0;
                }
                replay(&mut cpu, &folder, rom_hash)
            });
            match result {
                Ok(r) => {
                    print!("{r}");
                    std::process::ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{e}");
                    std::process::ExitCode::FAILURE
                }
            }
        });
    }
    // Without --frames, play in a window; with it, run headless and report.
    #[cfg(windows)]
    if !args.iter().any(|a| a == "--frames") && !args.iter().any(|a| a == "--replay") {
        let save = opts.save.clone().or_else(|| Some(std::path::Path::new(path).with_extension("sav")));
        let title = Rom::parse(&bytes).map(|r| r.title).unwrap_or_default();
        // While playing, record run-time code next to the program, for the next build.
        let harvest = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("harvest")));
        let reports = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("reports")));
        let name = format!("{title} (recompiled)");
        let quit_after = args.iter().position(|a| a == "--quit-after").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok());
        let play = crate::window::PlayOptions { native: opts.native, native7: opts.native7, save, real7: opts.real7, harvest, reports, title: name.clone(), quit_after };
        return match crate::window::play(bytes, funcs, extras, name, play) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(e) => fail(&format!("The game stopped with a problem:\n\n{e}"), true),
        };
    }
    run_on_big_stack(move || match boot_with(bytes, funcs, extras, opts.real7) {
        Ok(mut cpu) => {
            print!("{}", run(&mut cpu, &opts));
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::ExitCode::FAILURE
        }
    })
}

/// Nested calls use the native stack, so run on a large one.
pub fn run_on_big_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(512 * 1024 * 1024)
        .spawn(f)
        .expect("start the emulation thread")
        .join()
        .expect("emulation thread")
}
