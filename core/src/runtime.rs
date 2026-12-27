//! The core of running the game: the table of recompiled functions and the check that a
//! function's code in memory still matches what was translated, boot state, and the run loop.
//! (The app's `runtime` re-exports all of this and adds options, reports and `game_main`.)

use crate::analyse::arm9_segments;
use crate::bus::{Bus, TICKS_PER_FRAME};
use crate::cpu::{Cpu, MODE_SYS, TOP_RETURN};
use crate::rom::{Rom, crc16};
use std::collections::HashMap;

/// Segment names of the ARM7's (sound processor's) code start with this: the two CPUs'
/// functions are kept apart by it (see the app's `arm7code`).
pub const ARM7_PREFIX: &str = "a7_";

/// One recompiled function, as the generated code lists it.
pub struct FnDef {
    pub addr: u32,
    pub thumb: bool,
    /// Segment the code was translated from (`arm9`, `itcm`, `ov003`, …).
    pub seg: &'static str,
    /// Bytes `start..end` must match the translated bytes for the function to be used.
    pub start: u32,
    pub end: u32,
    /// Addresses the function can be entered at: its entry and every block start.
    pub labels: &'static [u32],
    pub f: fn(&mut Cpu),
}

/// The function tables of a generated game, one per segment crate.
pub type Tables = &'static [&'static [FnDef]];
/// Recorded code a generated game was built with (not in the ROM): (segment, base, bytes).
pub type Extras = &'static [(&'static str, u32, &'static [u8])];

/// Bytes of address space the ARM7's WRAM slot table covers (0x037F8000 & 0x1FFFF = 0x18000,
/// 0x03800000-0x0380FFFF = 0x0-0xFFFF: no overlap).
const WRAM_SLOTS: usize = 0x2_0000;

pub struct Runtime {
    funcs: Vec<&'static FnDef>,
    /// Entry points by address: `slot[(addr & mask) / 2]` is 1 + an index into `cands`.
    slot_main: Vec<u32>,
    slot_itcm: Vec<u32>,
    /// ARM7 only: its WRAM (0x037F8000-0x0380FFFF, indexed by the low 17 bits).
    slot_wram: Vec<u32>,
    cands: Vec<Vec<u32>>,
    expected: Vec<Box<[u8]>>,
    /// Per function: page-write total when last checked (+1; 0 = never), and the result.
    cache: Vec<(u64, bool)>,
    pub enabled: bool,
    pub checks: u64,
    pub mismatches: u64,
}

impl Runtime {
    pub fn empty() -> Runtime {
        Runtime { funcs: Vec::new(), slot_main: Vec::new(), slot_itcm: Vec::new(), slot_wram: Vec::new(), cands: Vec::new(), expected: Vec::new(), cache: Vec::new(), enabled: false, checks: 0, mismatches: 0 }
    }

    /// The functions for one CPU: the ARM9's (`arm7` false) or the ARM7's (segments named
    /// `a7_…`, see `arm7code`). The ARM7's start disabled: the player chooses them.
    pub fn new(tables: Tables, extras: Extras, rom: &Rom, arm7: bool) -> Runtime {
        let funcs: Vec<&'static FnDef> = tables.iter().flat_map(|t| t.iter()).filter(|f| f.seg.starts_with(ARM7_PREFIX) == arm7).collect();
        let segs = arm9_segments(rom);
        let mut map: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut slot_main = vec![0u32; crate::bus::MAIN_SIZE / 2];
        let mut slot_itcm = if arm7 { Vec::new() } else { vec![0u32; crate::bus::ITCM_SIZE / 2] };
        let mut slot_wram = if arm7 { vec![0u32; WRAM_SLOTS / 2] } else { Vec::new() };
        let mut expected = Vec::with_capacity(funcs.len());
        for (i, f) in funcs.iter().enumerate() {
            for &l in f.labels {
                map.entry(l | u32::from(f.thumb)).or_default().push(i as u32);
            }
            let range = |base: u32, data: &[u8]| data.get((f.start - base) as usize..(f.end - base) as usize).map(|b| b.to_vec().into_boxed_slice());
            let bytes = segs
                .iter()
                .find(|s| s.name == f.seg)
                .and_then(|s| range(s.base, &s.data))
                .or_else(|| extras.iter().find(|x| x.0 == f.seg).and_then(|x| range(x.1, x.2)))
                .unwrap_or_default();
            expected.push(bytes);
        }
        let n = funcs.len();
        let mut cands = Vec::new();
        for (addr, list) in map {
            let table = match addr >> 24 {
                0x02 => &mut slot_main,
                0x00 | 0x01 if !arm7 => &mut slot_itcm,
                0x03 if arm7 => &mut slot_wram,
                _ => continue,
            };
            let i = ((addr as usize) & (table.len() * 2 - 1)) / 2;
            // Both states rarely share an address; if they do, keep both lists' entries.
            if table[i] == 0 {
                cands.push(list);
                table[i] = cands.len() as u32;
            } else {
                cands[table[i] as usize - 1].extend(list);
            }
        }
        Runtime { funcs, slot_main, slot_itcm, slot_wram, cands, expected, cache: vec![(0, false); n], enabled: n > 0 && !arm7, checks: 0, mismatches: 0 }
    }

