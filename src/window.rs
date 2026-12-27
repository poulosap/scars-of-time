//! Playing in a window: the emulation runs on its own thread at the DS's frame rate and draws
//! each frame itself; the window shows both screens, takes keyboard, controller and mouse input
//! (mouse clicks on the touch screen become stylus touches), and has a Windows menu bar
//! (`menubar`) with the player's settings (`settings`) and the Controls window.
//!
//! Default keys: arrows = D-pad, X = A, Z = B, S = X, A = Y, Q = L, W = R, Enter = Start,
//! Backspace = Select; controllers (XInput) work too. Shortcuts: F1 Controls, Ctrl+P pause,
//! Ctrl+M mute, Alt+Enter fullscreen (Esc leaves it), F11 bookmark this moment in the session
//! report. Close the window to quit (Escape never quits, so it can't happen by accident).
//!
//! Pacing: frames run on a steady 59.83 Hz clock; the sound queue only nudges that clock by up
//! to ±0.5% to stay level, and if it nearly runs dry frames run back to back to refill it.
//! On exit a session report (smoothness, sound gaps, F11 bookmarks) is written next to the exe.

#![allow(unsafe_code)]

use crate::controls::{Bindings, Pad};
use crate::gpu::{H, W, stacked};
use crate::menubar::{self, ControlsLink, id};
use crate::cpu::Cpu;
use crate::runtime::{Extras, Tables, boot_with};
use crate::settings::{Layout, Settings};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Fullscreen, Window, WindowId};

/// The DS refreshes at 59.8261 Hz.
const FRAME: Duration = Duration::from_nanos(16_715_190);
const NO_TOUCH: u32 = u32::MAX;
/// Save backups kept per save file.
const SAVE_BACKUPS: usize = 50;

struct Shared {
    /// The latest frame: the physical top screen, then the touch screen.
    frame: Arc<Mutex<Vec<u32>>>,
    frame_no: AtomicU64,
    keys: AtomicU32,
    /// `x << 8 | y` while touching, else `NO_TOUCH`.
    touch: AtomicU32,
    quit: AtomicBool,
    error: Mutex<Option<String>>,
    /// The window, once it exists (Win32 handle), so the emulation thread can draw into it.
    hwnd: AtomicIsize,
    /// The detached touch-screen window, while there is one.
    hwnd2: AtomicIsize,
    /// F11 presses so far.
    bookmarks: AtomicU64,
    /// The touch point pressed by held keys (`x << 8 | y`), else `NO_TOUCH`.
    key_touch: AtomicU32,
    binds: Arc<Mutex<Bindings>>,
    settings: Mutex<Settings>,
    /// Paused from the menu (Ctrl+P), because the window is inactive, or while the Controls
    /// window is open.
    user_pause: AtomicBool,
    focus_pause: AtomicBool,
    controls_open: Arc<AtomicBool>,
    /// Requests for the emulation thread.
    backup_now: AtomicBool,
    /// Save a diagnostic report now (Ctrl+F11).
    dump_now: AtomicBool,
    redraw: AtomicBool,
    /// A message for the player from the emulation thread (shown by the window thread).
    note: Mutex<Option<String>>,
    /// For About: recompiled functions (ARM9, ARM7), whether recompiled code runs at all, and
    /// the ROM's game code and fingerprint.
    code: (usize, usize, bool),
    rom_id: String,
    rom_hash: u64,
    /// The game's name and publisher, from the ROM's own banner (nothing about any particular
    /// game is written into this program).
    banner: (String, String),
    /// The emulation thread changed a setting: the window thread writes settings.ini.
    save_settings_now: AtomicBool,
}

impl Shared {
    fn paused(&self) -> bool {
        self.user_pause.load(Ordering::Acquire) || self.focus_pause.load(Ordering::Acquire) || self.controls_open.load(Ordering::Acquire)
    }
}

pub struct PlayOptions {
    pub native: bool,
    /// Start with the sound processor's recompiled code on, whatever the setting says (tests).
    pub native7: bool,
    pub save: Option<PathBuf>,
    /// Run the ARM7's real code (with sound) instead of the stand-in.
    pub real7: bool,
    /// Record run-time code into this folder (see `harvest`).
    pub harvest: Option<PathBuf>,
    /// Write a session report into this folder on exit.
    pub reports: Option<PathBuf>,
    /// The game's name, for the report.
    pub title: String,
    /// Close by itself after this many seconds (for automated tests).
    pub quit_after: Option<f64>,
}

/// Who made the recompilation, as About shows it. One place on purpose: a released build can
/// sign differently (a username, say) without touching anything else.
pub const CREDIT: &str = "ANP (A. Poulos), with Claude (Anthropic)";

/// A file next to the exe.
fn beside_exe(name: &str) -> Option<PathBuf> {
    std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join(name)))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Open a window and play the game until it is closed.
pub fn play(rom: Vec<u8>, tables: Tables, extras: Extras, title: String, opts: PlayOptions) -> Result<(), String> {
    let settings = beside_exe("settings.ini").map(|p| Settings::load(&p)).unwrap_or_default();
    let is7 = |f: &&crate::runtime::FnDef| f.seg.starts_with(crate::arm7code::PREFIX);
    let code = (
        tables.iter().flat_map(|t| t.iter()).filter(|f| !is7(f)).count(),
        tables.iter().flat_map(|t| t.iter()).filter(is7).count(),
        opts.native,
    );
    let game_code: String = rom.get(0x0C..0x10).map(|b| b.iter().map(|&c| char::from(c)).collect()).unwrap_or_default();
    let rom_hash = crate::runtime::fnv(&rom, crate::runtime::FNV_START);
    let rom_id = format!("{game_code}, fingerprint {rom_hash:016x}");
    let banner = banner_title(&rom).unwrap_or_else(|| (rom.get(..12).map(|b| String::from_utf8_lossy(b).trim_end_matches('\0').to_string()).unwrap_or_default(), String::new()));
    let shared = Arc::new(Shared {
        frame: Arc::new(Mutex::new(vec![0; W * H * 2])),
        frame_no: AtomicU64::new(0),
        keys: AtomicU32::new(0x0FFF),
        touch: AtomicU32::new(NO_TOUCH),
        quit: AtomicBool::new(false),
        error: Mutex::new(None),
        hwnd: AtomicIsize::new(0),
        hwnd2: AtomicIsize::new(0),
        bookmarks: AtomicU64::new(0),
        key_touch: AtomicU32::new(NO_TOUCH),
        binds: Arc::new(Mutex::new(beside_exe("controls.ini").map(|p| Bindings::load(&p)).unwrap_or_default())),
        settings: Mutex::new(settings),
        user_pause: AtomicBool::new(false),
        focus_pause: AtomicBool::new(false),
        controls_open: Arc::new(AtomicBool::new(false)),
        backup_now: AtomicBool::new(false),
        dump_now: AtomicBool::new(false),
        redraw: AtomicBool::new(false),
        note: Mutex::new(None),
        code,
        rom_id,
        rom_hash,
        banner,
        save_settings_now: AtomicBool::new(false),
    });
    // Diagnostics: panics are remembered for the report; a Windows crash writes a minidump.
    crate::diag::install_panic_hook();
    crate::diag::install_crash_handler();
    let event_loop = EventLoop::<()>::with_user_event().build().map_err(|e| format!("can't open a window: {e}"))?;
    // Hang watchdog: no new frame for 5 s while playing (not paused) writes a report with a
    // minidump of every thread, once per hang. It only watches.
    {
        let dog = Arc::clone(&shared);
        let title = title.clone();
        let poke = event_loop.create_proxy();
        let _ = std::thread::Builder::new().name("watchdog".into()).spawn(move || {
            let mut last = (u64::MAX, Instant::now());
            let mut reported = u64::MAX;
            while !dog.quit.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(500));
                let f = dog.frame_no.load(Ordering::Acquire);
                let s = lock(&dog.settings).clone();
                if f != last.0 || dog.paused() || !s.watchdog || f == 0 {
                    last = (f, Instant::now());
                    continue;
                }
                if last.1.elapsed() >= Duration::from_secs(5) && reported != f {
                    reported = f;
                    let Some(dir) = crate::diag::crashes_dir() else { continue };
                    let cx = crate::diag::Context {
                        kind: "hang",
                        reason: &format!("no new frame for 5 seconds, after frame {f} (the emulation thread is stuck; see minidump.dmp for every thread's stack)"),
                        title: &title,
                        rom_id: &dog.rom_id,
                        rom_hash: dog.rom_hash,
                        frame: f,
                        session: String::new(),
                        inputs: None,
                        start_save: None,
                        minidump: true,
                        events: false,
                    };
                    if let Ok(folder) = crate::diag::write(&dir, &cx, None) {
                        crate::diag::prune(&dir, s.keep as usize);
                        *lock(&dog.note) = Some(format!("The game has stopped responding (no new picture for 5 seconds). A diagnostic report was saved in:\n{}", folder.display()));
                        let _ = poke.send_event(());
                    }
                }
            }
        });
    }
    // The emulation thread wakes the window when it stops or has a message; menu commands
    // wake it through the same channel.
    let wake = event_loop.create_proxy();
    let menu_wake = event_loop.create_proxy();
    let emu_shared = Arc::clone(&shared);
    let save = opts.save.clone();
    let caption = if opts.native { APP_NAME.to_string() } else { format!("{APP_NAME} (interpreter)") };
    let emu = std::thread::Builder::new()
        .name("emulation".into())
        .stack_size(512 * 1024 * 1024)
        .spawn(move || {
            // The whole thread is guarded: a panic outside the per-frame guard (controller
            // polling, drawing, backups) must still close the window with a message instead
            // of leaving a frozen picture with no explanation.
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| emulate(rom, tables, extras, &opts, &emu_shared, &wake)));
            let failed = match ran {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(e),
                Err(_) => Some(format!("the program hit an internal error: {}", crate::diag::take_panic().unwrap_or_default())),
            };
            if let Some(e) = failed {
                *lock(&emu_shared.error) = Some(e);
            }
            emu_shared.quit.store(true, Ordering::SeqCst);
            let _ = wake.send_event(());
        })
        .map_err(|e| format!("can't start the emulation thread: {e}"))?;

    let mut app = App {
        window: None,
        shared: Arc::clone(&shared),
        title,
        caption,
        window2: None,
        pointer: [((0.0, 0.0), false); 2],
        painters: [Paint::Gdi(gdi::Painter::default()), Paint::Gdi(gdi::Painter::default())],
        held: HashSet::new(),
        mods: ModifiersState::empty(),
        menu: 0,
        menu_wake: Some(menu_wake),
        save,
    };
    event_loop.run_app(&mut app).map_err(|e| format!("window error: {e}"))?;
    shared.quit.store(true, Ordering::SeqCst);
    let _ = emu.join();
    let err = lock(&shared.error).take();
    err.map_or(Ok(()), Err)
}

/// Sleep until `due` precisely: the OS sleep for all but the last 2 ms (it is only accurate to
/// about a millisecond, even with the finer timer asked for in `play`), then wait out the rest.
fn wait_until(due: Instant) {
    let now = Instant::now();
    if due > now + Duration::from_millis(2) {
        std::thread::sleep(due - now - Duration::from_millis(2));
    }
    while Instant::now() < due {
        std::thread::yield_now();
    }
}

/// Which window: the main one, or the detached touch-screen window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Win {
    Main,
    Second,
}

/// A rectangle in a window: x, y, width, height.
type Rect = (i32, i32, i32, i32);

