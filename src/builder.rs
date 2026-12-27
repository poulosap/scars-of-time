//! The builder window: `nds-recomp.exe` started with no arguments (double-clicked).
//!
//! Pick your ROM, see the prerequisites checked (✓/✗, with a button to open the
//! official download page of anything missing: nothing is downloaded or installed by itself),
//! choose options, and build with installer-style progress: a bar per step and an overall bar
//! with the time left, from real counts (intro frames, crates compiled) and how long the last
//! build took on this PC. "Show details" shows the full log; Cancel stops the build and
//! everything it started. When it's done: Play, Open folder, and the Saves and Versions windows
//! (restore or import saves, export one, go back to an earlier build).
//!
//! The build itself is the same `nds-recomp build` command, run as a child process, so the
//! recompiled game is exactly what the command line makes.

#![allow(unsafe_code)]

use crate::menubar::wide;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, Ordering};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// ---- Prerequisites ------------------------------------------------------------------------------

/// One check: what, whether it's there, details, and where to get it if not.
struct Check {
    what: &'static str,
    ok: bool,
    detail: String,
    get: Option<&'static str>,
    /// Needed to build (else only to play, or optional).
    needed: bool,
}

fn run_text(cmd: &str, args: &[&str]) -> Option<String> {
    let mut c = std::process::Command::new(cmd);
    c.args(args);
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c.output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

fn free_gb(path: &Path) -> Option<f64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut dir = path.to_path_buf();
    while !dir.exists() {
        dir = dir.parent()?.to_path_buf();
    }
    let p = wide(&dir.display().to_string());
    let mut free = 0u64;
    // SAFETY: NUL-terminated path; Windows fills the one counter asked for.
    let ok = unsafe { GetDiskFreeSpaceExW(p.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) } != 0;
    ok.then_some(free as f64 / 1e9)
}

fn checks(rom: Option<&Path>, out: Option<&Path>) -> Vec<Check> {
    let mut v = Vec::new();
    let cargo = run_text("cargo", &["--version"]);
    let rustc = run_text("rustc", &["--version"]);
    v.push(Check {
        what: "Rust (cargo and rustc)",
        ok: cargo.is_some() && rustc.is_some(),
        detail: match (&cargo, &rustc) {
            (Some(c), Some(r)) => format!("{c}; {r}"),
            _ => "not found: install Rust with rustup".into(),
        },
        get: Some("https://rustup.rs/"),
        needed: true,
    });
    // The Visual Studio Build Tools' C++ tools (the linker and Windows libraries Rust needs).
    let vswhere = std::env::var("ProgramFiles(x86)").map(|p| PathBuf::from(p).join(r"Microsoft Visual Studio\Installer\vswhere.exe")).ok();
    let vs = vswhere.filter(|p| p.exists()).and_then(|p| {
        run_text(&p.display().to_string(), &["-latest", "-products", "*", "-requires", "Microsoft.VisualStudio.Component.VC.Tools.x86.x64", "-property", "displayName"])
    });
    v.push(Check {
        what: "C++ build tools (Visual Studio Build Tools)",
        ok: vs.as_ref().is_some_and(|s| !s.is_empty()),
        detail: vs.filter(|s| !s.is_empty()).unwrap_or_else(|| "not found: install \"Desktop development with C++\"".into()),
        get: Some("https://visualstudio.microsoft.com/visual-cpp-build-tools/"),
        needed: true,
    });
    let sdk = crate::diag::reg_value(r"SOFTWARE\Microsoft\Windows Kits\Installed Roots", "KitsRoot10");
    v.push(Check { what: "Windows SDK", ok: sdk.is_some(), detail: sdk.unwrap_or_else(|| "not found (comes with the C++ build tools)".into()), get: Some("https://developer.microsoft.com/windows/downloads/windows-sdk/"), needed: true });
    // The generated workspace uses `nds-core` from the recompiler's source, found at run time.
    let src = crate::codegen::find_runtime_crate();
    v.push(Check {
        what: "Recompiler source (the nds-recomp folder)",
        ok: src.is_some(),
        detail: src.map_or_else(|| "not found: keep this program next to its nds-recomp source folder".into(), |p| p.display().to_string()),
        get: None,
        needed: true,
    });
    let cache = std::env::var("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|_| std::env::var("USERPROFILE").map(|h| PathBuf::from(h).join(".cargo")))
        .map(|p| p.join("registry").join("cache"))
        .ok()
        .filter(|p| p.exists());
    v.push(Check {
        what: "Crates on this PC (offline build)",
        ok: cache.is_some(),
        detail: if cache.is_some() { "found; a build works offline".into() } else { "none yet: the first build needs \"Allow downloading\" ticked once".into() },
        get: None,
        needed: false,
    });
    let target = out.or(rom).map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let gb = free_gb(&target);
    v.push(Check { what: "Free disk space (about 6 GB while building)", ok: gb.is_some_and(|g| g >= 6.0), detail: gb.map_or("unknown".into(), |g| format!("{g:.0} GB free")), get: None, needed: true });
    let rom_check = rom.map(|p| match std::fs::read(p) {
        Ok(b) => match crate::rom::Rom::parse(&b) {
            Ok(r) => (true, format!("{} ({}): supported", r.title, String::from_utf8_lossy(b.get(0x0C..0x10).unwrap_or_default()))),
            Err(e) => (false, format!("not a Nintendo DS ROM this can read: {e}")),
        },
        Err(e) => (false, format!("can't read it: {e}")),
    });
    v.push(Check {
        what: "Your ROM",
        ok: rom_check.as_ref().is_some_and(|r| r.0),
        detail: rom_check.map_or("choose your ROM above".into(), |r| r.1),
        get: None,
        needed: true,
    });
    let build = crate::diag::reg_value(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "CurrentBuild").and_then(|b| b.parse::<u32>().ok());
    v.push(Check { what: "Windows 10 (1607) or later, to play", ok: build.is_some_and(|b| b >= 14393), detail: build.map_or("unknown".into(), |b| format!("build {b}")), get: None, needed: false });
    // SAFETY: a plain count of sound output devices.
    let sound = unsafe { windows_sys::Win32::Media::Audio::waveOutGetNumDevs() };
    v.push(Check { what: "A sound device, to play", ok: sound > 0, detail: format!("{sound} found"), get: None, needed: false });
    let mut pad = crate::controls::Pad::default();
    pad.poll();
    v.push(Check { what: "A controller (optional)", ok: pad.connected(), detail: pad.describe().unwrap_or_else(|| "none now; keyboard works, and one can be plugged in any time".into()), get: None, needed: false });
    v
}

// ---- Steps, timing and the remembered last build -------------------------------------------------

const STEPS: [&str; 6] = ["Checking your ROM", "Playing the intro to record code", "Studying the code", "Writing it out as Rust", "Compiling for this PC", "Finishing and backing up"];
/// First-build estimates (seconds) per step; afterwards, the last build's times on this PC.
const FIRST_GUESS: [f64; 6] = [1.0, 40.0, 20.0, 30.0, 1500.0, 20.0];

fn tool_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)).unwrap_or_default()
}