    pub fn function_count(&self) -> usize {
        self.funcs.len()
    }

    /// The recompiled function whose code holds `pc` (entry address, segment), for reports.
    pub fn function_at(&self, pc: u32) -> Option<(u32, &'static str)> {
        self.funcs.iter().find(|f| f.start <= pc && pc < f.end).map(|f| (f.addr, f.seg))
    }
}

fn page_total(bus: &Bus, start: u32, end: u32) -> u64 {
    let mut total = 0u64;
    let mut a = start & !((1 << crate::bus::PAGE_SHIFT) - 1);
    while a < end {
        total += u64::from(bus.code_gen(a));
        a += 1 << crate::bus::PAGE_SHIFT;
    }
    total
}

/// The recompiled function to run at the current PC, if one matches what is in memory.
pub fn lookup(cpu: &mut Cpu) -> Option<fn(&mut Cpu)> {
    if !cpu.rt.enabled {
        return None;
    }
    let pc = cpu.pc;
    let rt = &mut cpu.rt;
    let table = match pc >> 24 {
        0x02 => &rt.slot_main,
        0x00 | 0x01 => &rt.slot_itcm,
        0x03 => &rt.slot_wram,
        _ => return None,
    };
    if table.is_empty() {
        return None;
    }
    let slot = table[((pc as usize) & (table.len() * 2 - 1)) / 2];
    if slot == 0 {
        return None;
    }
    for &i in &rt.cands[slot as usize - 1] {
        let i = i as usize;
        let def = rt.funcs[i];
        if def.thumb != cpu.t {
            continue;
        }
        let mut total = page_total(&cpu.bus, def.start, def.end) + 1;
        if def.start >> 24 == 0x03 {
            // ARM7 WRAM: which bytes these addresses name depends on the WRAM mapping
            // (WRAMCNT, the ARM9's 0x04000247, read exactly as `arm7::wram_at` reads it),
            // so a check cached under one mapping must not be trusted under another.
            total += u64::from(cpu.bus.other_io()[0x247] & 3) << 62;
        }
        if rt.cache[i].0 != total {
            rt.checks += 1;
            let len = (def.end - def.start) as usize;
            let ok = !rt.expected[i].is_empty() && cpu.bus.code_slice(def.start, len) == Some(&rt.expected[i][..]);
            if !ok {
                rt.mismatches += 1;
            }
            rt.cache[i] = (total, ok);
        }
        if rt.cache[i].1 {
            return Some(def.f);
        }
    }
    None
}

/// 64-bit FNV-1a, for ROM identity and state comparisons.
pub fn fnv(data: &[u8], mut h: u64) -> u64 {
    for &b in data {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01B3);
    }
    h
}
pub const FNV_START: u64 = 0xCBF2_9CE4_8422_2325;

/// Set up memory and registers as the DS firmware leaves them when it starts a cartridge,
/// with the high-level ARM7 stand-in.
pub fn boot(rom_bytes: Vec<u8>, funcs: Tables) -> Result<Cpu, String> {
    boot_with(rom_bytes, funcs, &[], false)
}

/// As [`boot`], choosing whether the ARM7 runs its real code (`real7`) or the stand-in.
pub fn boot_with(rom_bytes: Vec<u8>, funcs: Tables, extras: Extras, real7: bool) -> Result<Cpu, String> {
    let rom = Rom::parse(&rom_bytes).map_err(|e| e.to_string())?;
    let rt = Runtime::new(funcs, extras, &rom, false);
    let mut bus = Bus::new(rom_bytes);
    let main_put = |bus: &mut Bus, addr: u32, data: &[u8]| {
        let o = (addr as usize) & (crate::bus::MAIN_SIZE - 1);
        let n = data.len().min(crate::bus::MAIN_SIZE - o);
        bus.main[o..o + n].copy_from_slice(&data[..n]);
    };
    // The firmware copies both binaries as they are in the ROM (the ARM9's start-up code
    // decompresses itself) and the header to the top of main RAM.
    for b in [&rom.arm9, &rom.arm7] {
        if b.ram_addr >> 24 == 0x02 {
            let raw = bus.rom[b.rom_offset as usize..(b.rom_offset + b.rom_size) as usize].to_vec();
            main_put(&mut bus, b.ram_addr, &raw);
        }
    }
    let header = bus.rom[..0x170].to_vec();
    main_put(&mut bus, 0x027F_FE00, &header);
    let hcrc = crc16(&header[..0x15E]);
    let scrc = u16::from_le_bytes([header[0x6C], header[0x6D]]);
    for base in [0x027F_F800u32, 0x027F_FC00] {
        let mut info = Vec::new();
        info.extend(bus.chip_id.to_le_bytes());
        info.extend(bus.chip_id.to_le_bytes());
        info.extend(hcrc.to_le_bytes());
        info.extend(scrc.to_le_bytes());
        main_put(&mut bus, base, &info);
    }
    main_put(&mut bus, 0x027F_FC10, &0x5835u16.to_le_bytes());
    main_put(&mut bus, 0x027F_FC40, &1u16.to_le_bytes()); // started from a cartridge
    main_put(&mut bus, 0x027F_FC80, &user_settings());
    bus.set_io32(0x0400_0300, 1); // POSTFLG: past the boot sequence
    bus.set_io32(0x0400_0204, 0x0000_6000);
    bus.set_io16(0x0400_0247, 3);

    bus.real7 = real7;
    let mut cpu = Cpu::new(bus, rt);
    cpu.set_cpsr(0xC0 | MODE_SYS);
    cpu.r[13] = 0x0300_2F7C;
    cpu.pc = rom.arm9.entry;
    cpu.r[12] = rom.arm9.entry;
    cpu.r[14] = TOP_RETURN;
    if real7 {
        // The ARM7 starts at its own entry point; its side of the bus starts parked.
        cpu.bus.other_io_mut()[0x300] = 1; // POSTFLG
        let mut a7 = Cpu::new(Bus::new(Vec::new()), Runtime::new(funcs, extras, &rom, true));
        a7.is_arm7 = true;
        a7.tick = 2;
        a7.set_cpsr(0xC0 | MODE_SYS);
        a7.r[13] = 0x0380_FD80;
        a7.pc = rom.arm7.entry;
        a7.r[12] = rom.arm7.entry;
        a7.r[14] = TOP_RETURN;
        cpu.arm7 = Some(Box::new(a7));
    }
    Ok(cpu)
}

