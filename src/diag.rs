//! Diagnostics: everything needed to find out where and why something went wrong.
//!
//! When the game stops on something it can't handle, the program panics, Windows reports a
//! crash, the game hangs, or the player asks for it (Ctrl+F11), a folder is written under
//! `crashes\` next to the exe: `report.txt` (build and PC, both processors' full state and the
//! code they ran most recently, hardware registers, events, performance so far), copies of
//! `settings.ini` and `controls.ini`, and for an exact replay `replay.txt` (every input since
//! the start) with `save-at-start.sav` (the save as it was then): time in the game is
//! deterministic, so `<exe> <rom> --replay <folder>` runs the same session again to the same
//! frame and state. Crashes and hangs also get `minidump.dmp` (open it with the `.pdb` kept in
//! the build's version folder).
//!
//! Diagnostics only observe: they never change how the game runs. Everything stays on this PC.

#![allow(unsafe_code)]

use crate::cpu::Cpu;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

// ---- Recent code (the ring itself lives in the core, where the CPUs fill it) ---------------

pub use nds_core::history::History;

// ---- Inputs, for replaying a session exactly --------------------------------------------------

/// No touch, in the input log.
const NO_TOUCH: u32 = u32::MAX;

/// Every change of the buttons and touch screen, by frame, since the start of the session.
#[derive(Default, Clone)]
pub struct InputLog {
    changes: Vec<(u64, u16, u32)>,
    last: Option<(u16, u32)>,
}

impl InputLog {
    /// The inputs the game will see during `frame` (call once per frame, before running it).
    pub fn record(&mut self, frame: u64, keys: u16, touch: Option<(u8, u8)>) {
        let t = touch.map_or(NO_TOUCH, |(x, y)| u32::from(x) << 8 | u32::from(y));
        if self.last != Some((keys, t)) {
            self.changes.push((frame, keys, t));
            self.last = Some((keys, t));
        }
    }

    pub fn to_text(&self, rom_hash: u64, frames: u64) -> String {
        let mut s = format!(
            "nds-recomp replay 1\n# Window timing: each frame runs to the start of line 192, then that line starts.\nrom {rom_hash:016x}\nframes {frames}\n# frame keys(KEYINPUT, active low) touch(x,y or -)\n"
        );
        for &(f, k, t) in &self.changes {
            let touch = if t == NO_TOUCH { "-".to_string() } else { format!("{},{}", t >> 8, t & 0xFF) };
            let _ = writeln!(s, "{f} {k:04x} {touch}");
        }
        s
    }

    /// Read a replay: (ROM hash, frames, inputs).
    pub fn parse(text: &str) -> Result<(u64, u64, InputLog), String> {
        let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
        if lines.next() != Some("nds-recomp replay 1") {
            return Err("not an nds-recomp replay (version 1)".into());
        }
        let mut rom = 0;
        let mut frames = 0;
        let mut log = InputLog::default();
        for l in lines {
            let mut w = l.split_whitespace();
            match (w.next(), w.next(), w.next()) {
                (Some("rom"), Some(h), None) => rom = u64::from_str_radix(h, 16).map_err(|e| e.to_string())?,
                (Some("frames"), Some(n), None) => frames = n.parse().map_err(|e: std::num::ParseIntError| e.to_string())?,
                (Some(f), Some(k), Some(t)) => {
                    let f: u64 = f.parse().map_err(|e: std::num::ParseIntError| format!("{l}: {e}"))?;
                    let k = u16::from_str_radix(k, 16).map_err(|e| format!("{l}: {e}"))?;
                    let touch = match t.split_once(',') {
                        Some((x, y)) => Some((x.parse::<u8>().map_err(|e| format!("{l}: {e}"))?, y.parse::<u8>().map_err(|e| format!("{l}: {e}"))?)),
                        None => None,
                    };
                    log.record(f, k, touch);
                }
                _ => return Err(format!("can't read the replay line \"{l}\"")),
            }
        }
        Ok((rom, frames, log))
    }

