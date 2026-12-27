//! The DS as the two CPUs see it: memory map, I/O registers, DMA, timers, the maths unit, the
//! cartridge port and the link between the CPUs.
//!
//! The ARM7 is either a high-level stand-in ([`crate::hle`]) or runs its real code (see
//! [`crate::arm7`]). In the second case the bus serves both CPUs in turn: what each CPU has
//! of its own (I/O registers, timers, DMA, clock) is a [`Side`]; the running CPU's side is in
//! the bus's own fields and the other is parked, and [`Bus::switch_side`] swaps them.
//!
//! Time is counted in "ticks": one per instruction executed, at roughly the 33 MHz bus clock.
//! It is deterministic, so the interpreter and recompiled code see identical timing.

use crate::hle::Arm7;
use std::collections::BTreeMap;

pub const MAIN_SIZE: usize = 4 * 1024 * 1024;
pub const ITCM_SIZE: usize = 32 * 1024;
pub const DTCM_SIZE: usize = 16 * 1024;
/// Code-change tracking granularity.
pub const PAGE_SHIFT: u32 = 10;
pub const TICKS_PER_LINE: u64 = 2130;
pub const LINES: u64 = 263;
pub const TICKS_PER_FRAME: u64 = TICKS_PER_LINE * LINES;

pub mod irq {
    pub const VBLANK: u32 = 1 << 0;
    pub const HBLANK: u32 = 1 << 1;
    pub const VCOUNT: u32 = 1 << 2;
    pub const TIMER0: u32 = 1 << 3;
    pub const DMA0: u32 = 1 << 8;
    pub const IPC_SYNC: u32 = 1 << 16;
    pub const FIFO_SEND_EMPTY: u32 = 1 << 17;
    pub const FIFO_RECV: u32 = 1 << 18;
    pub const CARD_DONE: u32 = 1 << 19;
}

#[derive(Default, Clone, Copy)]
struct Dma {
    src: u32,
    dst: u32,
}

#[derive(Default, Clone, Copy)]
struct Timer {
    reload: u16,
    ctrl: u16,
    /// The counter held `base_value` when the input clock stood at `base_source`, having
    /// overflowed `base_overflows` times since the timer started.
    base_source: u64,
    base_value: u32,
    base_overflows: u64,
    /// Overflows already turned into interrupt requests.
    raised: u64,
    /// Value and overflow total while stopped.
    frozen: (u16, u64),
}

#[derive(Default)]
struct Card {
    addr: u32,
    words_left: u32,
    command: u8,
}

/// What each CPU has of its own on the bus.
pub struct Side {
    io: Vec<u8>,
    dma: [Dma; 4],
    timers: [Timer; 4],
    now: u64,
    dtcm_enabled: bool,
}

impl Side {
    fn new() -> Side {
        Side { io: vec![0; 0x2000], dma: Default::default(), timers: Default::default(), now: 0, dtcm_enabled: false }
    }
}

/// The two-way link between the CPUs: the 4-bit sync values and a 16-word queue each way.
/// Index 0 is the ARM9's side, 1 the ARM7's.
#[derive(Default)]
pub struct Ipc {
    sync_out: [u8; 2],
    /// Messages sent by each side, waiting for the other.
    fifo: [std::collections::VecDeque<u32>; 2],
    last: [u32; 2],
}

pub struct Bus {
    pub main: Vec<u8>,
    pub itcm: Vec<u8>,
    pub dtcm: Vec<u8>,
    pub dtcm_base: u32,
    pub dtcm_enabled: bool,
    pub wram: Vec<u8>,
    pub io: Vec<u8>,
    pub pal: Vec<u8>,
    pub gpu: crate::gpu::Gpu,
    pub oam: Vec<u8>,
    /// Write counters per code page, for noticing code that changes (see `runtime`).
    pub main_gen: Vec<u32>,
    pub itcm_gen: Vec<u32>,
    /// The same for the shared WRAM and the ARM7's own WRAM (the ARM7's code runs there).
    pub wram_gen: Vec<u32>,
    pub wram7_gen: Vec<u32>,
    pub rom: Vec<u8>,
    pub chip_id: u32,
    pub now: u64,
    pub frame: u64,
    next_line: u64,
    line: u64,
    dma: [Dma; 4],
    timers: [Timer; 4],
    card: Card,
    pub arm7: Arm7,
    /// Buttons held, active low like KEYINPUT: bits 0-9 A, B, Select, Start, Right, Left, Up,
    /// Down, R, L; bits 10-11 X, Y (which the ARM9 only sees through the ARM7).
    pub keys: u16,
    /// Writes to the 3D engine's registers and command ports (it isn't emulated yet).
    pub gx_writes: u64,
    /// Reads of I/O addresses, for finding what the game waits on.
    pub io_reads: BTreeMap<u32, u64>,
    pub unhandled: BTreeMap<String, u64>,
    /// The real ARM7 runs (instead of the stand-in), and which CPU the bus is serving now.
    pub real7: bool,
    pub cpu7: bool,
    /// V-blank began while the ARM7 was parked: its V-blank DMA starts when it next advances.
    vblank7: bool,
    parked: Side,
    pub ipc: Ipc,
    /// The ARM7's own hardware: its WRAM, SPI devices, clock chip, save chip, sound.
    pub hw7: crate::arm7::Hw7,
    /// The ARM7 wrote HALTCNT: the CPU halts after the store.
    pub halt_request: bool,
    /// An interrupt was requested on the CPU that isn't running (see `Cpu::sync_arm7`).
    pub wake_other: bool,
    /// Something may have made an interrupt pending (a flag raised, an interrupt register or
    /// timer written, the CPU switched): the next event check must look (see `Cpu::events`).
    pub poke: bool,
}

fn rd32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

