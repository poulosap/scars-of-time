//! Controllers beyond Xbox-style ones: PlayStation 4/5, Switch Pro and other pads, read
//! through Windows.Gaming.Input's raw controllers and translated by a per-model profile into
//! the same inputs an Xbox pad gives (`controls::PAD` bits, by position: the bottom face button
//! is "A"). So everything else (bindings, the Controls window, `controls.ini`) works unchanged.
//!
//! Profiles: built in for the DualShock 4, DualSense and Switch Pro Controller (recognized by
//! USB vendor and product ID), a generic guess for anything else, and taught ones: the
//! Controls window's "Set up this controller" asks for each button in turn and saves what it
//! learns for that model in `controllers.ini` next to the exe (taught ones win). Nothing is
//! downloaded or installed: this is a part of Windows 10 and later.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};

/// How a pad names its buttons, for labels in the Controls window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    Xbox = 0,
    PlayStation = 1,
    Nintendo = 2,
    Generic = 3,
}

impl Style {
    fn from_u8(v: u8) -> Style {
        match v {
            1 => Style::PlayStation,
            2 => Style::Nintendo,
            3 => Style::Generic,
            _ => Style::Xbox,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Style::Xbox => "xbox",
            Style::PlayStation => "playstation",
            Style::Nintendo => "nintendo",
            Style::Generic => "generic",
        }
    }

    fn parse(v: &str) -> Style {
        match v.trim().to_ascii_lowercase().as_str() {
            "playstation" => Style::PlayStation,
            "nintendo" => Style::Nintendo,
            "xbox" => Style::Xbox,
            _ => Style::Generic,
        }
    }
}

/// The style of the controller connected most recently (for labels).
static STYLE: AtomicU8 = AtomicU8::new(0);
/// Bumped when `controllers.ini` is written, so open readers load the new profile.
static PROFILES_GEN: AtomicU32 = AtomicU32::new(0);

pub fn current_style() -> Style {
    Style::from_u8(STYLE.load(Ordering::Relaxed))
}

pub fn set_style(s: Style) {
    STYLE.store(s as u8, Ordering::Relaxed);
}

/// A `controls::PAD` input's name on the connected pad, by position ("A" → "Cross" on a
/// PlayStation pad, "B" on a Switch Pro Controller).
pub fn label(xbox_name: &str) -> &str {
    let ps = [("A", "Cross"), ("B", "Circle"), ("X", "Square"), ("Y", "Triangle"), ("LB", "L1"), ("RB", "R1"), ("LT", "L2"), ("RT", "R2"), ("Start", "Options"), ("Back", "Share"), ("LS", "L3"), ("RS", "R3")];
    let nin = [("A", "B"), ("B", "A"), ("X", "Y"), ("Y", "X"), ("LB", "L"), ("RB", "R"), ("LT", "ZL"), ("RT", "ZR"), ("Start", "+"), ("Back", "−")];
    let table: &[(&str, &str)] = match current_style() {
        Style::PlayStation => &ps,
        Style::Nintendo => &nin,
        _ => &[],
    };
    table.iter().find(|(x, _)| *x == xbox_name).map_or(xbox_name, |(_, n)| n)
}

/// Where one input comes from on a raw controller.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    Button(u8),
    /// A hat switch's direction (0 up, 1 down, 2 left, 3 right).
    Hat(u8, u8),
    /// An axis past the threshold, towards 1 (`true`) or 0.
    Axis(u8, bool),
}

impl Source {
    fn text(self) -> String {
        match self {
            Source::Button(b) => format!("b{b}"),
            Source::Hat(s, d) => format!("h{s}{}", ["up", "down", "left", "right"][usize::from(d & 3)]),
            Source::Axis(a, up) => format!("a{a}{}", if up { "+" } else { "-" }),
        }
    }

    fn parse(v: &str) -> Option<Source> {
        let v = v.trim();
        if let Some(n) = v.strip_prefix('b') {
            return n.parse().ok().map(Source::Button);
        }
        if let Some(rest) = v.strip_prefix('h') {
            let s = rest.chars().next()?.to_digit(10)? as u8;
            let d = ["up", "down", "left", "right"].iter().position(|d| rest[1..].eq_ignore_ascii_case(d))? as u8;
            return Some(Source::Hat(s, d));
        }
        if let Some(rest) = v.strip_prefix('a') {
            // By suffix, not byte index: controllers.ini is hand-edited, and a non-ASCII
            // character (a typographic minus, say) must parse as "unknown", not panic.
            let (n, up) = rest.strip_suffix('+').map(|n| (n, true)).or_else(|| rest.strip_suffix('-').map(|n| (n, false)))?;
            return Some(Source::Axis(n.parse().ok()?, up));
        }
        None
    }
}