/// One screen drawn into a window: which (0 = top, 1 = touch), where (x, y, w, h), and how
/// opaque (255 = solid).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct View {
    screen: usize,
    rect: Rect,
    alpha: u8,
}

/// The screens in display order: the first is the upper/left/main one.
fn order(s: &Settings) -> [usize; 2] {
    if s.swap_screens { [1, 0] } else { [0, 1] }
}

/// Each screen's relative size (the larger is 1).
fn weights(s: &Settings) -> [f64; 2] {
    let (t, b) = (s.sizes.0.max(1), s.sizes.1.max(1));
    let m = f64::from(t.max(b));
    [f64::from(t) / m, f64::from(b) / m]
}

/// The picture's size at 1x (DS pixels) in this window.
fn base_size(s: &Settings, win: Win) -> (f64, f64) {
    let [a, b] = order(s);
    let wt = weights(s);
    let (w, h) = (W as f64, H as f64);
    match (win, s.layout) {
        (Win::Main, Layout::Stacked) => (w * wt[a].max(wt[b]), h * (wt[a] + wt[b])),
        (Win::Main, Layout::SideBySide) => (w * (wt[a] + wt[b]), h * wt[a].max(wt[b])),
        _ => (w, h),
    }
}

/// Where each screen goes in a `w`×`h` window, in drawing order (the picture-in-picture last).
fn views(s: &Settings, win: Win, w: u32, h: u32) -> Vec<View> {
    let (bw, bh) = base_size(s, win);
    let mut k = (f64::from(w) / bw).min(f64::from(h) / bh);
    if s.integer_scaling && k >= 1.0 {
        k = k.floor();
    }
    let (pw, ph) = (bw * k, bh * k);
    let (ox, oy) = ((f64::from(w) - pw) / 2.0, (f64::from(h) - ph) / 2.0);
    let rect = |x: f64, y: f64, rw: f64, rh: f64| (x.round() as i32, y.round() as i32, rw.round() as i32, rh.round() as i32);
    let solid = |screen, r| View { screen, rect: r, alpha: 255 };
    let [a, b] = order(s);
    let wt = weights(s);
    let (wa, ha) = (W as f64 * wt[a] * k, H as f64 * wt[a] * k);
    let (wb, hb) = (W as f64 * wt[b] * k, H as f64 * wt[b] * k);
    match (win, s.layout) {
        (Win::Second, _) => vec![solid(b, rect(ox, oy, pw, ph))],
        (Win::Main, Layout::Stacked) => vec![
            solid(a, rect(ox + (pw - wa) / 2.0, oy, wa, ha)),
            solid(b, rect(ox + (pw - wb) / 2.0, oy + ha, wb, hb)),
        ],
        (Win::Main, Layout::SideBySide) => vec![
            solid(a, rect(ox, oy + (ph - ha) / 2.0, wa, ha)),
            solid(b, rect(ox + wa, oy + (ph - hb) / 2.0, wb, hb)),
        ],
        (Win::Main, Layout::Detached) => vec![solid(a, rect(ox, oy, pw, ph))],
        (Win::Main, Layout::Single) => {
            let pip_w = pw * f64::from(s.pip_size) / 100.0;
            let pip_h = pip_w * H as f64 / W as f64;
            let m = (pw * 0.02).max(4.0);
            let x = match s.pip_corner {
                crate::settings::Corner::TopLeft | crate::settings::Corner::BottomLeft => ox + m,
                _ => ox + pw - pip_w - m,
            };
            let y = match s.pip_corner {
                crate::settings::Corner::TopLeft | crate::settings::Corner::TopRight => oy + m,
                _ => oy + ph - pip_h - m,
            };
            let alpha = (s.pip_opacity.min(100) * 255 / 100) as u8;
            vec![solid(a, rect(ox, oy, pw, ph)), View { screen: b, rect: rect(x, y, pip_w, pip_h), alpha }]
        }
    }
}

/// The touch-screen point under the mouse at `cursor` in a window of `size`, if any. The
/// topmost screen under the mouse decides (a picture-in-picture covers what is beneath it).
fn touch_at(cursor: (f64, f64), size: (u32, u32), s: &Settings, win: Win) -> Option<(u8, u8)> {
    let v = views(s, win, size.0, size.1)
        .into_iter()
        .rev()
        .find(|v| {
            let (x, y, w, h) = v.rect;
            cursor.0 >= f64::from(x) && cursor.1 >= f64::from(y) && cursor.0 < f64::from(x + w) && cursor.1 < f64::from(y + h)
        })?;
    if v.screen != 1 || v.rect.2 <= 0 || v.rect.3 <= 0 {
        return None;
    }
    let (x, y, w, h) = v.rect;
    let px = ((cursor.0 - f64::from(x)) * W as f64 / f64::from(w)).floor().clamp(0.0, W as f64 - 1.0);
    let py = ((cursor.1 - f64::from(y)) * H as f64 / f64::from(h)).floor().clamp(0.0, H as f64 - 1.0);
    Some((px as u8, py as u8))
}

/// Draw a frame into a window (from any thread), arranged per the settings, with an optional
/// line of text in the corner (performance overlay).
/// How a window is drawn: the standard GDI painter, or Direct3D 11 (opt-in, `d3d`), made on
/// first use for the window it draws into. If Direct3D can't start, the GDI painter takes over.
pub enum Paint {
    Gdi(gdi::Painter),
    /// Direct3D chosen; `None` until the first frame creates it for its window.
    D3d(Option<(isize, crate::d3d::Renderer)>),
}

impl Paint {
    fn new(d3d: bool) -> Paint {
        if d3d { Paint::D3d(None) } else { Paint::Gdi(gdi::Painter::default()) }
    }
}

/// Set when Direct3D failed and the standard renderer took over (told to the player once).
static D3D_FAILED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn present(paint: &mut Paint, hwnd: isize, win: Win, frame: &[u32], s: &Settings, text: Option<&str>, pointer: Option<(u8, u8)>) {
    if hwnd == 0 {
        return;
    }
    let (w, h) = gdi::client_size(hwnd);
    if w <= 0 || h <= 0 {
        return;
    }
    let half = W * H;
    let shown;
    let frame = if s.colors == crate::colors::ColorMode::Stored {
        frame
    } else {
        shown = crate::colors::apply(s.colors, frame);
        &shown[..]
    };
    let screens = [&frame[..half], &frame[half..]];
    let vs = views(s, win, w as u32, h as u32);
    let list: Vec<gdi::ScreenView> = vs.iter().map(|v| (screens[v.screen], v.rect, v.alpha)).collect();
    // The stylus pointer, in window coordinates, over every view of the touch screen.
    let marks: Vec<(i32, i32)> = pointer
        .map(|(px, py)| {
            vs.iter()
                .filter(|v| v.screen == 1)
                .map(|v| {
                    let (x, y, rw, rh) = v.rect;
                    (x + (i32::from(px) * rw + rw / 2) / W as i32, y + (i32::from(py) * rh + rh / 2) / H as i32)
                })
                .collect()
        })
        .unwrap_or_default();
    let text = text.map(|t| (t, (h / 40).max(12)));
    if let Paint::D3d(slot) = paint {
        if slot.as_ref().is_some_and(|(h, _)| *h != hwnd) {
            *slot = None;
        }
        if slot.is_none() {
            match crate::d3d::Renderer::new(hwnd) {
                Ok(r) => *slot = Some((hwnd, r)),
                Err(e) => {
                    *lock(&D3D_FAILED) = Some(e);
                    *paint = Paint::Gdi(gdi::Painter::default());
                }
            }
        }
    }
    match paint {
        Paint::Gdi(painter) => painter.paint(hwnd, (w, h), &list, s.smooth, text, &marks),
        Paint::D3d(Some((_, r))) => {
            let views: Vec<crate::d3d::View> = vs.iter().map(|v| (v.screen, v.rect, v.alpha)).collect();
            if let Err(e) = r.paint((w, h), screens, &views, s.smooth, text, &marks) {
                *lock(&D3D_FAILED) = Some(format!("Direct3D 11 stopped working: {e}"));
                *paint = Paint::Gdi(gdi::Painter::default());
            }
        }
        Paint::D3d(None) => {}
    }
}

/// Text drawn with GDI into a bitmap, white on black (for the Direct3D overlay): width,
/// height and pixels.
pub fn text_bitmap(t: &str, size: i32) -> (u32, u32, Vec<u32>) {
    use windows_sys::Win32::Graphics::Gdi::*;
    let wtext: Vec<u16> = t.encode_utf16().collect();
    // SAFETY: a memory DC and DIB section of our own, released before returning; the pixel
    // pointer is valid for w*h pixels while the DIB exists.
    unsafe {
        let dc = CreateCompatibleDC(0);
        let face: Vec<u16> = "Consolas\0".encode_utf16().collect();
        let font = CreateFontW(size, 0, 0, 0, 600, 0, 0, 0, 0, 0, 0, 0, 0, face.as_ptr());
        let old_font = SelectObject(dc, font);
        let mut sz = windows_sys::Win32::Foundation::SIZE { cx: 0, cy: 0 };
        GetTextExtentPoint32W(dc, wtext.as_ptr(), wtext.len() as i32, &mut sz);
        let (w, h) = (sz.cx.max(1), sz.cy.max(1));
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = w;
        info.bmiHeader.biHeight = -h;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, 0, 0);
        let mut out = Vec::new();
        if bmp != 0 && !bits.is_null() {
            let old_bmp = SelectObject(dc, bmp);
            SetBkMode(dc, OPAQUE as _);
            SetBkColor(dc, 0);
            SetTextColor(dc, 0x00FF_FFFF);
            TextOutW(dc, 0, 0, wtext.as_ptr(), wtext.len() as i32);
            GdiFlush();
            out = std::slice::from_raw_parts(bits as *const u32, (w * h) as usize).to_vec();
            SelectObject(dc, old_bmp);
            DeleteObject(bmp);
        }
        SelectObject(dc, old_font);
        DeleteObject(font);
        DeleteDC(dc);
        if out.is_empty() { (0, 0, out) } else { (w as u32, h as u32, out) }
    }
}

/// Draw into both windows (the second only when the screens are detached).
fn present_all(painters: &mut [Paint; 2], shared: &Shared, frame: &[u32], s: &Settings, text: Option<&str>, pointer: Option<(u8, u8)>) {
    present(&mut painters[0], shared.hwnd.load(Ordering::Acquire), Win::Main, frame, s, text, pointer);
    if s.layout == Layout::Detached {
        present(&mut painters[1], shared.hwnd2.load(Ordering::Acquire), Win::Second, frame, s, None, pointer);
    }
}

/// Where save backups go: a "save backups" folder beside the save.
/// Where a save's automatic backups go (also used by the builder's Saves window).
pub fn backup_dir(save: &Path) -> PathBuf {
    save.parent().unwrap_or(Path::new(".")).join("save backups")
}

/// True when `name` is one of this save's own backups: `<stem> YYYY-MM-DD_HHMMSS.sav`.
fn is_backup_of(stem: &str, name: &str) -> bool {
    let Some(ts) = name.strip_prefix(stem).and_then(|r| r.strip_prefix(' ')).and_then(|r| r.strip_suffix(".sav")) else {
        return false;
    };
    // Exactly the shape utc_stamp writes, so another game's backups and hand-placed
    // files in the shared folder are never rotated out.
    ts.len() == 17
        && ts.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            10 => b == b'_',
            _ => b.is_ascii_digit(),
        })
}