impl Bus {
    pub fn new(rom: Vec<u8>) -> Bus {
        Bus {
            main: vec![0; MAIN_SIZE],
            itcm: vec![0; ITCM_SIZE],
            dtcm: vec![0; DTCM_SIZE],
            dtcm_base: 0,
            dtcm_enabled: false,
            wram: vec![0; 32 * 1024],
            io: vec![0; 0x2000],
            pal: vec![0; 2048],
            gpu: crate::gpu::Gpu::default(),
            oam: vec![0; 2048],
            main_gen: vec![0; MAIN_SIZE >> PAGE_SHIFT],
            itcm_gen: vec![0; ITCM_SIZE >> PAGE_SHIFT],
            wram_gen: vec![0; (32 * 1024) >> PAGE_SHIFT],
            wram7_gen: vec![0; crate::arm7::WRAM7_SIZE >> PAGE_SHIFT],
            rom,
            chip_id: 0x0000_7FC2,
            now: 0,
            frame: 0,
            next_line: TICKS_PER_LINE,
            line: 0,
            dma: Default::default(),
            timers: Default::default(),
            card: Card::default(),
            arm7: Arm7::default(),
            keys: 0x0FFF,
            gx_writes: 0,
            io_reads: BTreeMap::new(),
            unhandled: BTreeMap::new(),
            real7: false,
            cpu7: false,
            vblank7: false,
            parked: Side::new(),
            ipc: Ipc::default(),
            hw7: crate::arm7::Hw7::default(),
            halt_request: false,
            wake_other: false,
            poke: true,
        }
    }

    /// Serve the other CPU: swap the running side's registers, timers, DMA and clock with the
    /// parked ones.
    pub fn switch_side(&mut self) {
        let p = &mut self.parked;
        std::mem::swap(&mut self.io, &mut p.io);
        std::mem::swap(&mut self.dma, &mut p.dma);
        std::mem::swap(&mut self.timers, &mut p.timers);
        std::mem::swap(&mut self.now, &mut p.now);
        std::mem::swap(&mut self.dtcm_enabled, &mut p.dtcm_enabled);
        self.cpu7 = !self.cpu7;
        self.poke = true;
    }

    /// The parked side's clock (the other CPU's).
    pub fn other_now(&self) -> u64 {
        self.parked.now
    }

    /// The parked side's I/O registers.
    pub fn other_io(&self) -> &[u8] {
        &self.parked.io
    }

    pub fn other_io_mut(&mut self) -> &mut [u8] {
        &mut self.parked.io
    }

    /// Request an interrupt on the CPU that isn't running.
    pub fn raise_other(&mut self, bits: u32) {
        let o = 0x214;
        let f = rd32(&self.parked.io, o) | bits;
        self.parked.io[o..o + 4].copy_from_slice(&f.to_le_bytes());
        // The other CPU may be asleep waiting for exactly this: let it run soon.
        self.wake_other = true;
        self.poke = true;
    }

    /// When this side's next timer interrupt is due (none: `u64::MAX`).
    pub fn next_timer_event(&self) -> u64 {
        let mut next = u64::MAX;
        for (n, t) in self.timers.iter().enumerate() {
            if t.ctrl & 0x80 == 0 || t.ctrl & 4 != 0 || t.ctrl & 0x40 == 0 {
                continue;
            }
            let (value, _) = self.timer_state(n);
            let source = self.now / Self::prescale(t.ctrl) + (0x1_0000 - u64::from(value));
            next = next.min(source * Self::prescale(t.ctrl));
        }
        next
    }

    pub fn note(&mut self, what: String) {
        *self.unhandled.entry(what).or_default() += 1;
    }

    #[inline(always)]
    fn in_dtcm(&self, a: u32) -> bool {
        self.dtcm_enabled && a.wrapping_sub(self.dtcm_base) < DTCM_SIZE as u32
    }

    /// Plain memory behind an address: (region, offset, which page counter to bump on write).
    #[inline]
    fn region(&mut self, a: u32) -> Option<(&mut [u8], usize, u8)> {
        if self.in_dtcm(a) {
            let o = (a - self.dtcm_base) as usize;
            return Some((&mut self.dtcm, o, 0));
        }
        match a >> 24 {
            0x00 | 0x01 => Some((&mut self.itcm, (a as usize) & (ITCM_SIZE - 1), 2)),
            0x02 => Some((&mut self.main, (a as usize) & (MAIN_SIZE - 1), 1)),
            0x03 if self.real7 => match self.io[0x247] & 3 {
                0 => Some((&mut self.wram, (a as usize) & 0x7FFF, 3)),
                1 => Some((&mut self.wram, 0x4000 + ((a as usize) & 0x3FFF), 3)),
                2 => Some((&mut self.wram, (a as usize) & 0x3FFF, 3)),
                _ => None, // all of it belongs to the ARM7
            },
            0x03 => Some((&mut self.wram, (a as usize) & 0x7FFF, 3)),
            0x05 => Some((&mut self.pal, (a as usize) & 0x7FF, 0)),
            0x07 => Some((&mut self.oam, (a as usize) & 0x7FF, 0)),
            _ => None,
        }
    }

    /// The bytes at `addr..addr+len` if they are in main RAM or ITCM (ARM9), or main RAM or
    /// WRAM as the ARM7 sees it (ARM7 running).
    pub fn code_slice(&self, addr: u32, len: usize) -> Option<&[u8]> {
        match addr >> 24 {
            0x03 if self.cpu7 => {
                let (own, o) = crate::arm7::wram_at(self, addr);
                if own { self.hw7.wram.get(o..o + len) } else { self.wram.get(o..o + len) }
            }
            0x00 | 0x01 => {
                let o = addr as usize & (ITCM_SIZE - 1);
                self.itcm.get(o..o + len)
            }
            0x02 => {
                let o = addr as usize & (MAIN_SIZE - 1);
                self.main.get(o..o + len)
            }
            _ => None,
        }
    }