    /// The inputs in effect during `frame` (after `record`s up to it).
    pub fn at(&self, frame: u64) -> (u16, Option<(u8, u8)>) {
        let i = self.changes.partition_point(|c| c.0 <= frame);
        match i.checked_sub(1).map(|i| self.changes[i]) {
            Some((_, k, t)) => (k, (t != NO_TOUCH).then_some(((t >> 8) as u8, t as u8))),
            None => (0x03FF, None),
        }
    }
}

// ---- The report -----------------------------------------------------------------------------

/// What a report is about, beyond the CPUs.
pub struct Context<'a> {
    /// Folder name part: stopped, panic, crash, hang, manual.
    pub kind: &'a str,
    pub reason: &'a str,
    pub title: &'a str,
    pub rom_id: &'a str,
    pub rom_hash: u64,
    pub frame: u64,
    /// Performance so far (the session report's text).
    pub session: String,
    pub inputs: Option<&'a InputLog>,
    pub start_save: Option<&'a [u8]>,
    pub minidump: bool,
    pub events: bool,
}

fn beside_exe(name: &str) -> Option<PathBuf> {
    std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join(name)))
}

/// The `crashes` folder next to the exe.
pub fn crashes_dir() -> Option<PathBuf> {
    beside_exe("crashes")
}

/// Write a report folder under `dir`. Returns the folder.
pub fn write(dir: &Path, cx: &Context, cpu: Option<&Cpu>) -> Result<PathBuf, String> {
    let folder = dir.join(format!("{}-{}", crate::runtime::utc_stamp(), cx.kind));
    std::fs::create_dir_all(&folder).map_err(|e| format!("can't create {}: {e}", folder.display()))?;
    let mut r = String::new();
    let _ = writeln!(r, "Diagnostic report ({})", cx.kind);
    let _ = writeln!(r, "What happened: {}", cx.reason);
    let _ = writeln!(r, "Written (UTC): {}", crate::runtime::utc_stamp());
    let _ = writeln!(r, "Frame: {} ({:.1} s of play)\n", cx.frame, cx.frame as f64 / 59.8261);
    r.push_str("== Build and PC ==\n");
    let _ = writeln!(r, "Game: {} ({})", cx.title, cx.rom_id);
    let _ = writeln!(r, "Program: {}", std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default());
    let _ = match crate::runtime::build_info() {
        "" => writeln!(r, "Recompiler: Project Scars of Time (nds-recomp {}), running from the tool, not a built program", env!("CARGO_PKG_VERSION")),
        b => writeln!(r, "Recompiler: Project Scars of Time (nds-recomp {}), commit {b}", env!("CARGO_PKG_VERSION")),
    };
    r.push_str(&system_info());
    r.push('\n');
    if let Some(cpu) = cpu {
        let _ = writeln!(r, "State hash: {:016x} (a replay to frame {} must end with the same)\n", crate::runtime::state_hash(cpu), cx.frame);
        r.push_str(&cpu_state(cpu, "ARM9 (main processor)"));
        if let Some(a7) = &cpu.arm7 {
            r.push_str(&cpu_state(a7, "ARM7 (sound processor)"));
        }
        r.push_str(&hardware(cpu));
        if cx.events {
            r.push_str("== Events (things the program met but doesn't handle; counts) ==\n");
            if cpu.bus.unhandled.is_empty() {
                r.push_str("none\n");
            }
            for (k, n) in &cpu.bus.unhandled {
                let _ = writeln!(r, "{k} ×{n}");
            }
            r.push('\n');
        }
    } else {
        r.push_str("(The processors' state isn't available for this kind of report: see minidump.dmp.)\n\n");
    }
    r.push_str("== Performance so far ==\n");
    r.push_str(&cx.session);
    r.push('\n');
    let mut files = vec!["report.txt".to_string()];
    for name in ["settings.ini", "controls.ini"] {
        if let Some(p) = beside_exe(name).filter(|p| p.exists())
            && std::fs::copy(&p, folder.join(name)).is_ok()
        {
            files.push(name.into());
        }
    }
    if let Some(log) = cx.inputs {
        std::fs::write(folder.join("replay.txt"), log.to_text(cx.rom_hash, cx.frame)).map_err(|e| e.to_string())?;
        files.push("replay.txt".into());
        if let Some(save) = cx.start_save {
            std::fs::write(folder.join("save-at-start.sav"), save).map_err(|e| e.to_string())?;
            files.push("save-at-start.sav".into());
        }
    }
    if cx.minidump && write_minidump(&folder.join("minidump.dmp"), std::ptr::null()) {
        files.push("minidump.dmp".into());
    }
    let _ = writeln!(r, "== Files ==\n{}", files.join(", "));
    if cx.inputs.is_some() {
        let _ = writeln!(r, "Replay this session exactly: \"<program>\" \"<rom>\" --replay \"{}\"", folder.display());
    }
    std::fs::write(folder.join("report.txt"), r).map_err(|e| format!("can't write the report: {e}"))?;
    Ok(folder)
}