/// How one controller model's inputs become `PAD` bits and a right-stick position.
#[derive(Clone, PartialEq, Debug)]
pub struct Profile {
    pub name: String,
    pub style: Style,
    /// (PAD bit, where it comes from); several sources may give the same bit.
    pub map: Vec<(u32, Source)>,
    /// The right stick's axes (index, inverted), for the stylus pointer.
    pub right_x: Option<(u8, bool)>,
    pub right_y: Option<(u8, bool)>,
    /// Taught on this PC (saved in controllers.ini).
    pub taught: bool,
}

const DPAD: [(u32, u8); 4] = [(0x0001, 0), (0x0002, 1), (0x0004, 2), (0x0008, 3)];
const LSTICK: [(u32, u8, bool); 4] = [(1 << 18, 1, false), (1 << 19, 1, true), (1 << 20, 0, false), (1 << 21, 0, true)];

fn face(order: [u32; 12]) -> Vec<(u32, Source)> {
    let mut map: Vec<(u32, Source)> = order.iter().enumerate().map(|(i, &bit)| (bit, Source::Button(i as u8))).collect();
    map.extend(DPAD.iter().map(|&(bit, d)| (bit, Source::Hat(0, d))));
    map.extend(LSTICK.iter().map(|&(bit, a, up)| (bit, Source::Axis(a, up))));
    map
}

// Raw button order → PAD bits (A 0x1000 bottom, B 0x2000 right, X 0x4000 left, Y 0x8000 top,
// LB, RB, LT 1<<16, RT 1<<17, Back 0x20, Start 0x10, LS 0x40, RS 0x80).
/// PlayStation pads: Square, Cross, Circle, Triangle, L1, R1, L2, R2, Share/Create, Options, L3, R3.
const PS_ORDER: [u32; 12] = [0x4000, 0x1000, 0x2000, 0x8000, 0x0100, 0x0200, 1 << 16, 1 << 17, 0x0020, 0x0010, 0x0040, 0x0080];
/// Switch Pro Controller: B, A, Y, X, L, R, ZL, ZR, −, +, left stick, right stick.
const NIN_ORDER: [u32; 12] = [0x1000, 0x2000, 0x4000, 0x8000, 0x0100, 0x0200, 1 << 16, 1 << 17, 0x0020, 0x0010, 0x0040, 0x0080];
/// Anything else, until taught: the common HID order.
const GENERIC_ORDER: [u32; 12] = [0x1000, 0x2000, 0x4000, 0x8000, 0x0100, 0x0200, 1 << 16, 1 << 17, 0x0020, 0x0010, 0x0040, 0x0080];

/// The built-in profile for a vendor and product ID (a generic guess if unknown).
pub fn builtin(vid: u16, pid: u16) -> Profile {
    match (vid, pid) {
        (0x054C, 0x05C4 | 0x09CC | 0x0BA0) => Profile { name: "DualShock 4".into(), style: Style::PlayStation, map: face(PS_ORDER), right_x: Some((2, false)), right_y: Some((5, false)), taught: false },
        (0x054C, 0x0CE6 | 0x0DF2) => Profile { name: "DualSense".into(), style: Style::PlayStation, map: face(PS_ORDER), right_x: Some((2, false)), right_y: Some((5, false)), taught: false },
        (0x057E, 0x2009) => Profile { name: "Switch Pro Controller".into(), style: Style::Nintendo, map: face(NIN_ORDER), right_x: Some((2, false)), right_y: Some((3, false)), taught: false },
        _ => Profile { name: "Controller".into(), style: Style::Generic, map: face(GENERIC_ORDER), right_x: Some((2, false)), right_y: Some((3, false)), taught: false },
    }
}

/// A reading of a raw controller: buttons, hat switches (as up/down/left/right bits), axes 0..1.
#[derive(Clone, Default, Debug)]
pub struct Raw {
    pub buttons: Vec<bool>,
    pub hats: Vec<u8>,
    pub axes: Vec<f64>,
}

/// An axis this far from the middle counts as pushed (axes are 0..1).
const PUSH: f64 = 0.3;