fn load_times() -> [f64; 6] {
    let mut t = FIRST_GUESS;
    if let Ok(text) = std::fs::read_to_string(tool_dir().join("builder.ini")) {
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=')
                && let (Some(i), Ok(secs)) = (k.trim().strip_prefix("step").and_then(|n| n.parse::<usize>().ok()), v.trim().parse::<f64>())
                && i < 6
            {
                t[i] = secs.max(0.5);
            }
        }
    }
    t
}

fn save_times(t: &[f64; 6]) {
    let mut s = String::from("; How long each build step took last time on this PC (seconds), for \"time left\".\n");
    for (i, v) in t.iter().enumerate() {
        s += &format!("step{i} = {v:.1}\n");
    }
    let _ = std::fs::write(tool_dir().join("builder.ini"), s);
}

// ---- The window ---------------------------------------------------------------------------------

const ID_ROM: usize = 1;
const ID_BROWSE: usize = 2;
const ID_CHECKS: usize = 3;
const ID_GET: usize = 4;
const ID_RECHECK: usize = 5;
const ID_HARVEST: usize = 6;
const ID_ONLINE: usize = 7;
const ID_VERIFY: usize = 8;
const ID_TIMINGS: usize = 9;
const ID_SPARE: usize = 18;
const ID_PRIORITY: usize = 19;
const ID_BUILD: usize = 10;
const ID_CANCEL: usize = 11;
const ID_DETAILS: usize = 12;
const ID_LOG: usize = 13;
const ID_PLAY: usize = 14;
const ID_FOLDER: usize = 15;
const ID_SAVES: usize = 16;
const ID_VERSIONS: usize = 17;
const WM_BUILD_LINE: u32 = WM_APP + 1;
const WM_BUILD_DONE: u32 = WM_APP + 2;
const PBM_SETRANGE32: u32 = 0x0406;
const PBM_SETPOS: u32 = 0x0402;
const BM_GETCHECK: u32 = 0x00F0;
const BM_SETCHECK: u32 = 0x00F1;

struct Ui {
    hwnd: HWND,
    rom: HWND,
    checks: HWND,
    step_label: HWND,
    step_bar: HWND,
    overall_label: HWND,
    overall_bar: HWND,
    log: HWND,
    build: HWND,
    cancel: HWND,
    finish: [HWND; 4],
    opts: [HWND; 6],
    details_shown: bool,
    missing_links: Vec<&'static str>,
    /// While building: the child process's job (killing it stops cargo and rustc too).
    job: isize,
    cancelled: bool,
    started: Option<std::time::Instant>,
    step: usize,
    step_started: std::time::Instant,
    times: [f64; 6],
    measured: [f64; 6],
    frac: f64,
    log_text: String,
    out_dir: Option<PathBuf>,
}

static UI: Mutex<Option<Ui>> = Mutex::new(None);
static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
static MAIN: AtomicIsize = AtomicIsize::new(0);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn send(h: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    // SAFETY: a message to one of our live windows.
    unsafe { SendMessageW(h, msg, wp, lp) }
}

fn set_text(h: HWND, s: &str) {
    let t = wide(s);
    // SAFETY: NUL-terminated text to a live window.
    unsafe { SetWindowTextW(h, t.as_ptr()) };
}

fn get_text(h: HWND) -> String {
    // SAFETY: reading a live window's text into a buffer of the length it reports.
    unsafe {
        let n = GetWindowTextLengthW(h) as usize;
        let mut b = vec![0u16; n + 1];
        let got = GetWindowTextW(h, b.as_mut_ptr(), b.len() as i32) as usize;
        String::from_utf16_lossy(&b[..got])
    }
}

fn show(h: HWND, on: bool) {
    // SAFETY: a live window of ours.
    unsafe { ShowWindow(h, if on { SW_SHOW } else { SW_HIDE }) };
}

fn enable(h: HWND, on: bool) {
    // SAFETY: a live window of ours.
    unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow(h, i32::from(on)) };
}

fn checked(h: HWND) -> bool {
    send(h, BM_GETCHECK, 0, 0) == 1
}

fn message(owner: HWND, title: &str, text: &str) {
    crate::menubar::message(owner, title, text);
}

/// The output folder for a ROM: `<ROM name> (native)` beside it.
fn out_for(rom: &Path) -> PathBuf {
    let stem = rom.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "game".into());
    rom.parent().unwrap_or(Path::new(".")).join(format!("{stem} (native)"))
}