    pub fn code_gen(&self, addr: u32) -> u32 {
        match addr >> 24 {
            0x03 if self.cpu7 => {
                let (own, o) = crate::arm7::wram_at(self, addr);
                if own { self.wram7_gen[o >> PAGE_SHIFT] } else { self.wram_gen[o >> PAGE_SHIFT] }
            }
            0x00 | 0x01 => self.itcm_gen[(addr as usize & (ITCM_SIZE - 1)) >> PAGE_SHIFT],
            0x02 => self.main_gen[(addr as usize & (MAIN_SIZE - 1)) >> PAGE_SHIFT],
            _ => 0,
        }
    }

    /// Count a write at offset `o` of the buffer `region` returned (`which`).
    #[inline]
    fn bump(&mut self, which: u8, o: usize) {
        match which {
            1 => self.main_gen[(o & (MAIN_SIZE - 1)) >> PAGE_SHIFT] += 1,
            2 => self.itcm_gen[(o & (ITCM_SIZE - 1)) >> PAGE_SHIFT] += 1,
            3 => self.wram_gen[(o & 0x7FFF) >> PAGE_SHIFT] += 1,
            _ => {}
        }
    }

    /// Main RAM is most of what the game touches: read it directly.
    #[inline(always)]
    pub fn read32(&mut self, a: u32) -> u32 {
        if a >> 24 == 0x02 && !self.in_dtcm(a) {
            let o = (a as usize) & (MAIN_SIZE - 1) & !3;
            let mut b = [0u8; 4];
            b.copy_from_slice(&self.main[o..o + 4]);
            return u32::from_le_bytes(b);
        }
        self.read32_slow(a)
    }

    #[inline(never)]
    fn read32_slow(&mut self, a: u32) -> u32 {
        if self.cpu7 {
            return crate::arm7::read(self, a, 4);
        }
        let a = a & !3;
        if let Some((m, o, _)) = self.region(a) {
            return rd32(m, o);
        }
        if a >> 24 == 0x04 {
            return self.io_read32(a);
        }
        if a >> 24 == 0x06 {
            return self.gpu.read32(a);
        }
        if a >> 24 == 0x08 || a >> 24 == 0x09 || a >> 24 == 0x0A {
            return 0xFFFF_FFFF; // empty GBA slot
        }
        0
    }

    /// Main RAM is most of what the game touches: read it directly.
    #[inline(always)]
    pub fn read16(&mut self, a: u32) -> u16 {
        if a >> 24 == 0x02 && !self.in_dtcm(a) {
            let o = (a as usize) & (MAIN_SIZE - 1) & !1;
            let mut b = [0u8; 2];
            b.copy_from_slice(&self.main[o..o + 2]);
            return u16::from_le_bytes(b);
        }
        self.read16_slow(a)
    }

    #[inline(never)]
    fn read16_slow(&mut self, a: u32) -> u16 {
        if self.cpu7 {
            return crate::arm7::read(self, a, 2) as u16;
        }
        let a = a & !1;
        if let Some((m, o, _)) = self.region(a) {
            return u16::from_le_bytes([m[o], m[o + 1]]);
        }
        if a >> 24 == 0x04 {
            return (self.io_read32(a & !3) >> ((a & 2) * 8)) as u16;
        }
        if a >> 24 == 0x06 {
            return self.gpu.read16(a);
        }
        if (0x08..=0x0A).contains(&(a >> 24)) {
            return 0xFFFF;
        }
        0
    }

    /// Main RAM is most of what the game touches: read it directly.
    #[inline(always)]
    pub fn read8(&mut self, a: u32) -> u8 {
        if a >> 24 == 0x02 && !self.in_dtcm(a) {
            return self.main[(a as usize) & (MAIN_SIZE - 1)];
        }
        self.read8_slow(a)
    }

    #[inline(never)]
    fn read8_slow(&mut self, a: u32) -> u8 {
        if self.cpu7 {
            return crate::arm7::read(self, a, 1) as u8;
        }
        if let Some((m, o, _)) = self.region(a) {
            return m[o];
        }
        if a >> 24 == 0x04 {
            return (self.io_read32(a & !3) >> ((a & 3) * 8)) as u8;
        }
        if a >> 24 == 0x06 {
            return self.gpu.read8(a);
        }
        if (0x08..=0x0A).contains(&(a >> 24)) {
            return 0xFF;
        }
        0
    }

    #[inline(always)]
    pub fn write32(&mut self, a: u32, v: u32) {
        if a >> 24 == 0x02 && !self.in_dtcm(a) {
            let o = (a as usize) & (MAIN_SIZE - 1) & !3;
            self.main[o..o + 4].copy_from_slice(&v.to_le_bytes());
            self.main_gen[o >> PAGE_SHIFT] += 1;
            return;
        }
        self.write32_slow(a, v)
    }

    #[inline(never)]
    fn write32_slow(&mut self, a: u32, v: u32) {
        if self.cpu7 {
            crate::arm7::write(self, a, v, 4);
            return;
        }
        let a = a & !3;
        if let Some((m, o, which)) = self.region(a) {
            m[o..o + 4].copy_from_slice(&v.to_le_bytes());
            self.bump(which, o);
        } else if a >> 24 == 0x04 {
            self.io_write(a, v, 4);
        } else if a >> 24 == 0x06 {
            for (i, b) in v.to_le_bytes().into_iter().enumerate() {
                self.gpu.write8(a + i as u32, b);
            }
        }
    }

    #[inline(always)]
    pub fn write16(&mut self, a: u32, v: u16) {
        if a >> 24 == 0x02 && !self.in_dtcm(a) {
            let o = (a as usize) & (MAIN_SIZE - 1) & !1;
            self.main[o..o + 2].copy_from_slice(&v.to_le_bytes());
            self.main_gen[o >> PAGE_SHIFT] += 1;
            return;
        }
        self.write16_slow(a, v)
    }