impl Profile {
    /// `PAD` bits and the right stick (each axis −1..1, up negative) for a reading.
    pub fn apply(&self, r: &Raw) -> (u32, (f32, f32)) {
        let mut bits = 0;
        for &(bit, src) in &self.map {
            let on = match src {
                Source::Button(b) => r.buttons.get(usize::from(b)).copied().unwrap_or(false),
                Source::Hat(s, d) => r.hats.get(usize::from(s)).is_some_and(|h| h & (1 << d) != 0),
                Source::Axis(a, up) => r.axes.get(usize::from(a)).is_some_and(|&v| if up { v > 0.5 + PUSH } else { v < 0.5 - PUSH }),
            };
            if on {
                bits |= bit;
            }
        }
        let stick = |ax: Option<(u8, bool)>| {
            ax.and_then(|(a, _)| r.axes.get(usize::from(a))).map_or(0.0, |&v| {
                let f = ((v - 0.5) * 2.0) as f32;
                const DEAD: f32 = 0.24;
                if f.abs() < DEAD { 0.0 } else { (f.abs() - DEAD) / (1.0 - DEAD) * f.signum() }
            })
        };
        let inv = |ax: Option<(u8, bool)>| if ax.is_some_and(|a| a.1) { -1.0 } else { 1.0 };
        (bits, (stick(self.right_x) * inv(self.right_x), stick(self.right_y) * inv(self.right_y)))
    }
}

// ---- controllers.ini: taught profiles ---------------------------------------------------------

fn ini_path() -> Option<PathBuf> {
    std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("controllers.ini")))
}

/// Taught profiles by (vendor, product).
pub fn load_taught(path: &Path) -> BTreeMap<(u16, u16), Profile> {
    let mut out = BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(path) else { return out };
    let mut cur: Option<((u16, u16), Profile)> = None;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with(';')) {
        if let Some(id) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            if let Some((k, p)) = cur.take() {
                out.insert(k, p);
            }
            let ids = id.split_once(':').and_then(|(v, p)| Some((u16::from_str_radix(v.trim(), 16).ok()?, u16::from_str_radix(p.trim(), 16).ok()?)));
            cur = ids.map(|k| (k, Profile { name: "Controller".into(), style: Style::Generic, map: Vec::new(), right_x: None, right_y: None, taught: true }));
            continue;
        }
        let (Some((_, p)), Some((k, v))) = (cur.as_mut(), line.split_once('=')) else { continue };
        let (k, v) = (k.trim(), v.trim());
        match k {
            "name" => p.name = v.to_string(),
            "style" => p.style = Style::parse(v),
            "right_x" | "right_y" => {
                let axis = v.trim_end_matches('~').strip_prefix('a').and_then(|n| n.parse::<u8>().ok()).map(|a| (a, v.ends_with('~')));
                if k == "right_x" {
                    p.right_x = axis;
                } else {
                    p.right_y = axis;
                }
            }
            _ => {
                if let Some(&(bit, _)) = crate::controls::PAD.iter().find(|(_, n)| n.eq_ignore_ascii_case(k)) {
                    for src in v.split(',').filter_map(Source::parse) {
                        p.map.push((bit, src));
                    }
                }
            }
        }
    }
    if let Some((k, p)) = cur {
        out.insert(k, p);
    }
    out
}

/// Add or replace a taught profile in `controllers.ini`.
pub fn save_taught(vid: u16, pid: u16, p: &Profile) -> std::io::Result<()> {
    let Some(path) = ini_path() else { return Ok(()) };
    let mut all = load_taught(&path);
    all.insert((vid, pid), p.clone());
    let mut s = String::from(
        "; Controller models taught in the Controls window (\"Set up this controller\"), by USB\n\
         ; vendor:product ID. Inputs use Xbox names by position (A = bottom face button);\n\
         ; sources: bN = button N, h0up/down/left/right = hat switch, aN+ / aN- = axis N pushed.\n",
    );
    for ((v, pr), p) in &all {
        s += &format!("\n[{v:04X}:{pr:04X}]\nname = {}\nstyle = {}\n", p.name, p.style.name());
        for (bit, name) in crate::controls::PAD {
            let srcs: Vec<String> = p.map.iter().filter(|(b, _)| *b == bit).map(|(_, s)| s.text()).collect();
            if !srcs.is_empty() {
                s += &format!("{name} = {}\n", srcs.join(", "));
            }
        }
        for (k, ax) in [("right_x", p.right_x), ("right_y", p.right_y)] {
            if let Some((a, inv)) = ax {
                s += &format!("{k} = a{a}{}\n", if inv { "~" } else { "" });
            }
        }
    }
    std::fs::write(path, s)?;
    PROFILES_GEN.fetch_add(1, Ordering::AcqRel);
    Ok(())
}