/// Copy `data` into the backups folder as `<name> <UTC>.sav`, keeping the newest few.
pub fn backup(save: &Path, data: &[u8]) -> Result<PathBuf, String> {
    let dir = backup_dir(save);
    std::fs::create_dir_all(&dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
    let stem = save.file_stem().map_or("save".into(), |s| s.to_string_lossy().into_owned());
    let path = dir.join(format!("{stem} {}.sav", crate::runtime::utc_stamp()));
    crate::runtime::write_atomic(&path, data)?;
    let mut old: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|r| {
            r.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.file_name().is_some_and(|n| is_backup_of(&stem, &n.to_string_lossy())))
                .collect()
        })
        .unwrap_or_default();
    old.sort();
    while old.len() > SAVE_BACKUPS {
        let _ = std::fs::remove_file(old.remove(0));
    }
    Ok(path)
}

/// Write the save file; with backups on, the copy it replaces is kept first.
/// A failed backup never blocks the save itself: the save is the player's progress.
fn write_save(path: &Path, data: &[u8], backups: bool) -> Result<(), String> {
    if backups
        && let Ok(old) = std::fs::read(path)
        && old != data
        && let Err(e) = backup(path, &old)
    {
        eprintln!("couldn't back up the save first: {e}");
    }
    crate::runtime::write_atomic(path, data)
}

fn emulate(rom: Vec<u8>, tables: Tables, extras: Extras, opts: &PlayOptions, shared: &Shared, wake: &EventLoopProxy<()>) -> Result<(), String> {
    let _timer = timer::Fine::new();
    let mut cpu = boot_with(rom, tables, extras, opts.real7)?;
    if opts.harvest.is_some() {
        cpu.harvest = Some(Box::default());
    }
    cpu.rt.enabled = opts.native && cpu.rt.function_count() > 0;
    cpu.bus.gpu.enabled = true;
    if let Some(bytes) = opts.save.as_ref().and_then(|p| crate::runtime::read_save(p)) {
        cpu.bus.arm7.save = bytes;
    }
    // Diagnostics (see `diag`), as set at the start: recent code per CPU, and every input with
    // the save as it is now, so a report can replay the session exactly.
    let s0 = lock(&shared.settings).clone();
    if s0.crash_reports {
        cpu.history = Some(crate::diag::History::new(s0.history as usize));
        if let Some(a7) = cpu.arm7.as_mut() {
            a7.history = Some(crate::diag::History::new(s0.history as usize));
        }
    }
    let mut inputs = s0.replay_log.then(crate::diag::InputLog::default);
    let start_save = cpu.bus.arm7.save.clone();
    let mut min_spec_told = false;
    // Sound comes from the real ARM7's sound hardware.
    let mut audio = if cpu.bus.real7 { crate::audio::Output::open() } else { None };
    let mut priority = timer::Priority::default();
    let mut session = Session::default();
    let mut seen_bookmarks = 0;
    let mut next = Instant::now();
    let mut frames: u64 = 0;
    let mut saved_at = 0u64;
    let mut save_warned = false;
    let started = Instant::now();
    let mut pad = Pad::default();
    let mut last_frame = vec![0u32; W * H * 2];
    // Frames run since the last pause ended: no "sound gap" is counted while the queue refills.
    let mut resumed_at = 0u64;
    // For the performance overlay: recent work times and frame start times.
    let mut recent_work = std::collections::VecDeque::with_capacity(30);
    let mut recent_starts = std::collections::VecDeque::with_capacity(61);
    let ui_shot = std::env::var("NDS_RECOMP_UI_SHOT").ok();
    // The renderer chosen at start (Tweaks > Renderer applies from the next start).
    let mut painters = [Paint::new(s0.renderer_d3d), Paint::new(s0.renderer_d3d)];
    // The controller stylus pointer (touch-screen pixels) and when it last moved.
    let mut stylus = (128.0f32, 96.0f32);
    let mut stylus_seen = Instant::now() - Duration::from_secs(10);
    // Test aid: NDS_RECOMP_DUMP_AT_EXIT=1 saves a diagnostic report when --quit-after ends the
    // run (to check that a replay reaches the same state).
    let mut exit_dump = std::env::var_os("NDS_RECOMP_DUMP_AT_EXIT").is_some();
    let result = loop {
        if shared.quit.load(Ordering::SeqCst) || opts.quit_after.is_some_and(|s| started.elapsed().as_secs_f64() > s) {
            if exit_dump && !shared.quit.load(Ordering::SeqCst) {
                // One more frame, which saves the report, then stop.
                exit_dump = false;
                shared.dump_now.store(true, Ordering::Release);
            } else {
                break Ok(());
            }
        }
        let s = lock(&shared.settings).clone();
        priority.set(s.game_priority);
        // The sound processor's code: recompiled or interpreted, as chosen (between frames,
        // where none of its recompiled code is running, so switching is always safe).
        if let Some(a7) = cpu.arm7.as_mut() {
            a7.rt.enabled = opts.native && (s.sound_recompiled || opts.native7) && a7.rt.function_count() > 0;
            session.sound_native += u64::from(a7.rt.enabled);
        }
        // Requests from the menu.
        if shared.backup_now.swap(false, Ordering::AcqRel)
            && let Some(path) = &opts.save
        {
            let note = match backup(path, &cpu.bus.arm7.save) {
                Ok(p) => format!("Save backed up to\n{}", p.display()),
                Err(e) => format!("Couldn't back up the save: {e}"),
            };
            *lock(&shared.note) = Some(note);
            let _ = wake.send_event(());
        }
        // Paused: wait, keeping the picture up to date if the window needs it.
        if shared.paused() {
            if shared.redraw.swap(false, Ordering::AcqRel) {
                present_all(&mut painters, shared, &last_frame, &s, None, None);
            }
            std::thread::sleep(Duration::from_millis(15));
            next = Instant::now();
            resumed_at = frames;
            continue;
        }
        // Test aid: NDS_RECOMP_UI_SHOT=<folder> opens the Controls, Sliders and About windows after
        // 5 s, saves pictures of the windows there, and closes the game.
        if frames == 300
            && let Some(dir) = &ui_shot
        {
            menubar::post(id::CONTROLS);
            menubar::post(id::SLIDERS);
            menubar::post(id::ABOUT);
            std::thread::sleep(Duration::from_millis(800));
            let _ = std::fs::create_dir_all(dir);
            for (name, hwnd) in [("main.png", shared.hwnd.load(Ordering::Acquire)), ("controls.png", menubar::controls_hwnd()), ("sliders.png", menubar::sliders_hwnd()), ("about.png", menubar::about_hwnd())] {
                let (w, h, px) = gdi::capture_window(hwnd);
                if w > 0 {
                    let file = std::fs::File::create(Path::new(dir).join(name)).map_err(|e| e.to_string())?;
                    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w as u32, h as u32);
                    enc.set_color(png::ColorType::Rgb);
                    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
                    let data: Vec<u8> = px.iter().flat_map(|&c| [(c >> 16) as u8, (c >> 8) as u8, c as u8]).collect();
                    writer.write_image_data(&data).map_err(|e| e.to_string())?;
                }
            }
            break Ok(());
        }
        let marks = shared.bookmarks.load(Ordering::Relaxed);
        while seen_bookmarks < marks {
            session.bookmarks.push(frames);
            seen_bookmarks += 1;
        }
        // Wait for this frame's moment (keeping the sound fed meanwhile) unless the sound queue
        // is nearly dry, in which case run at once to refill it.
        let (target, low) = crate::settings::buffer_levels(s.buffer);
        let (target, low) = (target * crate::audio::FRAMES, low * crate::audio::FRAMES);
        let queued = audio.as_mut().map(|a| {
            a.top_up();
            a.queued()
        });
        if queued == Some(0) && frames > 60 && frames > resumed_at + 30 {
            session.gaps.push(frames);
        }
        let starving = queued.is_some_and(|q| q < low);
        if !starving {
            while Instant::now() + Duration::from_millis(2) < next {
                if let Some(a) = audio.as_mut() {
                    a.top_up();
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            wait_until(next);
        }
        let start = Instant::now();
        let late = start.saturating_duration_since(next);
        if late > FRAME && frames > 60 && frames > resumed_at + 30 {
            session.late.push((frames, late.as_secs_f32() * 1000.0));
        }
        // Read the controls as late as possible, just before the game reads them, then run.
        let pad_bits = pad.poll();
        let (from_pad, pad_touch, stylus_on, stylus_tap) = {
            let b = lock(&shared.binds);
            (b.ds_keys(&HashSet::new(), pad_bits), b.touch_from(&HashSet::new(), pad_bits), b.stylus, b.stylus_tap)
        };
        cpu.bus.keys = (shared.keys.load(Ordering::Relaxed) & from_pad) as u16;
        // Touch: the mouse first, then touch points held on the keyboard, then on the
        // controller, then the controller stylus.
        let (sx, sy) = pad.stick();
        if stylus_on && (sx != 0.0 || sy != 0.0) {
            stylus.0 = (stylus.0 + sx * 4.0).clamp(0.0, W as f32 - 1.0);
            stylus.1 = (stylus.1 + sy * 4.0).clamp(0.0, H as f32 - 1.0);
            stylus_seen = Instant::now();
        }
        let tapping = stylus_on && pad_bits & stylus_tap != 0;
        if tapping {
            stylus_seen = Instant::now();
        }
        let unpack = |t: u32| (t != NO_TOUCH).then_some(((t >> 8) as u8, t as u8));
        cpu.bus.arm7.touch = unpack(shared.touch.load(Ordering::Relaxed))
            .or(unpack(shared.key_touch.load(Ordering::Relaxed)))
            .or(pad_touch)
            .or(tapping.then_some((stylus.0 as u8, stylus.1 as u8)));
        frames += 1;
        if let Some(log) = inputs.as_mut() {
            log.record(frames, cpu.bus.keys, cpu.bus.arm7.touch);
        }
        let interp_before = cpu.stats.interp_insns;
        // Each run ends where the DS finishes drawing a picture (the start of line 192): the
        // picture is shown the moment it exists, and the buttons read above are the ones the
        // game reads next (it reads them as that line begins). Ending at line 0 instead would
        // hold every picture back a frame, adding ~17 ms of delay on top of the game's own.
        // The game runs exactly the same either way; only when we look and show changes.
        // A panic inside is caught here, so the report can still show both CPUs.
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::runtime::run_window_frame(&mut cpu, frames)));
        let work = start.elapsed().as_secs_f32() * 1000.0;
        session.work_ms.push(work);
        session.interp.push((cpu.stats.interp_insns - interp_before).min(u64::from(u32::MAX)) as u32);
        let report = |kind: &str, reason: &str, cpu: &Cpu, session: &Session, minidump: bool| -> Option<PathBuf> {
            let dir = crate::diag::crashes_dir()?;
            let cx = crate::diag::Context {
                kind,
                reason,
                title: &opts.title,
                rom_id: &shared.rom_id,
                rom_hash: shared.rom_hash,
                frame: frames,
                session: session.text(&opts.title, cpu.rt.enabled),
                inputs: inputs.as_ref(),
                start_save: Some(&start_save),
                minidump,
                events: s.event_log,
            };
            let folder = crate::diag::write(&dir, &cx, Some(cpu)).ok();
            crate::diag::prune(&dir, s.keep as usize);
            folder
        };
        let failed = match ran {
            Err(_) => Some(("panic", format!("the program hit an internal error: {}", crate::diag::take_panic().unwrap_or_default()))),
            Ok(()) if cpu.stopping => Some(("stopped", format!("the game stopped: {}", cpu.stop_reason))),
            Ok(()) => None,
        };
        if let Some((kind, why)) = failed {
            // The save first, then the report; if even a rescue copy fails there is
            // nowhere left to put it.
            if cpu.bus.arm7.save_dirty
                && let Some(path) = &opts.save
            {
                if write_save(path, &cpu.bus.arm7.save, s.save_backups).is_err() {
                    let _ = crate::runtime::write_atomic(&path.with_extension("rescue.sav"), &cpu.bus.arm7.save);
                }
                cpu.bus.arm7.save_dirty = false;
            }
            let at = if s.crash_reports { report(kind, &why, &cpu, &session, kind == "panic") } else { None };
            break Err(match at {
                Some(folder) => format!("{why}\n\nA diagnostic report was saved in:\n{}", folder.display()),
                None => why,
            });
        }
        if shared.dump_now.swap(false, Ordering::AcqRel) {
            let note = match report("manual", "saved on request (Ctrl+F11)", &cpu, &session, false) {
                Some(folder) => format!("Diagnostic report saved in:\n{}", folder.display()),
                None => "Couldn't save the diagnostic report.".to_string(),
            };
            *lock(&shared.note) = Some(note);
            let _ = wake.send_event(());
        }
        // Below the minimum spec: told once per PC (settings remember it), after a minute of
        // play, if over the last 30 s a quarter of frames needed longer than the DS's 16.7 ms.
        if !min_spec_told && !s.min_spec_noticed && frames > 3600 && frames > resumed_at + 1800 {
            let recent = &session.work_ms[session.work_ms.len() - 1800..];
            let slow = recent.iter().filter(|&&t| t > 16.7).count();
            if slow * 4 > recent.len() {
                min_spec_told = true;
                lock(&shared.settings).min_spec_noticed = true;
                shared.save_settings_now.store(true, Ordering::Release);
                *lock(&shared.note) = Some(format!(
                    "This PC is below the minimum for smooth play of this game: over the last 30 seconds, {}% of frames needed longer than the DS's 16.7 ms.\n\nThe game still plays exactly right, but you may notice stutter. Things that help: close other programs; Sound > Sound buffer: Safe; Advanced > Sound processor: Recompiled; Advanced > Game priority on.\n\nThis message is shown once.",
                    slow * 100 / recent.len()
                ));
                let _ = wake.send_event(());
            }
        }
        let swap = cpu.bus.io16(0x0400_0304) & 0x8000 != 0;
        let frame = stacked(&cpu.bus.gpu, swap);
        let overlay = s.perf_overlay.then(|| {
            if recent_work.len() == 30 {
                recent_work.pop_front();
            }
            recent_work.push_back(work);
            if recent_starts.len() == 61 {
                recent_starts.pop_front();
            }
            recent_starts.push_back(start);
            let avg = recent_work.iter().sum::<f32>() / recent_work.len() as f32;
            let fps = match (recent_starts.front(), recent_starts.back()) {
                (Some(a), Some(b)) if recent_starts.len() > 1 => (recent_starts.len() - 1) as f64 / b.duration_since(*a).as_secs_f64().max(1e-6),
                _ => 0.0,
            };
            format!("{avg:.1} ms  {fps:.1} fps")
        });
        let pointer = (stylus_seen.elapsed() < Duration::from_secs(2)).then_some((stylus.0 as u8, stylus.1 as u8));
        present_all(&mut painters, shared, &frame, &s, overlay.as_deref(), pointer);
        if frames == 3 || session.renderer.is_empty() {
            session.renderer = match &painters[0] {
                Paint::D3d(Some(_)) => "Direct3D 11".into(),
                Paint::D3d(None) => "Direct3D 11 (not started yet)".into(),
                Paint::Gdi(_) if s0.renderer_d3d => "Standard (Direct3D 11 couldn't start)".into(),
                Paint::Gdi(_) => "Standard".into(),
            };
        }
        if let Some(why) = lock(&D3D_FAILED).take() {
            *lock(&shared.note) = Some(format!("{why}\n\nThe standard renderer is drawing instead, so the game carries on as usual. (Tweaks > Renderer.)"));
            let _ = wake.send_event(());
        }
        last_frame.clone_from(&frame);
        *lock(&shared.frame) = frame;
        shared.frame_no.store(frames, Ordering::Release);
        if let Some(a) = audio.as_mut() {
            let vol = if s.mute { 0.0 } else { s.volume as f32 / 100.0 };
            a.push(cpu.bus.hw7.sound.out.drain(..), vol);
        }
        // The next frame's moment: one DS frame on, nudged by at most 0.5% to keep the sound
        // queue level (too full: a little slower; too empty: a little faster).
        let correction = queued.map_or(1.0, |q| {
            let target = target as f64;
            1.0 + 0.005 * ((q as f64 - target) / target).clamp(-1.0, 1.0)
        });
        next += FRAME.mul_f64(correction);
        let now = Instant::now();
        if now > next + FRAME * 3 {
            // Behind by more than a few frames (Windows paused us: minimizing, another program
            // starting): carry on from here, one small hitch, rather than racing through the
            // backlog. If that leaves the sound queue low, the refill above runs frames at once.
            next = now;
        }
        // Write the save file a few seconds after the game last changed it. A failed write
        // (OneDrive or an antivirus holding the file briefly) never quits the game: the save
        // stays in memory and the write is retried a few seconds later.
        if cpu.bus.arm7.save_dirty && frames - saved_at > 180 {
            saved_at = frames;
            match opts.save.as_ref().map_or(Ok(()), |path| write_save(path, &cpu.bus.arm7.save, s.save_backups)) {
                Ok(()) => {
                    cpu.bus.arm7.save_dirty = false;
                    save_warned = false;
                }
                Err(e) => {
                    if !save_warned {
                        save_warned = true;
                        *lock(&shared.note) = Some(format!("Couldn't write the save, so it is kept in memory and retried every few seconds.\n{e}"));
                        let _ = wake.send_event(());
                    }
                }
            }
        }
    };
    let s = lock(&shared.settings).clone();
    // The final save flush must never silently lose progress: on failure, try a rescue copy
    // beside the save, and tell the player either way.
    let mut save_note = None;
    if cpu.bus.arm7.save_dirty
        && let Some(path) = &opts.save
        && let Err(e) = write_save(path, &cpu.bus.arm7.save, s.save_backups)
    {
        let rescue = path.with_extension("rescue.sav");
        save_note = Some(match crate::runtime::write_atomic(&rescue, &cpu.bus.arm7.save) {
            Ok(()) => format!("{e}\n\nThe save was written beside it as\n{}\nRename it over the .sav to use it.", rescue.display()),
            Err(e2) => format!("{e}\n\nA rescue copy failed too: {e2}"),
        });
    }
    if let (Some(dir), Some(h)) = (&opts.harvest, &cpu.harvest)
        && h.entry_count() > 0
    {
        h.save(dir)?;
    }
    if let Some(dir) = &opts.reports
        && frames > 0
        && s.session_reports
    {
        session.write(dir, &opts.title, cpu.rt.enabled)?;
        crate::diag::prune(dir, s.keep as usize);
    }
    match save_note {
        Some(n) => Err(match result {
            Err(e) => format!("{e}\n\n{n}"),
            Ok(()) => n,
        }),
        None => result,
    }
}