    #[inline(never)]
    fn write16_slow(&mut self, a: u32, v: u16) {
        if self.cpu7 {
            crate::arm7::write(self, a, u32::from(v), 2);
            return;
        }
        let a = a & !1;
        if let Some((m, o, which)) = self.region(a) {
            m[o..o + 2].copy_from_slice(&v.to_le_bytes());
            self.bump(which, o);
        } else if a >> 24 == 0x04 {
            self.io_write(a, u32::from(v), 2);
        } else if a >> 24 == 0x06 {
            self.gpu.write8(a, v as u8);
            self.gpu.write8(a + 1, (v >> 8) as u8);
        }
    }

    #[inline(always)]
    pub fn write8(&mut self, a: u32, v: u8) {
        if a >> 24 == 0x02 && !self.in_dtcm(a) {
            let o = (a as usize) & (MAIN_SIZE - 1);
            self.main[o] = v;
            self.main_gen[o >> PAGE_SHIFT] += 1;
            return;
        }
        self.write8_slow(a, v)
    }

    #[inline(never)]
    fn write8_slow(&mut self, a: u32, v: u8) {
        if self.cpu7 {
            crate::arm7::write(self, a, u32::from(v), 1);
            return;
        }
        if let Some((m, o, which)) = self.region(a) {
            m[o] = v;
            self.bump(which, o);
        } else if a >> 24 == 0x04 {
            self.io_write(a, u32::from(v), 1);
        } else if a >> 24 == 0x06 {
            self.gpu.write8(a, v);
        }
    }

    // ---- I/O -------------------------------------------------------------------------------

    pub fn io16(&self, reg: u32) -> u16 {
        let o = (reg & 0x1FFF) as usize;
        u16::from_le_bytes([self.io[o], self.io[o + 1]])
    }

    pub fn io32(&self, reg: u32) -> u32 {
        rd32(&self.io, (reg & 0x1FFF) as usize)
    }