fn refresh_checks() {
    let Some((rom_h, checks_h)) = lock(&UI).as_ref().map(|u| (u.rom, u.checks)) else { return };
    let rom = Some(PathBuf::from(get_text(rom_h))).filter(|p| p.is_file());
    let out = rom.as_deref().map(out_for);
    let list = checks(rom.as_deref(), out.as_deref());
    let mut text = String::new();
    let mut links = Vec::new();
    for c in &list {
        let mark = if c.ok { "✓" } else if c.needed { "✗" } else { "–" };
        text += &format!("{mark}  {}: {}\r\n", c.what, c.detail);
        if !c.ok && let Some(g) = c.get {
            links.push(g);
        }
    }
    let ready = list.iter().all(|c| c.ok || !c.needed);
    text += if ready { "\r\nReady to build." } else { "\r\nSomething needed is missing (✗): see above." };
    set_text(checks_h, &text);
    if let Some(u) = lock(&UI).as_mut() {
        u.out_dir = out;
        enable(u.build, ready && u.job == 0);
        u.missing_links = links;
    }
}

fn browse(owner: HWND) {
    if let Some(p) = open_file(owner, "Choose your Nintendo DS ROM", &[("Nintendo DS ROM (*.nds)", "*.nds")]) {
        if let Some(h) = lock(&UI).as_ref().map(|u| u.rom) {
            set_text(h, &p.display().to_string());
        }
        refresh_checks();
    }
}

/// A file-open dialog. Filters: (description, pattern).
fn open_file(owner: HWND, title: &str, filters: &[(&str, &str)]) -> Option<PathBuf> {
    file_dialog(owner, title, filters, None)
}

fn file_dialog(owner: HWND, title: &str, filters: &[(&str, &str)], save_name: Option<&str>) -> Option<PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{GetOpenFileNameW, GetSaveFileNameW, OFN_FILEMUSTEXIST, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW};
    let mut filter: Vec<u16> = Vec::new();
    for (d, p) in filters {
        filter.extend(d.encode_utf16().chain([0]));
        filter.extend(p.encode_utf16().chain([0]));
    }
    filter.push(0);
    let mut buf = vec![0u16; 1024];
    if let Some(n) = save_name {
        for (i, c) in n.encode_utf16().take(1000).enumerate() {
            buf[i] = c;
        }
    }
    let t = wide(title);
    // SAFETY: a zeroed OPENFILENAMEW filled with valid, live buffers.
    unsafe {
        let mut o: OPENFILENAMEW = std::mem::zeroed();
        o.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        o.hwndOwner = owner;
        o.lpstrFilter = filter.as_ptr();
        o.lpstrFile = buf.as_mut_ptr();
        o.nMaxFile = buf.len() as u32;
        o.lpstrTitle = t.as_ptr();
        let ok = if save_name.is_some() {
            o.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST;
            GetSaveFileNameW(&mut o)
        } else {
            o.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST;
            GetOpenFileNameW(&mut o)
        };
        if ok == 0 {
            return None;
        }
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..n])))
}

fn open_url(url: &str) {
    let (op, u) = (wide("open"), wide(url));
    // SAFETY: NUL-terminated strings; the default browser opens the page.
    unsafe { windows_sys::Win32::UI::Shell::ShellExecuteW(0, op.as_ptr(), u.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL) };
}

fn launch(exe: &Path) {
    let (op, p) = (wide("open"), wide(&exe.display().to_string()));
    let dir = exe.parent().map(|d| wide(&d.display().to_string()));
    // SAFETY: NUL-terminated strings; starts the built game.
    unsafe {
        windows_sys::Win32::UI::Shell::ShellExecuteW(0, op.as_ptr(), p.as_ptr(), std::ptr::null(), dir.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()), SW_SHOWNORMAL)
    };
}

// ---- Building ------------------------------------------------------------------------------------

fn start_build() {
    let Some((hwnd, rom_h, opts)) = lock(&UI).as_ref().map(|u| (u.hwnd, u.rom, u.opts)) else { return };
    let rom = PathBuf::from(get_text(rom_h));
    let mut args = vec!["build".to_string(), rom.display().to_string(), "--progress".into()];
    if !checked(opts[0]) {
        args.push("--no-play-code".into());
    }
    if checked(opts[1]) {
        args.push("--allow-online".into());
    }
    if checked(opts[2]) {
        args.push("--verify".into());
    }
    if checked(opts[3]) {
        args.push("--timings".into());
    }
    if checked(opts[4]) {
        // Half the cores (at least one): the PC stays smoother; the game built is the same.
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        args.extend(["--jobs".into(), (cores / 2).max(1).to_string()]);
    }
    if checked(opts[5]) {
        args.push("--normal-priority".into());
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(&args).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return message(hwnd, "Build", &format!("Couldn't start the build: {e}")),
    };
    // A job that ends everything the build starts (cargo, rustc) when it is cancelled.
    let job = {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        // SAFETY: creating our own job object and putting our own child process in it.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(job, JobObjectExtendedLimitInformation, (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(), std::mem::size_of_val(&info) as u32);
            AssignProcessToJobObject(job, child.as_raw_handle() as isize);
            job
        }
    };
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let read = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            use std::io::BufRead;
            if let Some(p) = pipe {
                for line in std::io::BufReader::new(p).lines().map_while(Result::ok) {
                    lock(&LINES).push(line);
                    // SAFETY: posting to our window (ignored if it is gone).
                    unsafe { PostMessageW(MAIN.load(Ordering::Acquire), WM_BUILD_LINE, 0, 0) };
                }
            }
        })
    };
    let t1 = read(out.map(|o| Box::new(o) as Box<dyn std::io::Read + Send>));
    let t2 = read(err.map(|o| Box::new(o) as Box<dyn std::io::Read + Send>));
    std::thread::spawn(move || {
        let ok = child.wait().is_ok_and(|s| s.success());
        let _ = (t1.join(), t2.join());
        // SAFETY: posting to our window (ignored if it is gone).
        unsafe { PostMessageW(MAIN.load(Ordering::Acquire), WM_BUILD_DONE, usize::from(ok), 0) };
    });
    if let Some(u) = lock(&UI).as_mut() {
        u.job = job;
        u.started = Some(std::time::Instant::now());
        u.step = 0;
        u.step_started = std::time::Instant::now();
        u.frac = 0.0;
        u.measured = [0.0; 6];
        u.log_text.clear();
        enable(u.build, false);
        enable(u.cancel, true);
        for h in u.finish {
            show(h, false);
        }
        set_text(u.step_label, "Starting ...");
    }
}

fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s >= 60 { format!("about {} min {:02} s", s / 60, s % 60) } else { format!("about {s} s") }
}

/// Show the build's latest lines: progress updates the bars; everything goes into the log.
fn take_lines() {
    let lines: Vec<String> = std::mem::take(&mut *lock(&LINES));
    let mut guard = lock(&UI);
    let Some(u) = guard.as_mut() else { return };
    for l in lines {
        if let Some(rest) = l.strip_prefix("@progress ") {
            let n: Vec<u64> = rest.split_whitespace().filter_map(|v| v.parse().ok()).collect();
            if let [step, done, total] = n[..] {
                let step = step as usize;
                if step != u.step {
                    // A new step: the one before took this long.
                    u.measured[u.step] = u.step_started.elapsed().as_secs_f64();
                    u.step = step.min(5);
                    u.step_started = std::time::Instant::now();
                }
                u.frac = if total == 0 { 0.0 } else { (done as f64 / total as f64).min(1.0) };
            }
            continue;
        }
        u.log_text += &l;
        u.log_text += "\r\n";
    }
    // Bars and labels.
    let step_secs = u.times[u.step];
    let left_this = (1.0 - u.frac) * step_secs.max(u.step_started.elapsed().as_secs_f64() / u.frac.max(0.02) - u.step_started.elapsed().as_secs_f64()).min(step_secs * 3.0);
    let left: f64 = left_this + u.times[u.step + 1..].iter().sum::<f64>();
    let total: f64 = u.times.iter().sum();
    let done_before: f64 = u.times[..u.step].iter().sum();
    let overall = ((done_before + u.frac * step_secs) / total).clamp(0.0, 1.0);
    set_text(u.step_label, &format!("Step {} of 6: {}  ({:.0}%)", u.step + 1, STEPS[u.step], u.frac * 100.0));
    send(u.step_bar, PBM_SETPOS, (u.frac * 1000.0) as usize, 0);
    send(u.overall_bar, PBM_SETPOS, (overall * 1000.0) as usize, 0);
    let elapsed = u.started.map_or(0.0, |s| s.elapsed().as_secs_f64());
    set_text(
        u.overall_label,
        &format!("Overall {:.0}%, {} so far, {} left. Compiling runs at below-normal priority: the PC stays usable.", overall * 100.0, fmt_time(elapsed).trim_start_matches("about "), fmt_time(left)),
    );
    if u.details_shown {
        set_text(u.log, &u.log_text);
        let n = get_text(u.log).encode_utf16().count();
        send(u.log, 0x00B1, n, n as isize); // EM_SETSEL to the end
        send(u.log, 0x00B7, 0, 0); // EM_SCROLLCARET
    }
}

fn build_done(ok: bool) {
    take_lines();
    let mut guard = lock(&UI);
    let Some(u) = guard.as_mut() else { return };
    // SAFETY: our own job handle.
    unsafe { windows_sys::Win32::Foundation::CloseHandle(u.job) };
    let cancelled = std::mem::take(&mut u.cancelled);
    u.job = 0;
    enable(u.cancel, false);
    enable(u.build, true);
    if ok {
        u.measured[u.step] = u.step_started.elapsed().as_secs_f64();
        if u.measured.iter().all(|&t| t > 0.0) || u.measured[4] > 0.0 {
            let mut t = u.times;
            for (i, &m) in u.measured.iter().enumerate() {
                if m > 0.0 {
                    t[i] = m;
                }
            }
            save_times(&t);
            u.times = t;
        }
        send(u.step_bar, PBM_SETPOS, 1000, 0);
        send(u.overall_bar, PBM_SETPOS, 1000, 0);
        let took = u.started.map_or(0.0, |s| s.elapsed().as_secs_f64());
        set_text(u.step_label, "Your game is ready.");
        set_text(u.overall_label, &format!("Built in {}. Play it, or find it in its folder.", fmt_time(took).trim_start_matches("about ")));
        for h in u.finish {
            show(h, true);
        }
    } else {
        set_text(u.step_label, if cancelled { "Build cancelled." } else { "The build didn't finish: see the details below." });
        if !cancelled && !u.details_shown {
            u.details_shown = true;
            show(u.log, true);
            set_text(u.log, &u.log_text);
        }
    }
}

fn cancel_build() {
    let mut guard = lock(&UI);
    if let Some(u) = guard.as_mut()
        && u.job != 0
    {
        // SAFETY: ends every process in our own job (the build, cargo, rustc).
        unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(u.job, 1) };
        u.cancelled = true;
        set_text(u.step_label, "Cancelling ...");
    }
}

fn built_exe() -> Option<PathBuf> {
    let (rom_h, out) = lock(&UI).as_ref().map(|u| (u.rom, u.out_dir.clone()))?;
    let rom = PathBuf::from(get_text(rom_h));
    let stem = rom.file_stem()?.to_string_lossy().into_owned();
    Some(out?.join(format!("{stem}.exe"))).filter(|p| p.exists())
}