struct App {
    window: Option<Window>,
    /// The touch-screen window while the screens are detached.
    window2: Option<Window>,
    shared: Arc<Shared>,
    title: String,
    /// Title-bar text: always the project's name. The game's own name (`title`) stays in the
    /// About window and the reports, read from the owner's ROM at run time.
    caption: String,
    /// Per window (main, touch-screen): mouse position and whether the left button is down.
    pointer: [((f64, f64), bool); 2],
    /// Drawing for each window when Windows asks for a repaint (standard renderer only).
    painters: [Paint; 2],
    /// Keyboard keys held now.
    held: HashSet<KeyCode>,
    mods: ModifiersState,
    /// The menu bar (Win32 handle).
    menu: isize,
    menu_wake: Option<EventLoopProxy<()>>,
    save: Option<PathBuf>,
}

/// The name every game window shows in its title bar.
const APP_NAME: &str = "Scars of Time";

const HELP: &str = "Keys (change them in Controls > Configure, or F1):\n\
    D-pad: arrow keys    A: X    B: Z    X: S    Y: A\n\
    L: Q    R: W    Start: Enter    Select: Backspace\n\
    Touch screen: click or drag with the mouse.\n\
    Controllers: Xbox-style, PlayStation 4/5 and Switch Pro pads work when plugged in;\n\
    for any other pad: Controls (F1) > Set up this controller.\n\n\
    Shortcuts:\n\
    F1  Controls window\n\
    Ctrl+P  Pause / resume\n\
    Ctrl+M  Mute\n\
    Alt+Enter  Fullscreen (Esc leaves fullscreen)\n\
    F11  Bookmark this moment in the session report\n\
    Ctrl+F11  Save a diagnostic report now (Advanced > Diagnostics)\n\n\
    To quit, close the window (Escape never quits the game).";

impl App {
    fn hwnd(&self) -> isize {
        self.shared.hwnd.load(Ordering::Acquire)
    }

    /// Tell the game which DS buttons the held keys press (none while paused).
    fn update_keys(&self) {
        let (word, touch) = if self.shared.paused() {
            (0x0FFF, None)
        } else {
            let b = lock(&self.shared.binds);
            (b.ds_keys(&self.held, 0), b.touch_from(&self.held, 0))
        };
        self.shared.keys.store(word, Ordering::Relaxed);
        self.shared.key_touch.store(touch.map_or(NO_TOUCH, |(x, y)| (u32::from(x) << 8) | u32::from(y)), Ordering::Relaxed);
    }

    /// The About window's text (see `CREDIT`): who made this, what the original game is, and how this
    /// build works.
    fn about_text(&self) -> String {
        let s = lock(&self.shared.settings).clone();
        let (n9, n7, native) = self.shared.code;
        let exe = std::env::current_exe().ok();
        let folder = exe.as_ref().and_then(|e| e.parent()).map(|d| d.display().to_string()).unwrap_or_default();
        let main_cpu = if native { format!("recompiled to native x86-64 code ({n9} functions); the interpreter runs anything else") } else { "interpreted (this run uses the interpreter only)".to_string() };
        let sound_cpu = match (native && s.sound_recompiled && n7 > 0, n7) {
            (true, _) => format!("recompiled ({n7} functions), chosen in Advanced > Sound processor"),
            (false, 0) => "interpreted (this program has no recompiled sound-processor code)".to_string(),
            (false, _) => format!("interpreted (default); recompiled code for it ({n7} functions) can be chosen in Advanced > Sound processor"),
        };
        [
            "Project Scars of Time".to_string(),
            format!("{} (Nintendo DS), Preserved edition", self.shared.banner.0),
            "A native Windows program, recompiled from the game's own code.".to_string(),
            String::new(),
            format!("Recompilation by {CREDIT}."),
            "An AI-assisted static recompilation project.".to_string(),
            String::new(),
            "THE ORIGINAL GAME".to_string(),
            match self.shared.banner.1.as_str() {
                "" => format!("{} belongs to its publisher. Nintendo DS is a trademark of Nintendo.", self.shared.banner.0),
                p => format!("{} (c) {p}. Nintendo DS is a trademark of Nintendo.", self.shared.banner.0),
            },
            format!(
                "This is an unofficial, private recompilation, made from the owner's legally obtained ROM. It is not affiliated with or endorsed by {} or Nintendo.",
                if self.shared.banner.1.is_empty() { "the game's publisher" } else { &self.shared.banner.1 }
            ),
            "It contains none of the game's art, music or text: those are read from the owner's ROM each time it starts.".to_string(),
            String::new(),
            "THIS BUILD".to_string(),
            format!("Game: {} ({})", self.title.split(" (").next().unwrap_or_default(), self.shared.rom_id),
            match crate::runtime::build_info() {
                "" => format!("Recompiler: Project Scars of Time (nds-recomp {}), running from the tool, not a built program", env!("CARGO_PKG_VERSION")),
                b => format!("Recompiler: Project Scars of Time (nds-recomp {}), commit {b}", env!("CARGO_PKG_VERSION")),
            },
            "Edition: Preserved: the game as it is. Settings change only how it is shown, heard and controlled.".to_string(),
            String::new(),
            "HOW IT RUNS".to_string(),
            format!("Main processor (ARM946E-S): {main_cpu}."),
            format!("Sound processor (ARM7TDMI): {sound_cpu}."),
            "Recompiled and interpreted code are checked to give byte-identical results: the same game state, pictures and sound.".to_string(),
            "Time is deterministic: the same input always gives the same game.".to_string(),
            "Graphics: both 2D engines, drawn line by line as on the DS. Sound: 16 channels mixed at 32,768 Hz stereo.".to_string(),
            "Safety: the C runtime is built in; DLLs load from System32 only; nothing goes online.".to_string(),
            String::new(),
            "FILES".to_string(),
            format!("Program, settings, controls, reports: {folder}"),
        ]
        .join("\r\n")
    }