    pub fn set_io32(&mut self, reg: u32, v: u32) {
        let o = (reg & 0x1FFF) as usize;
        self.io[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }

    pub fn set_io16(&mut self, reg: u32, v: u16) {
        let o = (reg & 0x1FFF) as usize;
        self.io[o..o + 2].copy_from_slice(&v.to_le_bytes());
    }

    pub fn raise(&mut self, bits: u32) {
        self.poke = true;
        let f = self.io32(0x0400_0214) | bits;
        self.set_io32(0x0400_0214, f);
    }

    pub fn irq_lines(&self) -> u32 {
        self.io32(0x0400_0210) & self.io32(0x0400_0214)
    }

    pub(crate) fn io_read32(&mut self, a: u32) -> u32 {
        *self.io_reads.entry(a).or_default() += 1;
        if self.cpu7
            && let Some(v) = crate::arm7::io_read(self, a)
        {
            return v;
        }
        match a {
            0x0400_0004 => {
                let stat = u32::from(self.io16(a)) & 0xFFB8;
                // The ARM7's clock can trail the ARM9's, which owns the line counter, so
                // "ticks into this line" saturates instead of underflowing.
                let in_line = self.now.saturating_sub(self.next_line - TICKS_PER_LINE);
                let vblank = (192..262).contains(&self.line);
                let hblank = in_line >= 1606;
                let target = ((stat >> 8) & 0xFF) | ((stat & 0x80) << 1);
                let matched = self.line == u64::from(target);
                stat | u32::from(vblank) | (u32::from(hblank) << 1) | (u32::from(matched) << 2) | ((self.line as u32) << 16)
            }
            0x0400_0214 => {
                self.advance_timers();
                self.io32(a)
            }
            0x0400_0100 | 0x0400_0104 | 0x0400_0108 | 0x0400_010C => {
                self.advance_timers();
                let n = ((a - 0x0400_0100) / 4) as usize;
                u32::from(self.timer_value(n)) | (u32::from(self.timers[n].ctrl) << 16)
            }
            0x0400_0130 => u32::from(self.keys & 0x03FF) | (u32::from(self.io16(0x0400_0132)) << 16),
            0x0400_0180 if self.real7 => (self.io32(a) & 0x6F00) | u32::from(self.ipc.sync_out[usize::from(!self.cpu7)]),
            0x0400_0184 if self.real7 => self.ipc_cnt(),
            0x0410_0000 if self.real7 => self.ipc_recv(),
            0x0400_0180 => (self.io32(a) & 0x6F00) | u32::from(self.arm7.sync_out & 0xF),
            0x0400_0184 => self.fifo_cnt(),
            0x0400_01A4 => self.io32(a) & !(1 << 23) | if self.card.words_left > 0 { 1 << 23 } else { 0 },
            0x0400_0600 => 0x0600_0000 | (self.io32(a) & 0xC000_0000),
            0x0410_0000 => {
                let v = self.arm7.to_arm9.pop_front();
                if v.is_none() {
                    let c = self.io32(0x0400_0184) | (1 << 14);
                    self.set_io32(0x0400_0184, c);
                }
                v.unwrap_or(0)
            }
            0x0410_0010 => self.card_data(),
            0x0400_4000..=0x0400_4FFF => 0, // DSi registers: not present on a DS
            _ if a < 0x0400_2000 => self.io32(a),
            _ => 0,
        }
    }

    fn fifo_cnt(&self) -> u32 {
        let stored = self.io32(0x0400_0184) & ((1 << 2) | (1 << 10) | (1 << 14) | (1 << 15));
        let send_empty = 1; // the high-level ARM7 consumes every message at once
        let recv_empty = u32::from(self.arm7.to_arm9.is_empty());
        let recv_full = u32::from(self.arm7.to_arm9.len() >= 16);
        stored | send_empty | (recv_empty << 8) | (recv_full << 9)
    }

    pub(crate) fn io_write(&mut self, a: u32, v: u32, size: u32) {
        // Any register write may change what is pending or when the next event is.
        self.poke = true;
        if self.cpu7 && crate::arm7::io_write(self, a, v, size) {
            return;
        }
        if a >= 0x0400_2000 {
            if a & !3 == 0x0410_0010 {
                return;
            }
            self.note(format!("write to I/O {a:#010x}"));
            return;
        }
        if (0x0400_0320..0x0400_0700).contains(&a) {
            self.gx_writes += 1;
        }
        let o = (a & 0x1FFF) as usize;
        let old = self.io32(a & !3);
        for i in 0..size as usize {
            self.io[o + i] = (v >> (8 * i)) as u8;
        }
        let word = a & !3;
        if self.real7 && (0x0400_0180..0x0400_018C).contains(&word) {
            self.ipc_write(word, old);
            return;
        }
        match word {
            0x0400_0004 => {
                // Only the interrupt enables and the line compare are writable.
                let new = self.io32(word) & 0xFFB8;
                self.set_io32(word, new);
            }
            0x0400_00B8 | 0x0400_00C4 | 0x0400_00D0 | 0x0400_00DC => {
                if a & 2 != 0 || size == 4 {
                    let n = ((word - 0x0400_00B8) / 12) as usize;
                    let cnt = self.io32(word);
                    if cnt & (1 << 31) != 0 && old & (1 << 31) == 0 {
                        self.dma[n] = Dma { src: self.io32(word - 8), dst: self.io32(word - 4) };
                    }
                    // The ARM7's start timing is 2 bits at 28-29; the ARM9's 3 bits at 27-29.
                    let timing = if self.cpu7 { (cnt >> 28) & 3 } else { (cnt >> 27) & 7 };
                    if cnt & (1 << 31) != 0 && timing == 0 {
                        self.run_dma(n);
                    }
                    if !self.cpu7 && cnt & (1 << 31) != 0 && timing == 7 {
                        // Geometry FIFO DMA: the 3D engine isn't emulated yet; drop it.
                        self.gx_writes += u64::from(cnt & 0x1F_FFFF);
                        self.set_io32(word, cnt & !(1 << 31));
                    }
                    if !self.cpu7 && cnt & (1 << 31) != 0 && matches!((cnt >> 27) & 7, 2 | 3 | 4 | 6) {
                        // Start timings the emulator doesn't run yet (2 h-blank, 3 display
                        // start, 4 main-memory display, 6 GBA slot): record them so the
                        // report can show a scene needs them.
                        self.note(format!("ARM9 DMA{n} start timing {}", (cnt >> 27) & 7));
                    }
                }
            }
            0x0400_0100 | 0x0400_0104 | 0x0400_0108 | 0x0400_010C => {
                let n = ((word - 0x0400_0100) / 4) as usize;
                self.advance_timers();
                let (value, total) = self.timer_state(n);
                let source = self.timer_source(n);
                let new = self.io32(word);
                let t = &mut self.timers[n];
                let was_on = t.ctrl & 0x80 != 0;
                // A new reload value only takes effect at the next overflow: rebase here so
                // the counting so far is kept.
                t.base_source = source;
                t.base_value = u32::from(value);
                t.base_overflows = total;
                t.reload = new as u16;
                if a & 2 != 0 || size == 4 {
                    let ctrl = (new >> 16) as u16;
                    let on = ctrl & 0x80 != 0;
                    t.ctrl = ctrl;
                    if !on && was_on {
                        t.frozen = (value, total);
                    }
                    if on && !was_on {
                        // Starting loads the reload value; counting begins from the input
                        // clock as it stands now (with the new prescaler).
                        let source = self.timer_source(n);
                        let t = &mut self.timers[n];
                        t.base_value = u32::from(t.reload);
                        t.base_overflows = 0;
                        t.raised = 0;
                        t.base_source = source;
                    }
                }
            }
            0x0400_0180 => {
                let new = self.io32(word);
                if new & (1 << 13) != 0 {
                    self.arm7.sync_irq_from_arm9(((new >> 8) & 0xF) as u8);
                }
                self.set_io32(word, new & 0x4F00);
                self.arm7.sync_in = ((new >> 8) & 0xF) as u8;
                self.arm7.sync_written();
                if self.arm7.handshakes >= 5 {
                    // The ARM7 has finished starting up: every channel has a handler.
                    let o = (crate::hle::ARM7_READY_TAGS as usize) & (MAIN_SIZE - 1);
                    self.main[o..o + 4].copy_from_slice(&u32::MAX.to_le_bytes());
                }
                self.after_arm7();
            }
            0x0400_0184 => {
                let new = self.io32(word);
                if new & (1 << 3) != 0 {
                    // Clearing the send FIFO: nothing is ever left in it.
                }
                if new & (1 << 14) != 0 {
                    self.set_io32(word, new & !(1 << 14));
                }
            }
            0x0400_0188 => {
                let msg = self.io32(word);
                crate::hle::arm7_message(self, msg);
                self.after_arm7();
            }
            0x0400_01A4 => {
                let ctrl = self.io32(word);
                if ctrl & (1 << 31) != 0 && (a & 2 != 0 || size == 4) {
                    self.card_start(ctrl);
                }
            }
            0x0400_0214 => {
                // Writing 1 acknowledges an interrupt.
                let mut f = old;
                let mut mask = v << ((a & 3) * 8);
                if size == 1 {
                    mask &= 0xFF << ((a & 3) * 8);
                }
                f &= !mask;
                self.set_io32(word, f);
            }
            0x0400_0280..=0x0400_029C if !self.cpu7 => self.divide(),
            0x0400_02B0..=0x0400_02BC if !self.cpu7 => self.square_root(),
            0x0400_0240..=0x0400_0248 if !self.cpu7 => self.gpu.remap(&self.io),
            0x0400_0028..=0x0400_003C | 0x0400_1028..=0x0400_103C if !self.cpu7 => self.gpu.latch_affine_reg(&self.io, a),
            _ => {}
        }
    }

    // ---- the link between the CPUs (real ARM7) ----------------------------------------------

    fn side(&self) -> usize {
        usize::from(self.cpu7)
    }

    fn ipc_cnt(&self) -> u32 {
        let (me, other) = (self.side(), 1 - self.side());
        let stored = self.io32(0x0400_0184) & ((1 << 2) | (1 << 10) | (1 << 14) | (1 << 15));
        let send = &self.ipc.fifo[me];
        let recv = &self.ipc.fifo[other];
        stored | u32::from(send.is_empty()) | (u32::from(send.len() >= 16) << 1) | (u32::from(recv.is_empty()) << 8) | (u32::from(recv.len() >= 16) << 9)
    }

    fn ipc_recv(&mut self) -> u32 {
        let (me, other) = (self.side(), 1 - self.side());
        if self.io32(0x0400_0184) & (1 << 15) == 0 {
            return self.ipc.last[me];
        }
        match self.ipc.fifo[other].pop_front() {
            Some(v) => {
                self.ipc.last[me] = v;
                // The sender's queue just emptied: it may want to know.
                if self.ipc.fifo[other].is_empty() && rd32(&self.parked.io, 0x184) & (1 << 2) != 0 {
                    self.raise_other(irq::FIFO_SEND_EMPTY);
                }
                v
            }
            None => {
                let c = self.io32(0x0400_0184) | (1 << 14);
                self.set_io32(0x0400_0184, c);
                self.ipc.last[me]
            }
        }
    }

    fn ipc_write(&mut self, word: u32, old: u32) {
        let me = self.side();
        let new = self.io32(word);
        match word {
            0x0400_0180 => {
                self.ipc.sync_out[me] = ((new >> 8) & 0xF) as u8;
                self.set_io32(word, new & 0x4F00);
                if new & (1 << 13) != 0 && rd32(&self.parked.io, 0x180) & (1 << 14) != 0 {
                    self.raise_other(irq::IPC_SYNC);
                }
            }
            0x0400_0184 => {
                let mut keep = new & ((1 << 2) | (1 << 10) | (1 << 15));
                if new & (1 << 3) != 0 {
                    self.ipc.fifo[me].clear();
                }
                if old & (1 << 14) != 0 && new & (1 << 14) == 0 {
                    keep |= 1 << 14; // the error flag clears only by writing 1
                }
                self.set_io32(word, keep);
                // Enabling an interrupt whose condition already holds requests it at once.
                if new & (1 << 2) != 0 && old & (1 << 2) == 0 && self.ipc.fifo[me].is_empty() {
                    self.raise(irq::FIFO_SEND_EMPTY);
                }
                if new & (1 << 10) != 0 && old & (1 << 10) == 0 && !self.ipc.fifo[1 - me].is_empty() {
                    self.raise(irq::FIFO_RECV);
                }
            }
            0x0400_0188 => {
                if self.io32(0x0400_0184) & (1 << 15) == 0 {
                    return;
                }
                if self.ipc.fifo[me].len() >= 16 {
                    let c = self.io32(0x0400_0184) | (1 << 14);
                    self.set_io32(0x0400_0184, c);
                    return;
                }
                let was_empty = self.ipc.fifo[me].is_empty();
                self.ipc.fifo[me].push_back(new);
                if was_empty && rd32(&self.parked.io, 0x184) & (1 << 10) != 0 {
                    self.raise_other(irq::FIFO_RECV);
                }
            }
            _ => {}
        }
    }

    fn after_arm7(&mut self) {
        if !self.arm7.to_arm9.is_empty() && self.io32(0x0400_0184) & (1 << 10) != 0 {
            self.raise(irq::FIFO_RECV);
        }
        if self.arm7.take_sync_irq() && self.io32(0x0400_0180) & (1 << 14) != 0 {
            self.raise(irq::IPC_SYNC);
        }
    }

    // ---- maths unit --------------------------------------------------------------------------

    fn divide(&mut self) {
        let cnt = self.io32(0x0400_0280);
        let num64 = u64::from(self.io32(0x0400_0290)) | (u64::from(self.io32(0x0400_0294)) << 32);
        let den64 = u64::from(self.io32(0x0400_0298)) | (u64::from(self.io32(0x0400_029C)) << 32);
        let (num, den) = match cnt & 3 {
            0 => (i64::from(num64 as u32 as i32), i64::from(den64 as u32 as i32)),
            1 => (num64 as i64, i64::from(den64 as u32 as i32)),
            _ => (num64 as i64, den64 as i64),
        };
        let zero = den64 == 0;
        let (q, r) = if den == 0 {
            (if num < 0 { 1 } else { -1 }, num)
        } else if num == i64::MIN && den == -1 {
            (i64::MIN, 0)
        } else {
            (num / den, num % den)
        };
        self.set_io32(0x0400_0280, (cnt & 3) | (u32::from(zero) << 14));
        self.set_io32(0x0400_02A0, q as u32);
        self.set_io32(0x0400_02A4, (q >> 32) as u32);
        self.set_io32(0x0400_02A8, r as u32);
        self.set_io32(0x0400_02AC, (r >> 32) as u32);
    }

    fn square_root(&mut self) {
        let cnt = self.io32(0x0400_02B0) & 1;
        let p = u64::from(self.io32(0x0400_02B8)) | (u64::from(self.io32(0x0400_02BC)) << 32);
        let p = if cnt == 0 { p & 0xFFFF_FFFF } else { p };
        // The result always fits 32 bits (hardware returns 0xFFFFFFFF for the largest inputs),
        // but near-max inputs overflow 64-bit squaring: clamp the first guess and square in
        // 128 bits, or the correction loop below spins (release) or panics (tests).
        let mut x = ((p as f64).sqrt() as u64).min(u64::from(u32::MAX));
        let p = u128::from(p);
        while u128::from(x) * u128::from(x) > p {
            x -= 1;
        }
        while x < u64::from(u32::MAX) && (u128::from(x) + 1) * (u128::from(x) + 1) <= p {
            x += 1;
        }
        self.set_io32(0x0400_02B0, cnt);
        self.set_io32(0x0400_02B4, x as u32);
    }

    // ---- timers, display lines, DMA ------------------------------------------------------------

    fn prescale(ctrl: u16) -> u64 {
        [1, 64, 256, 1024][usize::from(ctrl & 3)]
    }

    /// The input clock of timer `n`: the prescaled bus clock, or in cascade mode the number of
    /// times the previous timer has overflowed.
    fn timer_source(&self, n: usize) -> u64 {
        let t = &self.timers[n];
        if n > 0 && t.ctrl & 4 != 0 {
            self.timer_state(n - 1).1
        } else {
            self.now / Self::prescale(t.ctrl)
        }
    }

    /// Current counter value and total overflows since the timer started.
    fn timer_state(&self, n: usize) -> (u16, u64) {
        let t = &self.timers[n];
        if t.ctrl & 0x80 == 0 {
            return t.frozen;
        }
        let elapsed = self.timer_source(n).saturating_sub(t.base_source);
        let first = 0x1_0000 - u64::from(t.base_value);
        if elapsed < first {
            return ((u64::from(t.base_value) + elapsed) as u16, t.base_overflows);
        }
        let period = 0x1_0000 - u64::from(t.reload);
        let rest = elapsed - first;
        ((u64::from(t.reload) + rest % period) as u16, t.base_overflows + 1 + rest / period)
    }

    fn timer_value(&self, n: usize) -> u16 {
        self.timer_state(n).0
    }

    /// Turn timer overflows that have happened by now into interrupt requests.
    pub fn advance_timers(&mut self) {
        for n in 0..4 {
            if self.timers[n].ctrl & 0x80 == 0 {
                continue;
            }
            let total = self.timer_state(n).1;
            if total > self.timers[n].raised {
                self.timers[n].raised = total;
                if self.timers[n].ctrl & 0x40 != 0 {
                    self.raise(irq::TIMER0 << n);
                }
            }
        }
    }

    /// Bring display lines, timers and line-timed DMA up to `self.now`.
    pub fn advance(&mut self) {
        if self.cpu7 {
            // Display lines are timed by the ARM9, which runs first in each slice.
            self.advance_timers();
            crate::arm7::advance(self);
            if std::mem::take(&mut self.vblank7) {
                // V-blank began while this side was parked: start its V-blank DMA now, from
                // its own registers (the swap in `switch_side` put them in `self.io`/`self.dma`).
                for n in 0..4 {
                    let cnt = self.io32(0x0400_00B8 + 12 * n as u32);
                    if cnt & (1 << 31) != 0 && (cnt >> 28) & 3 == 1 {
                        self.run_dma(n);
                    }
                }
            }
            return;
        }
        while self.now >= self.next_line {
            if self.gpu.enabled && (self.line as usize) < crate::gpu::H {
                let m = crate::gpu::Mem { io: &self.io, pal: &self.pal, oam: &self.oam, main: &self.main };
                self.gpu.render_line(self.line as usize, &m);
                if std::mem::take(&mut self.gpu.capture_done) {
                    let cnt = self.io32(0x0400_0064) & !(1 << 31);
                    self.set_io32(0x0400_0064, cnt);
                }
            }
            self.next_line += TICKS_PER_LINE;
            self.line = (self.line + 1) % LINES;
            let stat = self.io32(0x0400_0004);
            if self.real7 {
                if self.line == 192 {
                    // V-blank DMA starts regardless of the DISPSTAT interrupt enables.
                    self.vblank7 = true;
                }
                // The ARM7 gets its own line interrupts, from its own DISPSTAT.
                let stat7 = rd32(&self.parked.io, 4);
                let target7 = u64::from(((stat7 >> 8) & 0xFF) | ((stat7 & 0x80) << 1));
                let mut bits = 0;
                if self.line == 192 && stat7 & (1 << 3) != 0 {
                    bits |= irq::VBLANK;
                }
                if stat7 & (1 << 5) != 0 && self.line == target7 {
                    bits |= irq::VCOUNT;
                }
                if stat7 & (1 << 4) != 0 && self.line < 192 {
                    bits |= irq::HBLANK;
                }
                if bits != 0 {
                    self.raise_other(bits);
                }
            }
            if self.line == 192 {
                if !self.real7 {
                    // The ARM7 refreshes X, Y and the pen/hinge bits once a frame.
                    let pen_up = u16::from(self.arm7.touch.is_none());
                    let xy = (self.keys & 0x0C00) | (1 << 13) | (pen_up << 14);
                    let o = 0x027F_FFA8 & (MAIN_SIZE - 1);
                    self.main[o..o + 2].copy_from_slice(&xy.to_le_bytes());
                }
                if stat & (1 << 3) != 0 {
                    self.raise(irq::VBLANK);
                }
                for n in 0..4 {
                    let cnt = self.io32(0x0400_00B8 + 12 * n as u32);
                    if cnt & (1 << 31) != 0 && (cnt >> 27) & 7 == 1 {
                        self.run_dma(n);
                    }
                }
            }
            if self.line == 0 {
                self.frame += 1;
            }
            let target = u64::from(((stat >> 8) & 0xFF) | ((stat & 0x80) << 1));
            if stat & (1 << 5) != 0 && self.line == target {
                self.raise(irq::VCOUNT);
            }
            if stat & (1 << 4) != 0 && self.line < 192 {
                self.raise(irq::HBLANK);
            }
        }
        self.advance_timers();
        if !self.real7 {
            crate::hle::arm7_advance(self);
            self.after_arm7();
        }
    }

    /// When the next line starts: the next moment an interrupt can become pending.
    pub fn next_event(&self) -> u64 {
        let mut next = self.next_line;
        if !self.real7
            && let Some(t) = crate::hle::arm7_next_event(self)
        {
            next = next.min(t.max(self.now + 1));
        }
        for (n, t) in self.timers.iter().enumerate() {
            if t.ctrl & 0x80 == 0 || t.ctrl & 4 != 0 {
                continue; // cascade timers count the overflows of the timer before them
            }
            // Input-clock count at which the next overflow happens.
            let (value, _) = self.timer_state(n);
            let to_overflow = 0x1_0000 - u64::from(value);
            let source = self.now / Self::prescale(t.ctrl) + to_overflow;
            next = next.min(source * Self::prescale(t.ctrl));
        }
        next
    }

    fn run_dma(&mut self, n: usize) {
        let base = 0x0400_00B0 + 12 * n as u32;
        let cnt = self.io32(base + 8);
        // The ARM9 counts words in 21 bits; the ARM7 in 14 (16 on channel 3). 0 means the max.
        let (mask, max) = match (self.cpu7, n) {
            (false, _) => (0x1F_FFFF, 0x20_0000),
            (true, 3) => (0xFFFF, 0x1_0000),
            (true, _) => (0x3FFF, 0x4000),
        };
        let words = cnt & mask;
        let count = if words == 0 { max } else { words };
        let wide = cnt & (1 << 26) != 0;
        let step = if wide { 4 } else { 2 };
        let dctl = (cnt >> 21) & 3;
        let sctl = (cnt >> 23) & 3;
        let (mut src, mut dst) = (self.dma[n].src, self.dma[n].dst);
        for _ in 0..count {
            if wide {
                let v = self.read32(src);
                self.write32(dst, v);
            } else {
                let v = self.read16(src);
                self.write16(dst, v);
            }
            src = match sctl {
                0 => src.wrapping_add(step),
                1 => src.wrapping_sub(step),
                _ => src,
            };
            dst = match dctl {
                0 | 3 => dst.wrapping_add(step),
                1 => dst.wrapping_sub(step),
                _ => dst,
            };
        }
        self.dma[n].src = src;
        self.dma[n].dst = if dctl == 3 { self.io32(base + 4) } else { dst };
        self.now += u64::from(count);
        // The ARM7's start timing is 2 bits at 28-29 (immediate 0, V-blank 1, cartridge 2).
        let timing = if self.cpu7 { (cnt >> 28) & 3 } else { (cnt >> 27) & 7 };
        if cnt & (1 << 25) == 0 || timing == 0 {
            self.set_io32(base + 8, cnt & !(1 << 31));
        }
        if cnt & (1 << 30) != 0 {
            self.raise(irq::DMA0 << n);
        }
    }

    // ---- cartridge ------------------------------------------------------------------------------

    fn card_start(&mut self, ctrl: u32) {
        let cmd: Vec<u8> = (0..8).map(|i| self.io[0x1A8 + i]).collect();
        let size_code = (ctrl >> 24) & 7;
        let bytes = match size_code {
            0 => 0,
            7 => 4,
            n => 0x100 << n,
        };
        self.card.command = cmd[0];
        self.card.words_left = bytes / 4;
        match cmd[0] {
            0xB7 => self.card.addr = u32::from_be_bytes([cmd[1], cmd[2], cmd[3], cmd[4]]),
            0xB8 => {}
            other => self.note(format!("card command {other:#04x}")),
        }
        if self.card.words_left == 0 {
            self.card_finish();
            return;
        }
        // A DMA channel set to cartridge timing drains the transfer as it arrives.
        for n in 0..4 {
            let base = 0x0400_00B0 + 12 * n as u32;
            let cnt = self.io32(base + 8);
            // "DS cartridge" start timing: 5 in the ARM9's 3-bit field, 2 in the ARM7's 2-bit one.
            let timing = if self.cpu7 { (cnt >> 28) & 3 } else { (cnt >> 27) & 7 };
            let card_timing = if self.cpu7 { 2 } else { 5 };
            if cnt & (1 << 31) != 0 && timing == card_timing {
                let mut dst = self.dma[n].dst;
                while self.card.words_left > 0 {
                    let v = self.card_data();
                    self.write32(dst, v);
                    if (cnt >> 21) & 3 != 2 {
                        dst = dst.wrapping_add(4);
                    }
                }
                self.dma[n].dst = dst;
                if cnt & (1 << 25) == 0 {
                    self.set_io32(base + 8, cnt & !(1 << 31));
                }
                if cnt & (1 << 30) != 0 {
                    self.raise(irq::DMA0 << n);
                }
                break;
            }
        }
    }

    fn card_data(&mut self) -> u32 {
        if self.card.words_left == 0 {
            return 0xFFFF_FFFF;
        }
        let v = match self.card.command {
            0xB7 => {
                let mut a = self.card.addr as usize;
                if a < 0x8000 {
                    a = 0x8000 + (a & 0x1FF);
                }
                let v = self.rom.get(a..a + 4).map_or(0xFFFF_FFFF, |b| rd32(b, 0));
                self.card.addr = self.card.addr.wrapping_add(4);
                v
            }
            0xB8 => self.chip_id,
            _ => 0xFFFF_FFFF,
        };
        self.now += 2;
        self.card.words_left -= 1;
        if self.card.words_left == 0 {
            self.card_finish();
        }
        v
    }

    fn card_finish(&mut self) {
        let ctrl = self.io32(0x0400_01A4) & !(1 << 31) & !(1 << 23);
        self.set_io32(0x0400_01A4, ctrl);
        if u32::from(self.io16(0x0400_01A0)) & (1 << 14) != 0 {
            self.raise(irq::CARD_DONE);
        }
    }
}