fn cpu_state(cpu: &Cpu, name: &str) -> String {
    let mut s = format!("== {name} ==\n");
    let _ = writeln!(s, "PC {:#010x} ({}), mode {:#04x}, CPSR {:#010x}, IRQs {}", cpu.pc, if cpu.t { "Thumb" } else { "ARM" }, cpu.mode, cpu.cpsr(), if cpu.irq_off { "off" } else { "on" });
    for row in 0..4 {
        let regs: Vec<String> = (0..4).map(|i| row * 4 + i).map(|i| format!("r{i:<2}={:08x}", cpu.r[i])).collect();
        let _ = writeln!(s, "  {}", regs.join("  "));
    }
    s.push_str(&cpu.banked_text());
    let _ = writeln!(s, "Call depth {}, stopping: {}{}", cpu.depth, cpu.stopping, if cpu.stopping { format!(" ({})", cpu.stop_reason) } else { String::new() });
    let _ = writeln!(
        s,
        "Code: {}; {} recompiled-function entries, {} interpreted instructions; code checks {} ({} didn't match)",
        if cpu.rt.enabled { format!("recompiled ({} functions)", cpu.rt.function_count()) } else { "interpreted".to_string() },
        cpu.stats.native_entries,
        cpu.stats.interp_insns,
        cpu.rt.checks,
        cpu.rt.mismatches
    );
    if let Some((addr, seg)) = cpu.rt.function_at(cpu.pc) {
        let _ = writeln!(s, "In recompiled function {addr:#010x} (segment {seg})");
    }
    let _ = writeln!(s, "Interrupts taken {}, thread switches {}, BIOS calls {:?}", cpu.stats.irqs, cpu.stats.switches, cpu.stats.swis);
    match &cpu.history {
        Some(h) => {
            let recent = h.recent();
            let _ = writeln!(s, "Last {} places code started (oldest first; n = recompiled, i = interpreted, t = Thumb; ×N = repeated):", recent.len());
            // Runs of the same place (a waiting loop) are shown once with a count.
            let mut runs: Vec<(u64, usize)> = Vec::new();
            for &e in &recent {
                match runs.last_mut() {
                    Some((last, n)) if *last == e => *n += 1,
                    _ => runs.push((e, 1)),
                }
            }
            let items: Vec<String> = runs
                .iter()
                .map(|&(e, n)| {
                    let base = format!("{:08x}{}{}", e as u32, if e >> 33 & 1 != 0 { "n" } else { "i" }, if e >> 32 & 1 != 0 { "t" } else { "" });
                    if n > 1 { format!("{base}×{n}") } else { base }
                })
                .collect();
            for chunk in items.chunks(8) {
                let _ = writeln!(s, "  {}", chunk.join("  "));
            }
        }
        None => s.push_str("(Recent code wasn't recorded: Advanced > Diagnostics > Crash reports was off at start.)\n"),
    }
    s.push('\n');
    s
}