    fn update_title(&self) {
        if let Some(w) = &self.window {
            let why = if self.shared.controls_open.load(Ordering::Acquire) {
                " - Paused (Controls window open)"
            } else if self.shared.user_pause.load(Ordering::Acquire) {
                " - Paused (Ctrl+P to resume)"
            } else if self.shared.focus_pause.load(Ordering::Acquire) {
                " - Paused (inactive)"
            } else {
                ""
            };
            w.set_title(&format!("{}{why}", self.caption));
        }
    }

    /// Which of our windows an event is for.
    fn which(&self, id: WindowId) -> Win {
        if self.window2.as_ref().is_some_and(|w| w.id() == id) { Win::Second } else { Win::Main }
    }

    fn update_touch(&self) {
        let s = lock(&self.shared.settings).clone();
        let mut value = None;
        for (i, (win, w)) in [(Win::Main, &self.window), (Win::Second, &self.window2)].into_iter().enumerate() {
            let (cursor, down) = self.pointer[i];
            if let Some(w) = w
                && down
                && !self.shared.paused()
            {
                let size = w.inner_size();
                value = value.or(touch_at(cursor, (size.width, size.height), &s, win).map(|(x, y)| (u32::from(x) << 8) | u32::from(y)));
            }
        }
        self.shared.touch.store(value.unwrap_or(NO_TOUCH), Ordering::Relaxed);
    }

    fn draw(&mut self, win: Win) {
        let frame = lock(&self.shared.frame).clone();
        let s = lock(&self.shared.settings).clone();
        let (i, hwnd) = match win {
            Win::Main => (0, self.shared.hwnd.load(Ordering::Acquire)),
            Win::Second => (1, self.shared.hwnd2.load(Ordering::Acquire)),
        };
        if s.renderer_d3d {
            // Only the emulation thread draws into a Direct3D window: ask it to.
            self.shared.redraw.store(true, Ordering::Release);
            return;
        }
        present(&mut self.painters[i], hwnd, win, &frame, &s, None, None);
    }

    /// Open or close the touch-screen window to match the layout.
    fn sync_windows(&mut self, el: &ActiveEventLoop) {
        let s = lock(&self.shared.settings).clone();
        let want = s.layout == Layout::Detached;
        if want && self.window2.is_none() {
            let n = f64::from(s.second_scale);
            let attrs = with_icon(Window::default_attributes())
                .with_title(format!("{} - Touch screen", self.caption))
                .with_inner_size(LogicalSize::new(W as f64 * n, H as f64 * n));
            if let Ok(w) = el.create_window(attrs) {
                if let Ok(handle) = w.window_handle()
                    && let RawWindowHandle::Win32(h) = handle.as_raw()
                {
                    self.shared.hwnd2.store(h.hwnd.get(), Ordering::Release);
                }
                self.window2 = Some(w);
            }
        } else if !want && self.window2.is_some() {
            self.shared.hwnd2.store(0, Ordering::Release);
            self.window2 = None;
            self.pointer[1].1 = false;
        }
    }

    /// Size the window so the picture is `n` times the DS's size (menu bar and borders added).
    fn resize(&self, n: u32) {
        let (Some(w), hwnd) = (&self.window, self.hwnd()) else { return };
        if hwnd == 0 || w.fullscreen().is_some() {
            return;
        }
        let s = lock(&self.shared.settings).clone();
        let (pw, ph) = base_size(&s, Win::Main);
        let f = w.scale_factor();
        // Never larger than the screen's work area (less the frame and menu bar); scale 0 =
        // the largest whole multiple that fits.
        let (aw, ah) = gdi::work_area(hwnd);
        let room = (f64::from(aw) - 40.0 * f, f64::from(ah) - 90.0 * f);
        let fits = ((room.0 / (pw * f)).min(room.1 / (ph * f)).floor() as u32).max(1);
        let n = if n == 0 { fits } else { n.min(fits) };
        let (cw, ch) = ((pw * f64::from(n) * f) as i32, (ph * f64::from(n) * f) as i32);
        gdi::set_client_size(hwnd, cw, ch, self.menu != 0);
    }

    fn set_fullscreen(&self, on: bool) {
        let Some(w) = &self.window else { return };
        let hwnd = self.hwnd();
        if on {
            gdi::set_menu(hwnd, 0);
            w.set_fullscreen(Some(Fullscreen::Borderless(None)));
        } else {
            w.set_fullscreen(None);
            gdi::set_menu(hwnd, self.menu);
            let n = lock(&self.shared.settings).window_scale;
            self.resize(n);
        }
    }

    fn save_settings(&self) {
        let s = lock(&self.shared.settings).clone();
        if let Some(p) = beside_exe("settings.ini")
            && let Err(e) = s.save(&p)
        {
            menubar::message(self.hwnd(), "Settings", &format!("Couldn't save the settings: {e}"));
        }
        menubar::sync(self.menu, &s, self.shared.user_pause.load(Ordering::Acquire));
    }