unsafe extern "system" fn proc_(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let (id, code) = (wp & 0xFFFF, (wp >> 16) & 0xFFFF);
            match id {
                ID_BROWSE => browse(hwnd),
                ID_RECHECK => refresh_checks(),
                ID_ROM if code == 0x0200 /* EN_KILLFOCUS */ => refresh_checks(),
                ID_GET => {
                    let links = lock(&UI).as_ref().map(|u| u.missing_links.clone()).unwrap_or_default();
                    if links.is_empty() {
                        message(hwnd, "Download pages", "Nothing needed is missing.");
                    }
                    for l in links {
                        open_url(l);
                    }
                }
                ID_BUILD => start_build(),
                ID_CANCEL => cancel_build(),
                ID_DETAILS => {
                    let mut guard = lock(&UI);
                    if let Some(u) = guard.as_mut() {
                        u.details_shown = !u.details_shown;
                        show(u.log, u.details_shown);
                        set_text(u.log, &u.log_text);
                    }
                }
                ID_PLAY => match built_exe() {
                    Some(e) => launch(&e),
                    None => message(hwnd, "Play", "The game hasn't been built yet."),
                },
                ID_FOLDER => {
                    if let Some(d) = lock(&UI).as_ref().and_then(|u| u.out_dir.clone()) {
                        crate::menubar::open_folder(&d);
                    }
                }
                ID_SAVES => {
                    let rom = lock(&UI).as_ref().map(|u| PathBuf::from(get_text(u.rom)));
                    if let Some(r) = rom.filter(|r| r.is_file()) {
                        saves_window(hwnd, &r);
                    } else {
                        message(hwnd, "Saves", "Choose your ROM first: its save is kept beside it.");
                    }
                }
                ID_VERSIONS => {
                    if let Some(d) = lock(&UI).as_ref().and_then(|u| u.out_dir.clone()) {
                        versions_window(hwnd, &d);
                    }
                }
                _ => {}
            }
            0
        }
        WM_BUILD_LINE => {
            take_lines();
            0
        }
        WM_BUILD_DONE => {
            build_done(wp != 0);
            0
        }
        WM_CLOSE => {
            let building = lock(&UI).as_ref().is_some_and(|u| u.job != 0);
            if building {
                let (t, c) = (wide("A build is running. Stop it and close?"), wide("Project Scars of Time"));
                // SAFETY: NUL-terminated strings; our own window.
                if unsafe { MessageBoxW(hwnd, t.as_ptr(), c.as_ptr(), MB_YESNO | MB_ICONQUESTION) } != IDYES {
                    return 0;
                }
                cancel_build();
            }
            // SAFETY: destroying our own window.
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            // SAFETY: ends the message loop.
            unsafe { PostQuitMessage(0) };
            0
        }
        // SAFETY: default handling.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// Standard window set-up shared by the builder's windows: class, DPI scale, font, children.
struct Maker {
    hwnd: HWND,
    inst: isize,
    font: isize,
    dpi: i32,
}

impl Maker {
    fn new(class: &str, title: &str, proc_: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT, owner: HWND, w: i32, h: i32) -> Option<Maker> {
        use windows_sys::Win32::Graphics::Gdi::{COLOR_BTNFACE, CreateFontW};
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        let class = wide(class);
        // SAFETY: registering our class (a repeat just fails) and creating our window.
        unsafe {
            let inst = GetModuleHandleW(std::ptr::null());
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(proc_),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: inst,
                // The program's own icon (resource 1), or Windows' plain one without it.
                hIcon: match LoadIconW(inst, std::ptr::without_provenance::<u16>(1)) {
                    0 => LoadIconW(0, IDI_APPLICATION),
                    h => h,
                },
                hCursor: LoadCursorW(0, IDC_ARROW),
                hbrBackground: (COLOR_BTNFACE + 1) as isize,
                lpszMenuName: std::ptr::null(),
                lpszClassName: class.as_ptr(),
            };
            RegisterClassW(&wc);
            let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForSystem().max(96) as i32;
            let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
            let mut r = windows_sys::Win32::Foundation::RECT { left: 0, top: 0, right: w * dpi / 96, bottom: h * dpi / 96 };
            AdjustWindowRectEx(&mut r, style, 0, 0);
            let t = wide(title);
            let hwnd = CreateWindowExW(0, class.as_ptr(), t.as_ptr(), style, CW_USEDEFAULT, CW_USEDEFAULT, r.right - r.left, r.bottom - r.top, owner, 0, inst, std::ptr::null());
            if hwnd == 0 {
                return None;
            }
            let face = wide("Segoe UI");
            let font = CreateFontW(-15 * dpi / 96, 0, 0, 0, 400, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr());
            Some(Maker { hwnd, inst, font, dpi })
        }
    }

    fn px(&self, v: i32) -> i32 {
        v * self.dpi / 96
    }

    #[allow(clippy::too_many_arguments)]
    fn child(&self, class: &str, text: &str, style: u32, x: i32, y: i32, w: i32, h: i32, id: usize) -> HWND {
        let (c, t) = (wide(class), wide(text));
        // SAFETY: a child of our live window, with our font.
        unsafe {
            let h = CreateWindowExW(0, c.as_ptr(), t.as_ptr(), WS_CHILD | WS_VISIBLE | style, self.px(x), self.px(y), self.px(w), self.px(h), self.hwnd, id as isize, self.inst, std::ptr::null());
            SendMessageW(h, WM_SETFONT, self.font as usize, 1);
            h
        }
    }
}

const CHECKBOX: u32 = 0x3; // BS_AUTOCHECKBOX
const MULTILINE_RO: u32 = 0x4 | 0x800 | 0x40 | WS_VSCROLL | WS_BORDER; // ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL

/// Open the builder and run its message loop until it is closed.
pub fn run(default_rom: Option<PathBuf>) {
    // SAFETY: common controls (progress bars) for this process.
    unsafe {
        let icc = windows_sys::Win32::UI::Controls::INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<windows_sys::Win32::UI::Controls::INITCOMMONCONTROLSEX>() as u32,
            dwICC: 0x20 | 0x1, // ICC_PROGRESS_CLASS | ICC_LISTVIEW_CLASSES
        };
        windows_sys::Win32::UI::Controls::InitCommonControlsEx(&icc);
    }
    let (w, h) = (820, 812);
    let Some(m) = Maker::new("NdsRecompBuilder", "Project Scars of Time: build your game", proc_, 0, w, h) else { return };
    MAIN.store(m.hwnd, Ordering::Release);
    m.child("STATIC", "1. Your game: provide your own legally obtained ROM (.nds).", 0, 16, 12, w - 32, 22, 0);
    let rom = m.child("EDIT", &default_rom.map(|p| p.display().to_string()).unwrap_or_default(), WS_BORDER | WS_TABSTOP | 0x80 /* ES_AUTOHSCROLL */, 16, 38, w - 160, 26, ID_ROM);
    m.child("BUTTON", "&Browse...", WS_TABSTOP, w - 136, 36, 120, 30, ID_BROWSE);
    m.child("STATIC", "2. What's needed (✓ found, ✗ missing and needed, – not needed to build).", 0, 16, 78, w - 32, 22, 0);
    let checks = m.child("EDIT", "Checking ...", MULTILINE_RO, 16, 102, w - 32, 196, ID_CHECKS);
    m.child("BUTTON", "Open &download pages for what's missing", WS_TABSTOP, 16, 304, 300, 30, ID_GET);
    m.child("BUTTON", "Check &again", WS_TABSTOP, 324, 304, 130, 30, ID_RECHECK);
    m.child("STATIC", "3. Options", 0, 16, 346, 200, 22, 0);
    let o0 = m.child("BUTTON", "Include code recorded while the game was played (faster where it runs)", WS_TABSTOP | CHECKBOX, 16, 370, w - 32, 24, ID_HARVEST);
    let o1 = m.child("BUTTON", "Allow downloading crates missing from this PC (needs the internet; off: offline only)", WS_TABSTOP | CHECKBOX, 16, 396, w - 32, 24, ID_ONLINE);
    let o2 = m.child("BUTTON", "Check the result after building (recompiled = interpreted, a short test run)", WS_TABSTOP | CHECKBOX, 16, 422, w - 32, 24, ID_VERIFY);
    let o3 = m.child("BUTTON", "Write a chart of where the compile time went (for troubleshooting)", WS_TABSTOP | CHECKBOX, 16, 448, w - 32, 24, ID_TIMINGS);
    let o4 = m.child("BUTTON", "Leave half the CPU free while building (PC stays smoother; the build takes longer)", WS_TABSTOP | CHECKBOX, 16, 474, w - 32, 24, ID_SPARE);
    let o5 = m.child("BUTTON", "Build at normal priority (a little faster; other programs may feel slower meanwhile)", WS_TABSTOP | CHECKBOX, 16, 500, w - 32, 24, ID_PRIORITY);
    send(o0, BM_SETCHECK, 1, 0);
    send(o2, BM_SETCHECK, 1, 0);
    m.child("STATIC", "4. Build", 0, 16, 538, 200, 22, 0);
    let build = m.child("BUTTON", "&Build", WS_TABSTOP | 0x1, 16, 562, 130, 34, ID_BUILD);
    let cancel = m.child("BUTTON", "&Cancel", WS_TABSTOP, 154, 562, 110, 34, ID_CANCEL);
    m.child("BUTTON", "Show &details", WS_TABSTOP, w - 146, 562, 130, 34, ID_DETAILS);
    let step_label = m.child("STATIC", "", 0, 16, 606, w - 32, 22, 0);
    let step_bar = m.child("msctls_progress32", "", 0, 16, 630, w - 32, 20, 0);
    let overall_label = m.child("STATIC", "", 0, 16, 658, w - 32, 40, 0);
    let overall_bar = m.child("msctls_progress32", "", 0, 16, 700, w - 32, 20, 0);
    for b in [step_bar, overall_bar] {
        send(b, PBM_SETRANGE32, 0, 1000);
    }
    let finish = [
        m.child("BUTTON", "&Play", WS_TABSTOP, 16, 732, 120, 34, ID_PLAY),
        m.child("BUTTON", "Open &folder", WS_TABSTOP, 144, 732, 140, 34, ID_FOLDER),
        m.child("BUTTON", "&Saves...", WS_TABSTOP, 292, 732, 120, 34, ID_SAVES),
        m.child("BUTTON", "&Versions...", WS_TABSTOP, 420, 732, 130, 34, ID_VERSIONS),
    ];
    let log = m.child("EDIT", "", MULTILINE_RO, 16, 102, w - 32, 370, ID_LOG);
    show(log, false);
    enable(cancel, false);
    *lock(&UI) = Some(Ui {
        hwnd: m.hwnd,
        rom,
        checks,
        step_label,
        step_bar,
        overall_label,
        overall_bar,
        log,
        build,
        cancel,
        finish,
        opts: [o0, o1, o2, o3, o4, o5],
        details_shown: false,
        missing_links: Vec::new(),
        job: 0,
        cancelled: false,
        started: None,
        step: 0,
        step_started: std::time::Instant::now(),
        times: load_times(),
        measured: [0.0; 6],
        frac: 0.0,
        log_text: String::new(),
        out_dir: None,
    });
    // Saves and Versions work for an already-built game too.
    // SAFETY: our own window; then the standard message loop until it closes.
    unsafe {
        ShowWindow(m.hwnd, SW_SHOW);
        refresh_checks();
        // Test aid: NDS_RECOMP_UI_SHOT=<file.png> saves a picture of the builder and closes it.
        if let Ok(shot) = std::env::var("NDS_RECOMP_UI_SHOT") {
            windows_sys::Win32::Graphics::Gdi::UpdateWindow(m.hwnd);
            let _ = crate::window::save_window_png(m.hwnd, Path::new(&shot));
            DestroyWindow(m.hwnd);
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            if IsDialogMessageW(GetForegroundWindow(), &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    *lock(&UI) = None;
}

// ---- Saves ---------------------------------------------------------------------------------------

/// Is the built game running now? (Restoring a save while it runs would be written over.)
fn game_running(exe_name: &str) -> bool {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
    // SAFETY: a process snapshot read with a zeroed, sized entry; the handle is closed.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == -1 {
            return false;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = false;
        let mut ok = Process32FirstW(snap, &mut e) != 0;
        while ok {
            let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            if String::from_utf16_lossy(&e.szExeFile[..n]).eq_ignore_ascii_case(exe_name) {
                found = true;
                break;
            }
            ok = Process32NextW(snap, &mut e) != 0;
        }
        windows_sys::Win32::Foundation::CloseHandle(snap);
        found
    }
}

/// A save's bytes from a `.sav` (raw) or `.dsv` (DeSmuME: raw plus a footer) file.
pub fn read_save_file(path: &Path) -> Result<Vec<u8>, String> {
    let mut data = std::fs::read(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
    const DSV: &[u8] = b"|<--Snip above here to create a raw sav by excluding this DeSmuME savedata footer:";
    if let Some(at) = data.windows(DSV.len()).position(|w| w == DSV) {
        data.truncate(at);
    }
    if !(512..=8 << 20).contains(&data.len()) {
        return Err(format!("{} doesn't look like a DS save ({} bytes; a save chip holds 512 bytes to 8 MiB)", path.display(), data.len()));
    }
    Ok(data)
}

static SAVES: Mutex<Option<(HWND, HWND, PathBuf)>> = Mutex::new(None);
const SV_LIST: usize = 1;
const SV_RESTORE: usize = 2;
const SV_IMPORT: usize = 3;
const SV_EXPORT: usize = 4;
const SV_FOLDER: usize = 5;
const SV_CLOSE: usize = 6;
const LB_ADDSTRING: u32 = 0x0180;
const LB_RESETCONTENT: u32 = 0x0184;
const LB_GETCURSEL: u32 = 0x0188;

fn save_path(rom: &Path) -> PathBuf {
    rom.with_extension("sav")
}

fn backups(save: &Path) -> Vec<PathBuf> {
    let dir = crate::window::backup_dir(save);
    let mut v: Vec<PathBuf> = std::fs::read_dir(&dir).map(|r| r.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|x| x == "sav")).collect()).unwrap_or_default();
    v.sort();
    v.reverse(); // newest first
    v
}