/// The profile to use: taught on this PC, else built in.
pub fn profile_for(vid: u16, pid: u16) -> Profile {
    ini_path().and_then(|p| load_taught(&p).remove(&(vid, pid))).unwrap_or_else(|| builtin(vid, pid))
}

// ---- Reading raw controllers --------------------------------------------------------------------

/// The first connected controller that isn't an Xbox-style one (those are read through XInput).
pub struct RawPad {
    ctl: windows::Gaming::Input::RawGameController,
    pub vid: u16,
    pub pid: u16,
    pub name: String,
    pub profile: Profile,
    profiles_gen: u32,
    counts: (usize, usize, usize),
}

impl RawPad {
    /// Look for one (a few milliseconds: call every couple of seconds at most).
    pub fn find() -> Option<RawPad> {
        use windows::Gaming::Input::{Gamepad, RawGameController};
        let list = RawGameController::RawGameControllers().ok()?;
        for ctl in list {
            // Xbox-style pads also appear here; XInput reads them (and their triggers) better.
            if Gamepad::FromGameController(&ctl).is_ok() {
                continue;
            }
            let (vid, pid) = (ctl.HardwareVendorId().ok()?, ctl.HardwareProductId().ok()?);
            let counts = (ctl.ButtonCount().ok()? as usize, ctl.SwitchCount().ok()? as usize, ctl.AxisCount().ok()? as usize);
            let name = ctl.DisplayName().map(|n| n.to_string()).unwrap_or_default();
            let profile = profile_for(vid, pid);
            set_style(profile.style);
            return Some(RawPad { ctl, vid, pid, name, profile, profiles_gen: PROFILES_GEN.load(Ordering::Acquire), counts });
        }
        None
    }

    /// The current reading, or `None` if the controller is gone.
    pub fn read(&mut self) -> Option<Raw> {
        use windows::Gaming::Input::GameControllerSwitchPosition as P;
        if self.profiles_gen != PROFILES_GEN.load(Ordering::Acquire) {
            self.profiles_gen = PROFILES_GEN.load(Ordering::Acquire);
            self.profile = profile_for(self.vid, self.pid);
            set_style(self.profile.style);
        }
        let (nb, ns, na) = self.counts;
        let mut buttons = vec![false; nb];
        let mut switches = vec![P::Center; ns];
        let mut axes = vec![0.5; na];
        self.ctl.GetCurrentReading(&mut buttons, &mut switches, &mut axes).ok()?;
        let hats = switches
            .iter()
            .map(|&p| match p {
                P::Up => 1,
                P::Down => 2,
                P::Left => 4,
                P::Right => 8,
                P::UpLeft => 1 | 4,
                P::UpRight => 1 | 8,
                P::DownLeft => 2 | 4,
                P::DownRight => 2 | 8,
                _ => 0,
            })
            .collect();
        Some(Raw { buttons, hats, axes })
    }

    /// A short description: name, model ID, profile.
    pub fn describe(&self) -> String {
        format!(
            "{} ({:04X}:{:04X}), {} profile{}",
            if self.name.is_empty() { &self.profile.name } else { &self.name },
            self.vid,
            self.pid,
            self.profile.name,
            if self.profile.taught { ", taught on this PC" } else { "" }
        )
    }
}

/// What changed between a resting reading and now: the input the player just used, if any.
pub fn first_change(rest: &Raw, now: &Raw) -> Option<Source> {
    for (i, (&a, &b)) in rest.buttons.iter().zip(&now.buttons).enumerate() {
        if b && !a {
            return Some(Source::Button(i as u8));
        }
    }
    for (i, (&a, &b)) in rest.hats.iter().zip(&now.hats).enumerate() {
        let new = b & !a;
        if let Some(d) = (0..4).find(|d| new & (1 << d) != 0) {
            return Some(Source::Hat(i as u8, d));
        }
    }
    for (i, (&a, &b)) in rest.axes.iter().zip(&now.axes).enumerate() {
        if (b - a).abs() > 0.4 {
            return Some(Source::Axis(i as u8, b > a));
        }
    }
    None
}