    /// Carry out a menu command (or a keyboard shortcut for one).
    fn command(&mut self, el: &ActiveEventLoop, cmd: u16) {
        let hwnd = self.hwnd();
        let flip = |f: &mut bool| *f = !*f;
        match cmd {
            id::PAUSE => {
                let p = !self.shared.user_pause.load(Ordering::Acquire);
                self.shared.user_pause.store(p, Ordering::Release);
            }
            id::PAUSE_INACTIVE => flip(&mut lock(&self.shared.settings).pause_unfocused),
            id::BACKUP_SAVE => {
                if self.save.is_some() {
                    self.shared.backup_now.store(true, Ordering::Release);
                } else {
                    menubar::message(hwnd, "Back up save", "This game has no save file.");
                }
            }
            id::OPEN_SAVES => {
                if let Some(dir) = self.save.as_ref().and_then(|p| p.parent()) {
                    menubar::open_folder(dir);
                }
            }
            id::EXIT => el.exit(),
            c if (id::SIZE1..id::SIZE1 + 4).contains(&c) => {
                let n = u32::from(c - id::SIZE1) + 1;
                lock(&self.shared.settings).window_scale = n;
                if lock(&self.shared.settings).fullscreen {
                    lock(&self.shared.settings).fullscreen = false;
                    self.set_fullscreen(false);
                }
                self.resize(n);
            }
            id::SIZE_FIT | id::SIZE5 | id::SIZE6 | id::SIZE8 => {
                let n = match cmd {
                    id::SIZE5 => 5,
                    id::SIZE6 => 6,
                    id::SIZE8 => 8,
                    _ => 0,
                };
                lock(&self.shared.settings).window_scale = n;
                if lock(&self.shared.settings).fullscreen {
                    lock(&self.shared.settings).fullscreen = false;
                    self.set_fullscreen(false);
                }
                self.resize(n);
            }
            id::RENDER_STANDARD | id::RENDER_D3D => {
                let d3d = cmd == id::RENDER_D3D;
                let changed = lock(&self.shared.settings).renderer_d3d != d3d;
                lock(&self.shared.settings).renderer_d3d = d3d;
                if changed {
                    menubar::message(
                        hwnd,
                        "Renderer",
                        if d3d {
                            "Direct3D 11 will draw the game from the next time it starts.\n\nIt scales the picture on the graphics card: for 4K and large screens. The game itself is the same either way. If it can't start on this PC, the standard renderer takes over by itself."
                        } else {
                            "The standard renderer will draw the game from the next time it starts."
                        },
                    );
                }
            }
            id::FULLSCREEN => {
                let on = !lock(&self.shared.settings).fullscreen;
                lock(&self.shared.settings).fullscreen = on;
                self.set_fullscreen(on);
            }
            id::INTEGER => flip(&mut lock(&self.shared.settings).integer_scaling),
            id::SMOOTH => flip(&mut lock(&self.shared.settings).smooth),
            c if (id::L_STACKED..=id::L_DETACHED).contains(&c) => {
                let layout = [Layout::Stacked, Layout::SideBySide, Layout::Single, Layout::Detached][usize::from(c - id::L_STACKED)];
                lock(&self.shared.settings).layout = layout;
                self.sync_windows(el);
                let n = lock(&self.shared.settings).window_scale;
                self.resize(n);
            }
            id::SWAP => flip(&mut lock(&self.shared.settings).swap_screens),
            c if (id::SIZES..id::SIZES + 5).contains(&c) => {
                let mut st = lock(&self.shared.settings);
                st.sizes = crate::settings::SIZE_PRESETS[usize::from(c - id::SIZES)].0;
                st.custom[crate::settings::SLIDER_SIZES] = false;
                drop(st);
                let n = lock(&self.shared.settings).window_scale;
                self.resize(n);
            }
            c if (id::PIP_CORNER..id::PIP_CORNER + 4).contains(&c) => {
                lock(&self.shared.settings).pip_corner = crate::settings::Corner::ALL[usize::from(c - id::PIP_CORNER)];
            }
            c if (id::PIP_SIZE..id::PIP_SIZE + 3).contains(&c) => {
                let mut st = lock(&self.shared.settings);
                st.pip_size = crate::settings::PIP_SIZE_PRESETS[usize::from(c - id::PIP_SIZE)];
                st.custom[crate::settings::SLIDER_PIP_SIZE] = false;
            }
            c if (id::PIP_OPACITY..id::PIP_OPACITY + 4).contains(&c) => {
                let mut st = lock(&self.shared.settings);
                st.pip_opacity = crate::settings::PIP_OPACITY_PRESETS[usize::from(c - id::PIP_OPACITY)];
                st.custom[crate::settings::SLIDER_PIP_OPACITY] = false;
            }
            c if (id::SECOND_SIZE..id::SECOND_SIZE + 4).contains(&c) => {
                let n = u32::from(c - id::SECOND_SIZE) + 1;
                lock(&self.shared.settings).second_scale = n;
                if let Some(w) = &self.window2 {
                    let _ = w.request_inner_size(LogicalSize::new(W as f64 * f64::from(n), H as f64 * f64::from(n)));
                }
            }
            id::RESET_SCREENS => {
                lock(&self.shared.settings).reset_screens();
                self.sync_windows(el);
                let n = lock(&self.shared.settings).window_scale;
                self.resize(n);
            }
            id::PERF => flip(&mut lock(&self.shared.settings).perf_overlay),
            c if (id::COLORS..id::COLORS + 5).contains(&c) => {
                lock(&self.shared.settings).colors = crate::colors::ColorMode::ALL[usize::from(c - id::COLORS)];
            }
            c if (id::VOL100..id::VOL100 + 4).contains(&c) => {
                let mut s = lock(&self.shared.settings);
                s.volume = crate::settings::VOLUME_PRESETS[usize::from(c - id::VOL100)];
                s.custom[crate::settings::SLIDER_VOLUME] = false;
                s.mute = false;
            }
            id::MUTE => flip(&mut lock(&self.shared.settings).mute),
            id::BUF_LOW | id::BUF_NORMAL | id::BUF_SAFE => {
                let mut st = lock(&self.shared.settings);
                st.buffer = crate::settings::BUFFER_PRESETS[usize::from(cmd - id::BUF_LOW)];
                st.custom[crate::settings::SLIDER_BUFFER] = false;
            }
            id::SLIDERS => {
                let s = lock(&self.shared.settings).clone();
                menubar::open_sliders(hwnd, &s);
            }
            id::SLIDERS_CHANGED => {
                let (pos, done) = menubar::slider_values();
                // Resize the window to the new screen sizes once the slider is let go (the
                // picture already follows while dragging, inside the current window).
                let resize = menubar::apply_sliders(&mut lock(&self.shared.settings), pos, done);
                if resize {
                    let n = lock(&self.shared.settings).window_scale;
                    self.resize(n);
                }
            }
            id::SLIDERS_RESET => {
                let d = Settings::default();
                let mut s = lock(&self.shared.settings);
                (s.volume, s.buffer, s.sizes, s.pip_size, s.pip_opacity, s.custom) = (d.volume, d.buffer, d.sizes, d.pip_size, d.pip_opacity, d.custom);
                drop(s);
                let n = lock(&self.shared.settings).window_scale;
                self.resize(n);
            }
            id::SLIDERS_ALLOW => {
                let mut s = lock(&self.shared.settings);
                s.sliders = !s.sliders;
                let before = s.sizes;
                s.snap_to_presets();
                let resize = s.sizes != before;
                drop(s);
                if resize {
                    let n = lock(&self.shared.settings).window_scale;
                    self.resize(n);
                }
            }
            c if (id::SLIDER_CUSTOM..id::SLIDER_CUSTOM + 5).contains(&c) => {
                let mut s = lock(&self.shared.settings);
                let i = usize::from(c - id::SLIDER_CUSTOM);
                s.custom[i] = !s.custom[i];
                let before = s.sizes;
                s.snap_to_presets();
                let resize = s.sizes != before;
                drop(s);
                if resize {
                    let n = lock(&self.shared.settings).window_scale;
                    self.resize(n);
                }
            }
            id::CONTROLS => {
                self.held.clear();
                let link = ControlsLink {
                    binds: Arc::clone(&self.shared.binds),
                    open: Arc::clone(&self.shared.controls_open),
                    ini: beside_exe("controls.ini"),
                    frame: Arc::clone(&self.shared.frame),
                };
                menubar::open_controls(hwnd, link);
            }
            id::PRIORITY => flip(&mut lock(&self.shared.settings).game_priority),
            id::SOUND_INTERP => lock(&self.shared.settings).sound_recompiled = false,
            id::SOUND_NATIVE => lock(&self.shared.settings).sound_recompiled = true,
            id::SAVE_BACKUPS => flip(&mut lock(&self.shared.settings).save_backups),
            id::SESSION_REPORTS => flip(&mut lock(&self.shared.settings).session_reports),
            id::OPEN_REPORTS => {
                if let Some(d) = beside_exe("reports") {
                    menubar::open_folder(&d);
                }
            }
            id::CRASH => flip(&mut lock(&self.shared.settings).crash_reports),
            id::REPLAY_LOG => flip(&mut lock(&self.shared.settings).replay_log),
            id::HIST_1K => lock(&self.shared.settings).history = 1024,
            id::HIST_4K => lock(&self.shared.settings).history = 4096,
            id::HIST_16K => lock(&self.shared.settings).history = 16_384,
            id::WATCHDOG => flip(&mut lock(&self.shared.settings).watchdog),
            id::EVENT_LOG => flip(&mut lock(&self.shared.settings).event_log),
            id::KEEP_10 => lock(&self.shared.settings).keep = 10,
            id::KEEP_30 => lock(&self.shared.settings).keep = 30,
            id::KEEP_100 => lock(&self.shared.settings).keep = 100,
            id::DUMP_NOW => self.shared.dump_now.store(true, Ordering::Release),
            id::OPEN_CRASHES => {
                if let Some(d) = beside_exe("crashes") {
                    menubar::open_folder(&d);
                }
            }
            id::HELP_KEYS => menubar::message(hwnd, "Keys and shortcuts", HELP),
            id::ABOUT => {
                let text = self.about_text();
                menubar::open_about(hwnd, &text);
            }
            _ => {}
        }
        self.sync_windows(el);
        self.shared.redraw.store(true, Ordering::Release);
        // Settings are written when a change is final (not on every step of a slider drag).
        if cmd != id::SLIDERS_CHANGED || menubar::slider_values().1 {
            self.save_settings();
        } else {
            let s = lock(&self.shared.settings).clone();
            menubar::sync(self.menu, &s, self.shared.user_pause.load(Ordering::Acquire));
        }
        if cmd != id::SLIDERS_CHANGED {
            menubar::show_sliders(&lock(&self.shared.settings).clone());
        }
        self.update_title();
        self.update_keys();
    }
}

impl ApplicationHandler<()> for App {
    /// The emulation stopped or has a message, or a menu command arrived.
    fn user_event(&mut self, el: &ActiveEventLoop, _event: ()) {
        if self.shared.quit.load(Ordering::SeqCst) {
            el.exit();
            return;
        }
        if self.shared.save_settings_now.swap(false, Ordering::AcqRel) {
            self.save_settings();
        }
        let note = lock(&self.shared.note).take();
        if let Some(n) = note {
            menubar::message(self.hwnd(), &self.caption, &n);
        }
        for cmd in menubar::take() {
            self.command(el, cmd);
        }
        // The Controls window may have closed.
        self.update_title();
        self.update_keys();
    }

    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let s = lock(&self.shared.settings).clone();
        let (pw, ph) = base_size(&s, Win::Main);
        // Created at 2x when "largest that fits" (0) is chosen; `resize` below fits it.
        let n = f64::from(if s.window_scale == 0 { 2 } else { s.window_scale });
        let attrs = with_icon(Window::default_attributes().with_title(&self.caption).with_inner_size(LogicalSize::new(pw * n, ph * n)));
        match el.create_window(attrs) {
            Ok(w) => {
                if let Ok(handle) = w.window_handle()
                    && let RawWindowHandle::Win32(h) = handle.as_raw()
                {
                    let hwnd = h.hwnd.get();
                    self.shared.hwnd.store(hwnd, Ordering::Release);
                    self.menu = menubar::build();
                    if let Some(wake) = self.menu_wake.take() {
                        menubar::attach(hwnd, self.menu, wake);
                    }
                    menubar::sync(self.menu, &s, false);
                }
                self.window = Some(w);
                self.resize(s.window_scale);
                if s.fullscreen {
                    self.set_fullscreen(true);
                }
                self.sync_windows(el);
            }
            Err(e) => {
                *lock(&self.shared.error) = Some(format!("can't open a window: {e}"));
                el.exit();
            }
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let win = self.which(id);
        let pi = if win == Win::Main { 0 } else { 1 };
        match event {
            // Closing the touch-screen window puts the screens back together.
            WindowEvent::CloseRequested if win == Win::Second => self.command(el, id::L_STACKED),
            WindowEvent::CloseRequested => {
                self.shared.hwnd.store(0, Ordering::Release);
                self.shared.hwnd2.store(0, Ordering::Release);
                el.exit();
            }
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    let pressed = event.state == ElementState::Pressed;
                    if pressed {
                        self.held.insert(code);
                    } else {
                        self.held.remove(&code);
                    }
                    if pressed && !event.repeat {
                        let (ctrl, alt) = (self.mods.control_key(), self.mods.alt_key());
                        let shortcut = match code {
                            KeyCode::F1 => Some(id::CONTROLS),
                            KeyCode::KeyP if ctrl => Some(id::PAUSE),
                            KeyCode::KeyM if ctrl => Some(id::MUTE),
                            KeyCode::Enter | KeyCode::NumpadEnter if alt => Some(id::FULLSCREEN),
                            KeyCode::Escape if lock(&self.shared.settings).fullscreen => Some(id::FULLSCREEN),
                            _ => None,
                        };
                        if let Some(cmd) = shortcut {
                            self.held.remove(&code);
                            self.command(el, cmd);
                        } else if code == KeyCode::F11 && ctrl {
                            self.command(el, id::DUMP_NOW);
                        } else if code == KeyCode::F11 {
                            self.shared.bookmarks.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    self.update_keys();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.pointer[pi].0 = (position.x, position.y);
                self.update_touch();
            }
            WindowEvent::Focused(focused) => {
                if !focused {
                    // Switching to another program: let go of every key, so none stays stuck.
                    self.held.clear();
                    self.pointer[pi].1 = false;
                    self.update_touch();
                }
                let pause = !focused && lock(&self.shared.settings).pause_unfocused && !self.shared.controls_open.load(Ordering::Acquire);
                self.shared.focus_pause.store(pause, Ordering::Release);
                self.update_title();
                self.update_keys();
            }
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                self.pointer[pi].1 = state == ElementState::Pressed;
                self.update_touch();
            }
            WindowEvent::Resized(_) => self.shared.redraw.store(true, Ordering::Release),
            WindowEvent::RedrawRequested => self.draw(win),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        // Nothing to poll: input arrives as events, frames are drawn by the emulation thread.
        el.set_control_flow(ControlFlow::Wait);
    }
}

/// What the session report says, gathered while playing.
#[derive(Default)]
struct Session {
    /// Host time each frame's emulation took (ms).
    work_ms: Vec<f32>,
    /// Frames when the sound queue had run empty (an audible gap).
    gaps: Vec<u64>,
    /// Frames that started more than one frame late, and how late (ms).
    late: Vec<(u64, f32)>,
    /// Frames when F11 was pressed.
    bookmarks: Vec<u64>,
    /// Instructions interpreted (not recompiled) in each frame.
    interp: Vec<u32>,
    /// Frames run with the sound processor's recompiled code on.
    sound_native: u64,
    /// Which renderer drew (set after the first frames).
    renderer: String,
}

fn clock(frame: u64) -> String {
    let secs = frame as f64 / 59.8261;
    format!("{:02}:{:04.1}", (secs / 60.0) as u64, secs % 60.0)
}

impl Session {
    fn write(&self, dir: &std::path::Path, title: &str, native: bool) -> Result<std::path::PathBuf, String> {
        let r = self.text(title, native);
        std::fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
        let path = dir.join(format!("session-{}.txt", crate::runtime::utc_stamp()));
        std::fs::write(&path, r).map_err(|e| format!("can't write {}: {e}", path.display()))?;
        Ok(path)
    }