fn hex_rows(s: &mut String, label: &str, base: u32, bytes: &[u8]) {
    let _ = writeln!(s, "{label}:");
    for (i, chunk) in bytes.chunks(32).enumerate() {
        if chunk.iter().all(|&b| b == 0) {
            continue;
        }
        let words: Vec<String> = chunk.chunks(4).map(|w| format!("{:08x}", u32::from_le_bytes([w[0], w[1], w[2], w[3]]))).collect();
        let _ = writeln!(s, "  {:08x}: {}", base + (i * 32) as u32, words.join(" "));
    }
}

fn hardware(cpu: &Cpu) -> String {
    let b = &cpu.bus;
    let w = |io: &[u8], o: usize| u32::from_le_bytes([io[o], io[o + 1], io[o + 2], io[o + 3]]);
    let mut s = String::from("== Hardware ==\n");
    let _ = writeln!(s, "ARM9 IE {:08x} IF {:08x} IME {}", w(&b.io, 0x210), w(&b.io, 0x214), w(&b.io, 0x208) & 1);
    let o = b.other_io();
    let _ = writeln!(s, "ARM7 IE {:08x} IF {:08x} IME {}", w(o, 0x210), w(o, 0x214), w(o, 0x208) & 1);
    let _ = writeln!(s, "Display A DISPCNT {:08x}, B {:08x}; POWCNT {:04x}; VRAMCNT A-I {:02x?}", w(&b.io, 0), w(&b.io, 0x1000), b.io16(0x0400_0304), &b.io[0x240..0x24A]);
    let _ = writeln!(s, "Time: {} ticks (frame {})", b.now, b.frame);
    hex_rows(&mut s, "ARM9 I/O 04000000-040002FF (non-zero rows)", 0x0400_0000, &b.io[..0x300]);
    hex_rows(&mut s, "ARM9 I/O 04001000-0400106F (engine B)", 0x0400_1000, &b.io[0x1000..0x1070]);
    hex_rows(&mut s, "ARM7 I/O 04000000-040002FF (non-zero rows)", 0x0400_0000, &o[..0x300]);
    hex_rows(&mut s, "ARM7 sound 04000400-0400051F", 0x0400_0400, &o[0x400..0x520]);
    s.push('\n');
    s
}

/// Windows version, CPU, memory, display, sound device, timer.
pub fn system_info() -> String {
    let mut s = String::new();
    let os = reg_string(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "ProductName");
    let ver = reg_string(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "DisplayVersion");
    let build = reg_string(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "CurrentBuild");
    let _ = writeln!(s, "Windows: {} {} (build {})", os.unwrap_or_default(), ver.unwrap_or_default(), build.unwrap_or_default());
    let cpu = reg_string(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0", "ProcessorNameString");
    let _ = writeln!(s, "CPU: {} ({} logical processors)", cpu.unwrap_or_default().trim(), std::env::var("NUMBER_OF_PROCESSORS").unwrap_or_default());
    // SAFETY: plain queries into zeroed structures sized as Windows expects.
    unsafe {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut m: MEMORYSTATUSEX = std::mem::zeroed();
        m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut m) != 0 {
            let _ = writeln!(s, "Memory: {:.1} GB, {:.1} GB free", m.ullTotalPhys as f64 / 1e9, m.ullAvailPhys as f64 / 1e9);
        }
        use windows_sys::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
        let mut d: DEVMODEW = std::mem::zeroed();
        d.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        if EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut d) != 0 {
            let _ = writeln!(s, "Display: {}x{} at {} Hz", d.dmPelsWidth, d.dmPelsHeight, d.dmDisplayFrequency);
        }
        use windows_sys::Win32::Media::Audio::{WAVEOUTCAPSW, waveOutGetDevCapsW};
        let mut c: WAVEOUTCAPSW = std::mem::zeroed();
        // WAVE_MAPPER (-1): the default output device.
        if waveOutGetDevCapsW(usize::MAX, &mut c, std::mem::size_of::<WAVEOUTCAPSW>() as u32) == 0 {
            let name = c.szPname; // a copy: the structure is packed
            let len = name.iter().position(|&ch| ch == 0).unwrap_or(name.len());
            let _ = writeln!(s, "Sound: {}", String::from_utf16_lossy(&name[..len]));
        }
    }
    s.push_str("Timer: 1 ms resolution requested while playing\n");
    s
}