fn fill_saves() {
    let Some((_, list, save)) = lock(&SAVES).clone() else { return };
    send(list, LB_RESETCONTENT, 0, 0);
    let cur = std::fs::metadata(&save).map(|m| format!("Current save: {} ({} bytes)", save.file_name().unwrap_or_default().to_string_lossy(), m.len())).unwrap_or_else(|_| "Current save: none yet".into());
    let t = wide(&cur);
    send(list, LB_ADDSTRING, 0, t.as_ptr() as isize);
    for b in backups(&save) {
        let t = wide(&format!("Backup: {}", b.file_name().unwrap_or_default().to_string_lossy()));
        send(list, LB_ADDSTRING, 0, t.as_ptr() as isize);
    }
}

/// Put `data` in place as the save, keeping the current one as a backup first.
fn replace_save(owner: HWND, save: &Path, data: &[u8], what: &str) {
    let exe = save.with_extension("exe");
    let name = exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if game_running(&name) {
        return message(owner, "Saves", "Close the game first: while it runs it would write its own save over this one.");
    }
    if let Ok(old) = std::fs::read(save)
        && old != data
        && let Err(e) = crate::window::backup(save, &old)
    {
        return message(owner, "Saves", &format!("Couldn't back up the current save, so nothing was changed: {e}"));
    }
    match crate::runtime::write_atomic(save, data) {
        Ok(()) => message(owner, "Saves", &format!("{what}. The game uses it the next time it starts. (The save it replaced is kept as a backup.)")),
        Err(e) => message(owner, "Saves", &format!("Couldn't write the save: {e}")),
    }
    fill_saves();
}

unsafe extern "system" fn saves_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let Some((_, list, save)) = lock(&SAVES).clone() else { return 0 };
            match wp & 0xFFFF {
                SV_RESTORE => {
                    let i = send(list, LB_GETCURSEL, 0, 0);
                    let all = backups(&save);
                    match usize::try_from(i - 1).ok().and_then(|i| all.get(i)) {
                        Some(b) => match read_save_file(b) {
                            Ok(data) => replace_save(hwnd, &save, &data, &format!("Restored {}", b.file_name().unwrap_or_default().to_string_lossy())),
                            Err(e) => message(hwnd, "Saves", &e),
                        },
                        None => message(hwnd, "Saves", "Choose a backup in the list first."),
                    }
                }
                SV_IMPORT => {
                    if let Some(p) = open_file(hwnd, "Import a save", &[("DS saves (*.sav, *.dsv)", "*.sav;*.dsv"), ("All files", "*.*")]) {
                        match read_save_file(&p) {
                            Ok(data) => replace_save(hwnd, &save, &data, &format!("Imported {}", p.display())),
                            Err(e) => message(hwnd, "Saves", &e),
                        }
                    }
                }
                SV_EXPORT => match std::fs::read(&save) {
                    Ok(data) => {
                        let name = save.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        if let Some(p) = file_dialog(hwnd, "Export the save", &[("Raw DS save (*.sav)", "*.sav")], Some(&name)) {
                            match std::fs::write(&p, data) {
                                Ok(()) => message(hwnd, "Saves", &format!("Exported to {}", p.display())),
                                Err(e) => message(hwnd, "Saves", &format!("Couldn't write {}: {e}", p.display())),
                            }
                        }
                    }
                    Err(_) => message(hwnd, "Saves", "There's no save yet."),
                },
                SV_FOLDER => crate::menubar::open_folder(&crate::window::backup_dir(&save)),
                SV_CLOSE => {
                    // SAFETY: our own window.
                    unsafe { DestroyWindow(hwnd) };
                }
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            // SAFETY: our own window.
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            *lock(&SAVES) = None;
            0
        }
        // SAFETY: default handling.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn saves_window(owner: HWND, rom: &Path) {
    if let Some((h, _, _)) = lock(&SAVES).clone() {
        // SAFETY: our live window.
        unsafe { SetForegroundWindow(h) };
        return;
    }
    let (w, h) = (640, 420);
    let Some(m) = Maker::new("NdsRecompSaves", "Saves", saves_proc, owner, w, h) else { return };
    m.child("STATIC", "The game's save and its automatic backups (newest first). Close the game before changing its save.", 0, 16, 12, w - 32, 40, 0);
    let list = m.child("LISTBOX", "", WS_BORDER | WS_VSCROLL | WS_TABSTOP | 0x1 /* LBS_NOTIFY */, 16, 56, w - 32, 260, SV_LIST);
    m.child("BUTTON", "&Restore selected", WS_TABSTOP, 16, 326, 150, 32, SV_RESTORE);
    m.child("BUTTON", "&Import .sav/.dsv...", WS_TABSTOP, 174, 326, 160, 32, SV_IMPORT);
    m.child("BUTTON", "&Export as .sav...", WS_TABSTOP, 342, 326, 150, 32, SV_EXPORT);
    m.child("BUTTON", "Open backups &folder", WS_TABSTOP, 16, 368, 180, 32, SV_FOLDER);
    m.child("BUTTON", "Close", WS_TABSTOP, w - 116, 368, 100, 32, SV_CLOSE);
    *lock(&SAVES) = Some((m.hwnd, list, save_path(rom)));
    fill_saves();
    // SAFETY: our own window.
    unsafe { ShowWindow(m.hwnd, SW_SHOW) };
}