    /// The session report's text (also part of diagnostic reports).
    fn text(&self, title: &str, native: bool) -> String {
        use std::fmt::Write as _;
        let mut r = String::new();
        let n = self.work_ms.len() as u64;
        let _ = writeln!(r, "Session report: {title}");
        let _ = writeln!(r, "Written (UTC): {}", crate::runtime::utc_stamp());
        let _ = writeln!(r, "Program: {}", std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default());
        let _ = writeln!(r, "Code: {}", if native { "recompiled (native)" } else { "interpreter only" });
        let _ = writeln!(r, "Renderer: {}", if self.renderer.is_empty() { "Standard" } else { &self.renderer });
        let _ = writeln!(
            r,
            "Sound processor: {}",
            match self.sound_native {
                0 => "interpreted".to_string(),
                n if n >= self.work_ms.len() as u64 => "recompiled".to_string(),
                n => format!("recompiled for {n} of {} frames", self.work_ms.len()),
            }
        );
        let _ = writeln!(
            r,
            "PC: {} ({} logical processors)",
            std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_default(),
            std::env::var("NUMBER_OF_PROCESSORS").unwrap_or_default()
        );
        let _ = writeln!(r, "Played: {} ({n} frames)\n", clock(n));
        let mut sorted = self.work_ms.clone();
        sorted.sort_by(f32::total_cmp);
        let pick = |q: f64| sorted.get(((sorted.len().max(1) - 1) as f64 * q) as usize).copied().unwrap_or(0.0);
        let over = self.work_ms.iter().filter(|&&t| t > 16.7).count();
        let _ = writeln!(r, "Work per frame (budget 16.7 ms): median {:.1} ms, 95% {:.1} ms, 99% {:.1} ms, worst {:.1} ms", pick(0.5), pick(0.95), pick(0.99), pick(1.0));
        let _ = writeln!(r, "Frames over budget: {over} of {n}");
        let _ = writeln!(r, "Sound gaps (queue ran empty): {}", self.gaps.len());
        let _ = writeln!(r, "Frames started late (> 1 frame): {}", self.late.len());
        let slow_interp = self.work_ms.iter().zip(&self.interp).filter(|&(&t, &i)| t > 16.7 && i > 20_000).count();
        let _ = writeln!(r, "Over-budget frames that ran much interpreted code (> 20k instructions): {slow_interp} of {over}");
        let mut slowest: Vec<usize> = (0..self.work_ms.len()).collect();
        slowest.sort_by(|&a, &b| self.work_ms[b].total_cmp(&self.work_ms[a]));
        let list: Vec<String> = slowest
            .iter()
            .take(15)
            .map(|&i| format!("{} {:.0} ms ({}k interp)", clock(i as u64), self.work_ms[i], self.interp.get(i).copied().unwrap_or(0) / 1000))
            .collect();
        let _ = writeln!(r, "  slowest frames: {}", list.join(", "));
        if !self.gaps.is_empty() {
            let list: Vec<String> = self.gaps.iter().take(60).map(|&f| clock(f)).collect();
            let _ = writeln!(r, "  sound gaps at: {}", list.join(", "));
        }
        if !self.late.is_empty() {
            let list: Vec<String> = self.late.iter().take(60).map(|&(f, ms)| format!("{} ({ms:.0} ms)", clock(f))).collect();
            let _ = writeln!(r, "  late at: {}", list.join(", "));
        }
        let _ = writeln!(r, "\nBookmarks (F11): {}", self.bookmarks.len());
        for &b in &self.bookmarks {
            let lo = b.saturating_sub(180) as usize;
            let hi = (b as usize + 60).min(self.work_ms.len());
            let window = &self.work_ms[lo.min(hi)..hi];
            let worst = window.iter().copied().fold(0.0f32, f32::max);
            let avg = if window.is_empty() { 0.0 } else { window.iter().sum::<f32>() / window.len() as f32 };
            let near = |f: u64| f + 180 >= b && f <= b + 60;
            let _ = writeln!(
                r,
                "  {} (frame {b}): 3 s before to 1 s after: work avg {avg:.1} ms, worst {worst:.1} ms; sound gaps {}; late frames {}",
                clock(b),
                self.gaps.iter().filter(|&&f| near(f)).count(),
                self.late.iter().filter(|&&(f, _)| near(f)).count()
            );
        }
        r
    }
}

/// The program's own icon (resource 1, put in at build time) in the title bar and taskbar.
fn with_icon(attrs: winit::window::WindowAttributes) -> winit::window::WindowAttributes {
    use winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};
    let icon = |size| winit::window::Icon::from_resource(1, Some(winit::dpi::PhysicalSize::new(size, size))).ok();
    attrs.with_window_icon(icon(32)).with_taskbar_icon(icon(64))
}

/// The game's English title from the ROM's banner: (name, publisher). Banners hold up to three
/// lines; the last is the publisher when there is more than one.
fn banner_title(rom: &[u8]) -> Option<(String, String)> {
    let at = u32::from_le_bytes(rom.get(0x68..0x6C)?.try_into().ok()?) as usize;
    let raw = rom.get(at + 0x340..at + 0x440)?; // English title: 128 UTF-16 units
    let units: Vec<u16> = raw.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&u| u != 0).collect();
    let text = String::from_utf16_lossy(&units);
    let mut lines: Vec<String> = text.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
    let publisher = if lines.len() > 1 { lines.pop().unwrap_or_default() } else { String::new() };
    let name = lines.join(" ");
    (!name.is_empty()).then_some((name, publisher))
}

/// A picture of a window saved as a PNG (test aid for the game's and builder's windows).
pub fn save_window_png(hwnd: isize, path: &Path) -> Result<(), String> {
    let (w, h, px) = gdi::capture_window(hwnd);
    if w <= 0 {
        return Err("nothing to capture".into());
    }
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w as u32, h as u32);
    enc.set_color(png::ColorType::Rgb);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    let data: Vec<u8> = px.iter().flat_map(|&c| [(c >> 16) as u8, (c >> 8) as u8, c as u8]).collect();
    writer.write_image_data(&data).map_err(|e| e.to_string())
}