/// A text value under HKEY_LOCAL_MACHINE.
pub fn reg_value(key: &str, value: &str) -> Option<String> {
    reg_string(key, value)
}

fn reg_string(key: &str, value: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let (k, v) = (crate::menubar::wide(key), crate::menubar::wide(value));
    let mut buf = [0u16; 256];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: NUL-terminated strings; the buffer and its size in bytes.
    let ok = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, k.as_ptr(), v.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut len) } == 0;
    ok.then(|| {
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..n])
    })
}

/// Write a minidump of this process (all threads' stacks and state), with the exception that
/// caused a crash if there is one.
pub fn write_minidump(path: &Path, exception: *const windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CREATE_ALWAYS, CreateFileW, FILE_ATTRIBUTE_NORMAL};
    use windows_sys::Win32::System::Diagnostics::Debug::{MINIDUMP_EXCEPTION_INFORMATION, MiniDumpWithThreadInfo, MiniDumpWriteDump};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId};
    let p = crate::menubar::wide(&path.display().to_string());
    // SAFETY: creating our own file and asking dbghelp (a System32 DLL) to write this
    // process's dump into it; the exception record, if any, comes from Windows.
    unsafe {
        let file = CreateFileW(p.as_ptr(), GENERIC_WRITE, 0, std::ptr::null(), CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, 0);
        if file == INVALID_HANDLE_VALUE {
            return false;
        }
        let info = MINIDUMP_EXCEPTION_INFORMATION { ThreadId: GetCurrentThreadId(), ExceptionPointers: exception.cast_mut(), ClientPointers: 0 };
        let ok = MiniDumpWriteDump(
            GetCurrentProcess(),
            GetCurrentProcessId(),
            file,
            MiniDumpWithThreadInfo,
            if exception.is_null() { std::ptr::null() } else { &info },
            std::ptr::null(),
            std::ptr::null(),
        ) != 0;
        CloseHandle(file);
        ok
    }
}

// ---- Program crashes and panics ---------------------------------------------------------------

static PANIC: Mutex<Option<String>> = Mutex::new(None);

/// Remember the message, place and backtrace of a panic, for the report the emulation thread
/// writes when it catches it.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let place = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        let msg = info.payload().downcast_ref::<&str>().map(|s| (*s).to_string()).or_else(|| info.payload().downcast_ref::<String>().cloned()).unwrap_or_default();
        let bt = std::backtrace::Backtrace::force_capture();
        let text = format!("{msg}\nat {place}\nthread {}\n\nBacktrace:\n{bt}", std::thread::current().name().unwrap_or("?"));
        if let Ok(mut p) = PANIC.lock() {
            *p = Some(text);
        }
    }));
}

pub fn take_panic() -> Option<String> {
    PANIC.lock().ok().and_then(|mut p| p.take())
}