/// Firmware user settings: English, a nickname, and a standard touch-screen calibration.
pub fn user_settings() -> Vec<u8> {
    let mut s = vec![0u8; 0x70];
    s[0] = 5; // version
    s[2] = 0; // favourite colour
    s[3] = 1; // birthday month
    s[4] = 1; // birthday day
    for (i, ch) in "Player".encode_utf16().enumerate() {
        s[6 + 2 * i..8 + 2 * i].copy_from_slice(&ch.to_le_bytes());
    }
    s[0x1A] = 6; // nickname length
    let cal: [(usize, u16); 4] = [(0x58, 0x02DF), (0x5A, 0x032C), (0x5E, 0x0D3B), (0x60, 0x0CE7)];
    for (o, v) in cal {
        s[o..o + 2].copy_from_slice(&v.to_le_bytes());
    }
    s[0x5C] = 0x20;
    s[0x5D] = 0x20;
    s[0x62] = 0xE0;
    s[0x63] = 0xA0;
    s[0x64] = 0x01; // language: English
    s[0x65] = 0x00;
    s
}

/// Hash of the machine state that execution changes: registers and every RAM.
pub fn state_hash(cpu: &Cpu) -> u64 {
    let mut h = FNV_START;
    for r in &cpu.r[..16] {
        h = fnv(&r.to_le_bytes(), h);
    }
    h = fnv(&cpu.pc.to_le_bytes(), h);
    h = fnv(&cpu.cpsr().to_le_bytes(), h);
    for m in [&cpu.bus.main, &cpu.bus.itcm, &cpu.bus.dtcm, &cpu.bus.wram, &cpu.bus.pal, &cpu.bus.oam] {
        h = fnv(m, h);
    }
    for bank in cpu.bus.gpu.banks() {
        h = fnv(bank, h);
    }
    if let Some(a7) = &cpu.arm7 {
        for r in &a7.r[..16] {
            h = fnv(&r.to_le_bytes(), h);
        }
        h = fnv(&a7.pc.to_le_bytes(), h);
        h = fnv(&cpu.bus.hw7.wram, h);
    }
    h
}

/// How far the ARM9 runs before the ARM7 catches up (when the real ARM7 runs).
pub const SLICE: u64 = 512;

/// Run until the tick `limit` (or a stop). Can be called again with a later limit: execution
/// carries on exactly where it paused. The real ARM7, if any, is brought up to the ARM9's time
/// from the ARM9's own event checks (see `Cpu::sync_arm7`), and once more at the end.
pub fn run_until(cpu: &mut Cpu, limit: u64) {
    run_one(cpu, limit);
    if cpu.arm7.is_some() && !cpu.stopping {
        cpu.sync_arm7();
    }
}

/// One frame as the window runs it (see `window::emulate`): up to the start of line 192 of
/// `frame`, where the DS has finished drawing the picture and the game reads the buttons, then
/// that line starts. Replays use exactly this, so they repeat a played session to the tick.
pub fn run_window_frame(cpu: &mut Cpu, frame: u64) {
    use crate::bus::{LINES, TICKS_PER_LINE};
    run_until(cpu, frame * TICKS_PER_FRAME - (LINES - 192) * TICKS_PER_LINE);
    cpu.bus.advance();
}

/// Run this CPU (not the other) until the tick `limit`.
pub fn run_one(cpu: &mut Cpu, limit: u64) {
    cpu.limit = limit;
    cpu.quiet_until = 0;
    cpu.paused = false;
    // The outermost loop: after a thread switch unwinds every call, carry on from the new PC.
    while !cpu.stopping && !cpu.paused {
        cpu.unwind = false;
        cpu.call(TOP_RETURN);
    }
    cpu.unwind = false;
}