/// The steps of teaching a controller: (PAD bit or 0 for a right-stick axis, what to ask).
pub const TEACH: [(u32, &str); 22] = [
    (0x1000, "the bottom face button (A on Xbox, Cross on PlayStation, B on Switch)"),
    (0x2000, "the right face button (B / Circle / A)"),
    (0x4000, "the left face button (X / Square / Y)"),
    (0x8000, "the top face button (Y / Triangle / X)"),
    (0x0100, "the left shoulder button (LB / L1 / L)"),
    (0x0200, "the right shoulder button (RB / R1 / R)"),
    (1 << 16, "the left trigger (LT / L2 / ZL)"),
    (1 << 17, "the right trigger (RT / R2 / ZR)"),
    (0x0010, "the start button (Start / Options / +)"),
    (0x0020, "the select button (Back / Share or Create / −)"),
    (0x0040, "the left stick click"),
    (0x0080, "the right stick click"),
    (0x0001, "D-pad up"),
    (0x0002, "D-pad down"),
    (0x0004, "D-pad left"),
    (0x0008, "D-pad right"),
    (1 << 18, "the left stick: push it up"),
    (1 << 19, "the left stick: push it down"),
    (1 << 20, "the left stick: push it left"),
    (1 << 21, "the left stick: push it right"),
    (0, "the right stick: push it right"),
    (0, "the right stick: push it down"),
];

/// Build a profile from what was taught (`None` = skipped), keeping the old name and style.
pub fn taught_profile(base: &Profile, learned: &[Option<Source>]) -> Profile {
    let mut p = Profile { name: base.name.clone(), style: base.style, map: Vec::new(), right_x: None, right_y: None, taught: true };
    for (i, (bit, _)) in TEACH.iter().enumerate() {
        let Some(Some(src)) = learned.get(i) else { continue };
        match (i, src) {
            (20, Source::Axis(a, up)) => p.right_x = Some((*a, !up)),
            (21, Source::Axis(a, up)) => p.right_y = Some((*a, !up)),
            (20 | 21, _) => {}
            _ => p.map.push((*bit, *src)),
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_round_trip() {
        for s in [Source::Button(12), Source::Hat(0, 3), Source::Axis(5, true), Source::Axis(1, false)] {
            assert_eq!(Source::parse(&s.text()), Some(s));
        }
    }

    #[test]
    fn dualshock_profile_reads_by_position() {
        let p = builtin(0x054C, 0x09CC);
        let mut r = Raw { buttons: vec![false; 14], hats: vec![0], axes: vec![0.5; 6] };
        r.buttons[1] = true; // Cross
        r.hats[0] = 1 | 8; // up-right
        r.axes[0] = 0.95; // left stick right
        r.axes[5] = 0.0; // right stick up
        let (bits, stick) = p.apply(&r);
        assert_eq!(bits, 0x1000 | 0x0001 | 0x0008 | 1 << 21);
        assert!(stick.1 < -0.9 && stick.0 == 0.0);
    }

    #[test]
    fn taught_profile_and_ini_round_trip() {
        let base = builtin(0x1234, 0x5678);
        let mut learned = vec![None; TEACH.len()];
        learned[0] = Some(Source::Button(3));
        learned[12] = Some(Source::Hat(0, 0));
        learned[20] = Some(Source::Axis(4, true));
        let p = taught_profile(&base, &learned);
        assert_eq!(p.map, vec![(0x1000, Source::Button(3)), (0x0001, Source::Hat(0, 0))]);
        assert_eq!(p.right_x, Some((4, false)));
        let dir = std::env::temp_dir().join(format!("nds-recomp-pads-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("controllers.ini");
        let text = "[1234:5678]\nname = Test\nstyle = playstation\nA = b3\nDPadUp = h0up\nright_x = a4\nright_y = a1~\n";
        std::fs::write(&path, text).unwrap();
        let back = load_taught(&path).remove(&(0x1234, 0x5678)).unwrap();
        assert_eq!((back.name.as_str(), back.style), ("Test", Style::PlayStation));
        assert_eq!(back.map, p.map);
        assert_eq!((back.right_x, back.right_y), (Some((4, false)), Some((1, true))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_parse_survives_non_ascii() {
        assert!(matches!(Source::parse("a4+"), Some(Source::Axis(4, true))));
        assert!(matches!(Source::parse("a4-"), Some(Source::Axis(4, false))));
        // A typographic minus (multi-byte) must parse as unknown, not panic mid-character.
        assert!(Source::parse("a4−").is_none());
        assert!(Source::parse("a−").is_none());
        assert!(Source::parse("é").is_none());
    }
}