/// On a Windows crash (access violation and the like), write `crashes\<time>-crash\` with a
/// minidump before the program ends.
pub fn install_crash_handler() {
    use windows_sys::Win32::System::Diagnostics::Debug::{EXCEPTION_POINTERS, SetUnhandledExceptionFilter};
    unsafe extern "system" fn on_crash(e: *const EXCEPTION_POINTERS) -> i32 {
        if let Some(dir) = crashes_dir() {
            let folder = dir.join(format!("{}-crash", crate::runtime::utc_stamp()));
            if std::fs::create_dir_all(&folder).is_ok() {
                let _ = write_minidump(&folder.join("minidump.dmp"), e);
                // SAFETY: Windows passes a valid record while the filter runs.
                let code = unsafe { e.as_ref().and_then(|e| e.ExceptionRecord.as_ref()).map_or(0, |r| r.ExceptionCode) };
                let text = format!(
                    "Diagnostic report (crash)\nWhat happened: Windows stopped the program (exception {code:#010x})\nWritten (UTC): {}\n\n{}\nOpen minidump.dmp in a debugger with the .pdb from the build's version folder.\n",
                    crate::runtime::utc_stamp(),
                    system_info()
                );
                let _ = std::fs::write(folder.join("report.txt"), text);
            }
        }
        0 // EXCEPTION_CONTINUE_SEARCH: Windows ends the program as usual
    }
    // SAFETY: installing our own top-level filter.
    unsafe { SetUnhandledExceptionFilter(Some(on_crash)) };
}

/// True when `name` is one this program wrote: a report or crash folder
/// (`YYYY-MM-DD_HHMMSS-...`) or a session report (`session-YYYY-MM-DD_HHMMSS.txt`).
fn is_report_name(name: &str) -> bool {
    fn stamped(b: &[u8], end: u8) -> bool {
        b.len() >= 18
            && b[..18].iter().enumerate().all(|(i, &c)| match i {
                4 | 7 => c == b'-',
                10 => c == b'_',
                17 => c == end,
                _ => c.is_ascii_digit(),
            })
    }
    match name.strip_prefix("session-") {
        Some(rest) => rest.len() == 21 && rest.ends_with(".txt") && stamped(rest.as_bytes(), b'.'),
        None => stamped(name.as_bytes(), b'-'),
    }
}

/// Keep only the newest `keep` entries (folders or files) in `dir`.
/// Only entries this program named (stamped report/crash folders and
/// `session-<stamp>.txt` reports) are counted or deleted, so anything the
/// player put there stays.
pub fn prune(dir: &Path, keep: usize) {
    let Ok(read) = std::fs::read_dir(dir) else { return };
    let mut names: Vec<PathBuf> = read
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| is_report_name(&n.to_string_lossy())))
        .collect();
    // Names start with the UTC time, so they sort oldest first.
    names.sort();
    let extra = names.len().saturating_sub(keep);
    for p in names.into_iter().take(extra) {
        let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_log_round_trip() {
        let mut log = InputLog::default();
        log.record(1, 0x03FF, None);
        log.record(2, 0x03FF, None);
        log.record(5, 0x03FE, Some((10, 20)));
        log.record(9, 0x03FF, None);
        let (rom, frames, back) = InputLog::parse(&log.to_text(0xABC, 12)).unwrap();
        assert_eq!((rom, frames), (0xABC, 12));
        assert_eq!(back.at(1), (0x03FF, None));
        assert_eq!(back.at(4), (0x03FF, None));
        assert_eq!(back.at(5), (0x03FE, Some((10, 20))));
        assert_eq!(back.at(8), (0x03FE, Some((10, 20))));
        assert_eq!(back.at(100), (0x03FF, None));
    }

    #[test]
    fn prune_counts_only_report_names() {
        assert!(is_report_name("2026-12-25_091500-crash"));
        assert!(is_report_name("2026-12-25_091500-report"));
        assert!(is_report_name("session-2026-12-25_091500.txt"));
        assert!(!is_report_name("notes.txt"));
        assert!(!is_report_name("session-notes.txt"));
        assert!(!is_report_name("2026-12-25 091500-crash"));
        assert!(!is_report_name("2026-12-25_0915-crash"));
        assert!(!is_report_name("a026-12-25_091500-crash"));
    }

}