/// Drawing with the Windows GDI: 32-bit top-down bitmaps stretched into the window.
mod gdi {
    use std::ffi::c_void;
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLACKNESS, COLORONCOLOR, DIB_RGB_COLORS, GetDC, PatBlt, ReleaseDC, SRCCOPY,
        SetStretchBltMode, StretchDIBits,
    };

    fn info(w: i32, h: i32) -> BITMAPINFO {
        // SAFETY: zero is a valid bit pattern for this plain C struct.
        let mut info: BITMAPINFO = unsafe { std::mem::zeroed() };
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down rows
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        info
    }

    /// Draws one window's frames: every screen into an off-screen bitmap (so nothing
    /// flickers), then the bitmap into the window. The bitmaps and font are kept between frames.
    pub struct Painter {
        mem: isize,
        bmp: isize,
        old_bmp: isize,
        size: (i32, i32),
        /// A screen-sized bitmap for see-through drawing (picture-in-picture).
        src: isize,
        src_bmp: isize,
        src_old: isize,
        src_bits: *mut u32,
        font: isize,
        font_size: i32,
    }

    // SAFETY: the handles and pointer are only used by the thread that owns the Painter.
    unsafe impl Send for Painter {}

    impl Default for Painter {
        fn default() -> Painter {
            Painter { mem: 0, bmp: 0, old_bmp: 0, size: (0, 0), src: 0, src_bmp: 0, src_old: 0, src_bits: std::ptr::null_mut(), font: 0, font_size: 0 }
        }
    }

    /// One screen to draw: its pixels, where (x, y, w, h), opacity.
    pub type ScreenView<'a> = (&'a [u32], (i32, i32, i32, i32), u8);

    /// One DS screen's pixels.
    const SW: i32 = crate::gpu::W as i32;
    const SH: i32 = crate::gpu::H as i32;

    impl Painter {
        /// Draw `views` (screen pixels, where, opacity) into the window, plus optional text
        /// (text, size) in the corner. `smooth` blends pixels when scaling.
        pub fn paint(&mut self, hwnd: isize, win: (i32, i32), views: &[ScreenView], smooth: bool, text: Option<(&str, i32)>, marks: &[(i32, i32)]) {
            use windows_sys::Win32::Graphics::Gdi::{
                AlphaBlend, BLENDFUNCTION, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteObject, HALFTONE,
                SelectObject, SetBkMode, SetBrushOrgEx, SetTextColor, TRANSPARENT, TextOutW,
            };
            let info = info(SW, SH);
            // SAFETY: `hwnd` is a live window; every GDI object made here is owned by this
            // Painter and released in `drop`; each view's pixels hold SW*SH 32-bit values,
            // matching `info`; `src_bits` points at the SW*SH DIB section made for it.
            unsafe {
                let dc = GetDC(hwnd);
                if dc == 0 {
                    return;
                }
                if self.mem == 0 {
                    self.mem = CreateCompatibleDC(dc);
                }
                if self.size != win {
                    if self.bmp != 0 {
                        SelectObject(self.mem, self.old_bmp);
                        DeleteObject(self.bmp);
                    }
                    self.bmp = CreateCompatibleBitmap(dc, win.0, win.1);
                    self.old_bmp = SelectObject(self.mem, self.bmp);
                    self.size = win;
                }
                PatBlt(self.mem, 0, 0, win.0, win.1, BLACKNESS);
                SetStretchBltMode(self.mem, if smooth { HALFTONE } else { COLORONCOLOR });
                if smooth {
                    SetBrushOrgEx(self.mem, 0, 0, std::ptr::null_mut());
                }
                for &(px, (x, y, w, h), alpha) in views {
                    if px.len() < (SW * SH) as usize || w <= 0 || h <= 0 {
                        continue;
                    }
                    if alpha == 255 {
                        StretchDIBits(self.mem, x, y, w, h, 0, 0, SW, SH, px.as_ptr() as *const c_void, &info, DIB_RGB_COLORS, SRCCOPY);
                        continue;
                    }
                    if self.src == 0 {
                        let mut bits: *mut c_void = std::ptr::null_mut();
                        self.src_bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, 0, 0);
                        if self.src_bmp == 0 || bits.is_null() {
                            continue;
                        }
                        self.src = CreateCompatibleDC(dc);
                        self.src_old = SelectObject(self.src, self.src_bmp);
                        self.src_bits = bits.cast();
                    }
                    std::ptr::copy_nonoverlapping(px.as_ptr(), self.src_bits, (SW * SH) as usize);
                    let blend = BLENDFUNCTION { BlendOp: 0, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: 0 };
                    AlphaBlend(self.mem, x, y, w, h, self.src, 0, 0, SW, SH, blend);
                }
                if let Some((t, size)) = text {
                    if self.font_size != size {
                        if self.font != 0 {
                            DeleteObject(self.font);
                        }
                        let face: Vec<u16> = "Consolas\0".encode_utf16().collect();
                        self.font = CreateFontW(size, 0, 0, 0, 600, 0, 0, 0, 0, 0, 0, 0, 0, face.as_ptr());
                        self.font_size = size;
                    }
                    let old_font = SelectObject(self.mem, self.font);
                    SetBkMode(self.mem, TRANSPARENT as _);
                    SetTextColor(self.mem, 0x0040_E0FF);
                    let w: Vec<u16> = t.encode_utf16().collect();
                    TextOutW(self.mem, size / 2, size / 2, w.as_ptr(), w.len() as i32);
                    SelectObject(self.mem, old_font);
                }
                // The stylus pointer: a small white cross with a black outline.
                for &(x, y) in marks {
                    let n = (win.1 / 60).max(5);
                    PatBlt(self.mem, x - n - 1, y - 2, 2 * n + 3, 5, BLACKNESS);
                    PatBlt(self.mem, x - 2, y - n - 1, 5, 2 * n + 3, BLACKNESS);
                    PatBlt(self.mem, x - n, y - 1, 2 * n + 1, 3, windows_sys::Win32::Graphics::Gdi::WHITENESS);
                    PatBlt(self.mem, x - 1, y - n, 3, 2 * n + 1, windows_sys::Win32::Graphics::Gdi::WHITENESS);
                }
                BitBlt(dc, 0, 0, win.0, win.1, self.mem, 0, 0, SRCCOPY);
                ReleaseDC(hwnd, dc);
            }
        }
    }

    impl Drop for Painter {
        fn drop(&mut self) {
            use windows_sys::Win32::Graphics::Gdi::{DeleteDC, DeleteObject, SelectObject};
            // SAFETY: releasing only objects this Painter made, after selecting them out.
            unsafe {
                if self.mem != 0 {
                    if self.bmp != 0 {
                        SelectObject(self.mem, self.old_bmp);
                        DeleteObject(self.bmp);
                    }
                    DeleteDC(self.mem);
                }
                if self.src != 0 {
                    SelectObject(self.src, self.src_old);
                    DeleteObject(self.src_bmp);
                    DeleteDC(self.src);
                }
                if self.font != 0 {
                    DeleteObject(self.font);
                }
            }
        }
    }

    /// A picture of a whole window, menu bar and frame included (for the test aid).
    pub fn capture_window(hwnd: isize) -> (i32, i32, Vec<u32>) {
        use windows_sys::Win32::Graphics::Gdi::{CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, SelectObject};
        use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;
        if hwnd == 0 {
            return (0, 0, Vec::new());
        }
        let mut r = windows_sys::Win32::Foundation::RECT { left: 0, top: 0, right: 0, bottom: 0 };
        // SAFETY: `r` is a valid RECT; `hwnd` is a live window.
        unsafe { GetWindowRect(hwnd, &mut r) };
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if w <= 0 || h <= 0 {
            return (0, 0, Vec::new());
        }
        let mut px = vec![0u32; (w * h) as usize];
        // SAFETY: zero is a valid BITMAPINFO; the DCs and bitmap are released below; `px`
        // holds w*h 32-bit pixels, matching the requested format.
        unsafe {
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = w;
            info.bmiHeader.biHeight = -h;
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            info.bmiHeader.biCompression = BI_RGB;
            let dc = GetDC(0);
            let mem = CreateCompatibleDC(dc);
            let bmp = CreateCompatibleBitmap(dc, w, h);
            let old = SelectObject(mem, bmp);
            windows_sys::Win32::Storage::Xps::PrintWindow(hwnd, mem, 2 /* PW_RENDERFULLCONTENT */);
            SelectObject(mem, old);
            GetDIBits(mem, bmp, 0, h as u32, px.as_mut_ptr() as *mut c_void, &mut info, DIB_RGB_COLORS);
            DeleteObject(bmp);
            DeleteDC(mem);
            ReleaseDC(0, dc);
        }
        (w, h, px)
    }

    /// Resize the window so its drawable area is `w`×`h` (borders and menu bar added).
    pub fn set_client_size(hwnd: isize, w: i32, h: i32, has_menu: bool) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            AdjustWindowRectEx, GWL_EXSTYLE, GWL_STYLE, GetWindowLongW, SWP_NOMOVE, SWP_NOZORDER, SetWindowPos,
        };
        // SAFETY: plain calls on our live window; `r` is a valid RECT.
        unsafe {
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            let mut r = windows_sys::Win32::Foundation::RECT { left: 0, top: 0, right: w, bottom: h };
            AdjustWindowRectEx(&mut r, style, i32::from(has_menu), ex);
            let (ww, wh) = (r.right - r.left, r.bottom - r.top);
            SetWindowPos(hwnd, 0, 0, 0, ww, wh, SWP_NOMOVE | SWP_NOZORDER);
            // A narrow window wraps the menu bar onto more lines: grow by what's missing.
            let (_, ch) = client_size(hwnd);
            if ch > 0 && ch < h {
                SetWindowPos(hwnd, 0, 0, 0, ww, wh + (h - ch), SWP_NOMOVE | SWP_NOZORDER);
            }
        }
    }

    /// Show (or with 0, hide) the window's menu bar.
    pub fn set_menu(hwnd: isize, menu: isize) {
        // SAFETY: our live window and menu (or none).
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::SetMenu(hwnd, menu) };
    }

    /// The window's drawable size.
    /// The work area (screen less the taskbar) of the monitor a window is on, in pixels.
    pub fn work_area(hwnd: isize) -> (i32, i32) {
        use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
        // SAFETY: a zeroed, sized MONITORINFO filled by Windows for our window's monitor.
        unsafe {
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi) == 0 {
                return (1920, 1040);
            }
            (mi.rcWork.right - mi.rcWork.left, mi.rcWork.bottom - mi.rcWork.top)
        }
    }

    pub fn client_size(hwnd: isize) -> (i32, i32) {
        let mut r = windows_sys::Win32::Foundation::RECT { left: 0, top: 0, right: 0, bottom: 0 };
        // SAFETY: `hwnd` is the live window (cleared before it closes); `r` is a valid RECT.
        let ok = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut r) };
        if ok == 0 { (0, 0) } else { (r.right - r.left, r.bottom - r.top) }
    }
}

/// Windows' sleep normally wakes in steps of about 15.6 ms, as long as a DS frame. Asking for
/// 1 ms steps while the game runs keeps frame pacing even.
mod timer {
    pub struct Fine;
    impl Fine {
        pub fn new() -> Fine {
            // SAFETY: plain call with a constant; undone by the matching call in `drop`.
            unsafe { windows_sys::Win32::Media::timeBeginPeriod(1) };
            Fine
        }
    }

    impl Drop for Fine {
        fn drop(&mut self) {
            // SAFETY: matches the `timeBeginPeriod(1)` in `new`.
            unsafe { windows_sys::Win32::Media::timeEndPeriod(1) };
        }
    }

    /// "Game priority" for the emulation thread: above-normal process priority, a high thread
    /// priority, and membership of Windows' Multimedia Class Scheduler as a game, so Windows
    /// gives it CPU time ahead of ordinary background work. It only changes *when* the game
    /// runs, never what it computes. Switched on and off from the menu.
    #[derive(Default)]
    pub struct Priority {
        on: Option<bool>,
        mmcss: isize,
    }

    impl Priority {
        pub fn set(&mut self, on: bool) {
            use windows_sys::Win32::System::Threading::{
                ABOVE_NORMAL_PRIORITY_CLASS, AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, GetCurrentProcess,
                GetCurrentThread, NORMAL_PRIORITY_CLASS, SetPriorityClass, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
                THREAD_PRIORITY_NORMAL,
            };
            if self.on == Some(on) {
                return;
            }
            self.on = Some(on);
            // SAFETY: plain calls on this process's and this thread's own pseudo-handles; the
            // MMCSS registration is undone with the handle it returned.
            unsafe {
                if on {
                    SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS);
                    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                    let task: Vec<u16> = "Games\0".encode_utf16().collect();
                    let mut index = 0u32;
                    self.mmcss = AvSetMmThreadCharacteristicsW(task.as_ptr(), &mut index);
                } else {
                    if self.mmcss != 0 {
                        AvRevertMmThreadCharacteristics(self.mmcss);
                        self.mmcss = 0;
                    }
                    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL);
                    SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Corner;

    fn rects(s: &Settings, win: Win, w: u32, h: u32) -> Vec<(usize, Rect, u8)> {
        views(s, win, w, h).into_iter().map(|v| (v.screen, v.rect, v.alpha)).collect()
    }

    #[test]
    fn layouts_place_the_screens() {
        let mut s = Settings::default();
        assert_eq!(rects(&s, Win::Main, 512, 768), vec![(0, (0, 0, 512, 384), 255), (1, (0, 384, 512, 384), 255)]);
        s.swap_screens = true;
        assert_eq!(rects(&s, Win::Main, 512, 768)[0].0, 1);
        s.swap_screens = false;
        s.layout = Layout::SideBySide;
        assert_eq!(rects(&s, Win::Main, 1024, 384), vec![(0, (0, 0, 512, 384), 255), (1, (512, 0, 512, 384), 255)]);
        s.layout = Layout::Detached;
        assert_eq!(rects(&s, Win::Main, 512, 384), vec![(0, (0, 0, 512, 384), 255)]);
        assert_eq!(rects(&s, Win::Second, 512, 384), vec![(1, (0, 0, 512, 384), 255)]);
    }

    #[test]
    fn screen_sizes_and_integer_scaling() {
        let mut s = Settings { sizes: (2, 1), ..Default::default() };
        // Top 2:1: base 256 x 288; at 2x the top is 512x384, the touch screen 256x192.
        assert_eq!(rects(&s, Win::Main, 512, 576), vec![(0, (0, 0, 512, 384), 255), (1, (128, 384, 256, 192), 255)]);
        s.sizes = (1, 1);
        s.integer_scaling = true;
        assert_eq!(rects(&s, Win::Main, 600, 900)[0].1, (44, 66, 512, 384));
    }

    #[test]
    fn picture_in_picture() {
        let s = Settings { layout: Layout::Single, pip_corner: Corner::BottomRight, pip_size: 25, pip_opacity: 50, ..Default::default() };
        let v = rects(&s, Win::Main, 1024, 768);
        assert_eq!(v[0], (0, (0, 0, 1024, 768), 255));
        // 25% of 1024 = 256 wide, 192 high, 20 px margin, half opaque.
        assert_eq!(v[1], (1, (748, 556, 256, 192), 127));
        // A click on the PiP touches; a click on the main (top) screen does not.
        assert_eq!(touch_at((748.0 + 20.0, 556.0 + 10.0), (1024, 768), &s, Win::Main), Some((20, 10)));
        assert_eq!(touch_at((100.0, 100.0), (1024, 768), &s, Win::Main), None);
    }

    #[test]
    fn clicks_land_on_the_touch_screen() {
        let mut s = Settings::default();
        assert_eq!(touch_at((20.0, 10.0), (512, 768), &s, Win::Main), None);
        assert_eq!(touch_at((20.0, 384.0 + 10.0), (512, 768), &s, Win::Main), Some((10, 5)));
        s.swap_screens = true;
        assert_eq!(touch_at((20.0, 10.0), (512, 768), &s, Win::Main), Some((10, 5)));
        s.swap_screens = false;
        s.layout = Layout::Detached;
        assert_eq!(touch_at((20.0, 10.0), (512, 384), &s, Win::Second), Some((10, 5)));
    }

    #[test]
    fn backup_rotation_matches_only_own_backups() {
        assert!(is_backup_of("game", "game 2026-12-25_091500.sav"));
        assert!(!is_backup_of("game", "other 2026-12-25_091500.sav"));
        assert!(!is_backup_of("game", "game2 2026-12-25_091500.sav"));
        assert!(!is_backup_of("game", "game keep-this-one.sav"));
        assert!(!is_backup_of("game", "game 2026-12-25 091500.sav"));
        assert!(!is_backup_of("game", "game 2026-12-25_091500.bak"));
    }
}