// ---- Versions ------------------------------------------------------------------------------------

static VERSIONS: Mutex<Option<(HWND, HWND, PathBuf)>> = Mutex::new(None);
const VS_LIST: usize = 1;
const VS_PLAY: usize = 2;
const VS_MAKE_MAIN: usize = 3;
const VS_FOLDER: usize = 4;
const VS_CLOSE: usize = 5;

fn versions(out: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(out.join("versions")).map(|r| r.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.is_dir()).collect()).unwrap_or_default();
    v.sort();
    v.reverse();
    v
}

fn version_exe(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir).ok()?.filter_map(Result::ok).map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe")))
}

unsafe extern "system" fn versions_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let Some((_, list, out)) = lock(&VERSIONS).clone() else { return 0 };
            let pick = || usize::try_from(send(list, LB_GETCURSEL, 0, 0)).ok().and_then(|i| versions(&out).get(i).cloned());
            match wp & 0xFFFF {
                VS_PLAY => match pick().and_then(|d| version_exe(&d)) {
                    // A copy beside the main exe, so it finds the ROM, settings and save there.
                    Some(exe) => {
                        let name = exe.file_name().unwrap_or_default().to_string_lossy().into_owned();
                        let temp = out.join(format!("{} (older version).exe", name.trim_end_matches(".exe")));
                        match std::fs::copy(&exe, &temp) {
                            Ok(_) => launch(&temp),
                            Err(e) => message(hwnd, "Versions", &format!("Couldn't start it: {e}")),
                        }
                    }
                    None => message(hwnd, "Versions", "Choose a version first."),
                },
                VS_MAKE_MAIN => match pick().and_then(|d| version_exe(&d)) {
                    Some(exe) => {
                        let main = out.join(exe.file_name().unwrap_or_default());
                        let name = main.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        if game_running(&name) {
                            message(hwnd, "Versions", "Close the game first.");
                        } else {
                            // The current main exe is already kept in versions\ (every build is).
                            match std::fs::copy(&exe, &main) {
                                Ok(_) => message(hwnd, "Versions", &format!("{} is now the main game (all versions stay in the versions folder).", exe.parent().and_then(|d| d.file_name()).unwrap_or_default().to_string_lossy())),
                                Err(e) => message(hwnd, "Versions", &format!("Couldn't replace the main exe: {e}")),
                            }
                        }
                    }
                    None => message(hwnd, "Versions", "Choose a version first."),
                },
                VS_FOLDER => crate::menubar::open_folder(&out.join("versions")),
                VS_CLOSE => {
                    // SAFETY: our own window.
                    unsafe { DestroyWindow(hwnd) };
                }
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            // SAFETY: our own window.
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            *lock(&VERSIONS) = None;
            0
        }
        // SAFETY: default handling.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn versions_window(owner: HWND, out: &Path) {
    if let Some((h, _, _)) = lock(&VERSIONS).clone() {
        // SAFETY: our live window.
        unsafe { SetForegroundWindow(h) };
        return;
    }
    let (w, h) = (640, 420);
    let Some(m) = Maker::new("NdsRecompVersions", "Versions", versions_proc, owner, w, h) else { return };
    m.child("STATIC", "Every build is kept (newest first: when it was built, and which recompiler made it).", 0, 16, 12, w - 32, 40, 0);
    let list = m.child("LISTBOX", "", WS_BORDER | WS_VSCROLL | WS_TABSTOP | 0x1, 16, 56, w - 32, 260, VS_LIST);
    m.child("BUTTON", "&Play this version", WS_TABSTOP, 16, 326, 160, 32, VS_PLAY);
    m.child("BUTTON", "&Make it the main game", WS_TABSTOP, 184, 326, 190, 32, VS_MAKE_MAIN);
    m.child("BUTTON", "Open &folder", WS_TABSTOP, 16, 368, 140, 32, VS_FOLDER);
    m.child("BUTTON", "Close", WS_TABSTOP, w - 116, 368, 100, 32, VS_CLOSE);
    for v in versions(out) {
        let t = wide(&v.file_name().unwrap_or_default().to_string_lossy());
        send(list, LB_ADDSTRING, 0, t.as_ptr() as isize);
    }
    *lock(&VERSIONS) = Some((m.hwnd, list, out.to_path_buf()));
    // SAFETY: our own window.
    unsafe { ShowWindow(m.hwnd, SW_SHOW) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dsv_footer_is_removed() {
        let dir = std::env::temp_dir().join(format!("nds-recomp-dsv-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("x.dsv");
        let mut data = vec![7u8; 8192];
        data.extend_from_slice(b"|<--Snip above here to create a raw sav by excluding this DeSmuME savedata footer:");
        data.extend_from_slice(&[0u8; 40]);
        std::fs::write(&p, &data).unwrap();
        assert_eq!(read_save_file(&p).unwrap(), vec![7u8; 8192]);
        std::fs::write(&p, [1u8; 10]).unwrap();
        assert!(read_save_file(&p).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
