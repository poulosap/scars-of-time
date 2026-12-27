//! The DS 2D graphics: VRAM banks and their mapping, and a scanline renderer for both 2D
//! engines (backgrounds in every mode, sprites, windows, blending, master brightness).
//!
//! Written from the publicly documented hardware behaviour. The 3D engine isn't emulated yet;
//! engine A's BG0 in 3D mode is drawn transparent.

pub const W: usize = 256;
pub const H: usize = 192;

const BANK_SIZES: [usize; 9] = [128 << 10, 128 << 10, 128 << 10, 128 << 10, 64 << 10, 16 << 10, 16 << 10, 32 << 10, 16 << 10];
/// VRAMCNT register for each bank (A–I).
const CNT_REG: [usize; 9] = [0x240, 0x241, 0x242, 0x243, 0x244, 0x245, 0x246, 0x248, 0x249];
const PAGE: usize = 16 << 10;
/// 0x06000000–0x068FFFFF in 16 KB pages.
const PAGES: usize = 0x90_0000 / PAGE;
/// 0x06000000-0x06FFFFFF (addresses repeat every 16 MB) in 16 KB pages.
const WINDOW_PAGES: usize = 0x100_0000 / PAGE;

/// Extended-palette slots: BG A (4 × 8 KB), OBJ A, BG B (4 × 8 KB), OBJ B.
#[derive(Default, Clone)]
struct ExtPal {
    bg_a: [Option<(usize, usize)>; 4],
    obj_a: Option<(usize, usize)>,
    bg_b: [Option<(usize, usize)>; 4],
    obj_b: Option<(usize, usize)>,
}

#[derive(Clone, Copy, Default)]
struct Affine {
    x: i32,
    y: i32,
}

/// Where each bank starts in the flat VRAM array.
const BANK_START: [usize; 9] = {
    let mut s = [0; 9];
    let mut i = 1;
    while i < 9 {
        s[i] = s[i - 1] + BANK_SIZES[i - 1];
        i += 1;
    }
    s
};
const VRAM_SIZE: usize = BANK_START[8] + BANK_SIZES[8];
/// `fast` entry for a page with no bank, and for one with several (read through `map`).
const UNMAPPED: u32 = u32::MAX;
const SHARED: u32 = u32::MAX - 1;

pub struct Gpu {
    /// All nine banks, one after another (see `BANK_START`).
    vram: Vec<u8>,
    /// For each CPU page, the banks mapped there: (bank, offset of the page in the bank).
    map: Vec<Vec<(usize, usize)>>,
    /// For each CPU page, its offset in `vram` when exactly one bank is mapped there.
    fast: Vec<u32>,
    /// The same for every 16 KB page of 0x06000000-0x06FFFFFF, with the engine areas'
    /// mirroring already applied: one table read per access.
    window: Vec<u32>,
    /// Banks C and D given to the ARM7: where each 128 KB slot at 0x06000000 starts in `vram`.
    arm7: [u32; 2],
    ext: ExtPal,
    /// Rendered frames as 0x00RRGGBB, engine A then engine B.
    pub screens: [Vec<u32>; 2],
    /// Internal affine reference points for BG2 and BG3 of each engine.
    affine: [[Affine; 2]; 2],
    /// Draw lines as they complete (off for headless runs, which only need the state).
    pub enabled: bool,
    pub frames_drawn: u64,
    /// Test runs: a fingerprint of every frame drawn, to prove drawing changes leave each
    /// pixel the same (`None` in play, where it would only cost time).
    pub picture_hash: Option<u64>,
    /// Test runs: total time spent drawing, for the report.
    pub draw_nanos: u64,
    capturing: bool,
    /// Set when a display capture finishes; the bus clears DISPCAPCNT bit 31.
    pub capture_done: bool,
}

impl Default for Gpu {
    fn default() -> Self {
        Gpu {
            vram: vec![0; VRAM_SIZE],
            map: vec![Vec::new(); PAGES],
            fast: vec![UNMAPPED; PAGES],
            window: vec![UNMAPPED; WINDOW_PAGES],
            arm7: [UNMAPPED; 2],
            ext: ExtPal::default(),
            screens: [vec![0; W * H], vec![0; W * H]],
            affine: Default::default(),
            enabled: false,
            frames_drawn: 0,
            picture_hash: None,
            draw_nanos: 0,
            capturing: false,
            capture_done: false,
        }
    }
}

fn rd16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

impl Gpu {
    /// Recompute where every bank appears, from the VRAMCNT registers in `io`.
    pub fn remap(&mut self, io: &[u8]) {
        for m in &mut self.map {
            m.clear();
        }
        self.arm7 = [UNMAPPED; 2];
        for bank in [2usize, 3] {
            let cnt = io[CNT_REG[bank]];
            if cnt & 0x87 == 0x82 {
                self.arm7[usize::from((cnt >> 3) & 1)] = BANK_START[bank] as u32;
            }
        }
        self.ext = ExtPal::default();
        let put = |map: &mut Vec<Vec<(usize, usize)>>, base: u32, bank: usize, size: usize| {
            for p in 0..size / PAGE {
                let page = ((base - 0x0600_0000) as usize) / PAGE + p;
                if page < PAGES {
                    map[page].push((bank, p * PAGE));
                }
            }
        };
        for bank in 0..9 {
            let cnt = io[CNT_REG[bank]];
            if cnt & 0x80 == 0 {
                continue;
            }
            let mst = cnt & 7;
            let ofs = u32::from((cnt >> 3) & 3);
            let size = BANK_SIZES[bank];
            let lcdc = [0x0680_0000, 0x0682_0000, 0x0684_0000, 0x0686_0000, 0x0688_0000, 0x0689_0000, 0x0689_4000, 0x0689_8000, 0x068A_0000];
            match (bank, mst) {
                (_, 0) => put(&mut self.map, lcdc[bank], bank, size),
                (0..=3, 1) => put(&mut self.map, 0x0600_0000 + 0x2_0000 * ofs, bank, size),
                (0 | 1, 2) => put(&mut self.map, 0x0640_0000 + 0x2_0000 * (ofs & 1), bank, size),
                (2, 4) => put(&mut self.map, 0x0620_0000, bank, size),
                (3, 4) => put(&mut self.map, 0x0660_0000, bank, size),
                (4, 1) => put(&mut self.map, 0x0600_0000, bank, size),
                (4, 2) => put(&mut self.map, 0x0640_0000, bank, size),
                (4, 4) => {
                    for (s, slot) in self.ext.bg_a.iter_mut().enumerate() {
                        *slot = Some((bank, s * 0x2000));
                    }
                }
                (5 | 6, 1) => put(&mut self.map, 0x0600_0000 + 0x4000 * (ofs & 1) + 0x1_0000 * (ofs >> 1), bank, size),
                (5 | 6, 2) => put(&mut self.map, 0x0640_0000 + 0x4000 * (ofs & 1) + 0x1_0000 * (ofs >> 1), bank, size),
                (5 | 6, 4) => {
                    let first = if ofs & 1 != 0 { 2 } else { 0 };
                    self.ext.bg_a[first] = Some((bank, 0));
                    self.ext.bg_a[first + 1] = Some((bank, 0x2000));
                }
                (5 | 6, 5) => self.ext.obj_a = Some((bank, 0)),
                (7, 1) => put(&mut self.map, 0x0620_0000, bank, size),
                (7, 2) => {
                    for (s, slot) in self.ext.bg_b.iter_mut().enumerate() {
                        *slot = Some((bank, s * 0x2000));
                    }
                }
                (8, 1) => put(&mut self.map, 0x0620_8000, bank, size),
                (8, 2) => put(&mut self.map, 0x0660_0000, bank, size),
                (8, 3) => self.ext.obj_b = Some((bank, 0)),
                _ => {} // texture slots, ARM7 memory: not visible to the ARM9's 2D side
            }
        }
        for (f, m) in self.fast.iter_mut().zip(&self.map) {
            *f = match m.as_slice() {
                [] => UNMAPPED,
                [(bank, off)] => (BANK_START[*bank] + off) as u32,
                _ => SHARED,
            };
        }
        for (i, w) in self.window.iter_mut().enumerate() {
            *w = Self::page_of(0x0600_0000 + (i * PAGE) as u32).map_or(UNMAPPED, |o| self.fast[o / PAGE]);
        }
    }

    /// One bank's bytes.
    pub fn bank(&self, b: usize) -> &[u8] {
        &self.vram[BANK_START[b]..BANK_START[b] + BANK_SIZES[b]]
    }

    fn bank_mut(&mut self, b: usize) -> &mut [u8] {
        &mut self.vram[BANK_START[b]..BANK_START[b] + BANK_SIZES[b]]
    }

    /// All banks, A to I.
    pub fn banks(&self) -> impl Iterator<Item = &[u8]> {
        (0..9).map(|b| self.bank(b))
    }

    /// Mirror an address inside its engine area (BG-A 512 KB, BG-B / OBJ-B 128 KB, OBJ-A 256 KB).
    fn page_of(addr: u32) -> Option<usize> {
        let o = addr.wrapping_sub(0x0600_0000) & 0x00FF_FFFF;
        let o = match o >> 21 {
            0 => o & 0x7_FFFF,
            1 => 0x20_0000 + (o & 0x1_FFFF),
            2 => 0x40_0000 + (o & 0x3_FFFF),
            3 => 0x60_0000 + (o & 0x1_FFFF),
            _ if o < 0x90_0000 => o,
            _ => return None,
        };
        Some(o as usize)
    }

    #[inline]
    pub fn read8(&self, addr: u32) -> u8 {
        match self.window[(addr as usize >> 14) & (WINDOW_PAGES - 1)] {
            UNMAPPED => 0,
            SHARED => self.read8_shared(addr),
            base => self.vram[base as usize + (addr as usize & (PAGE - 1))],
        }
    }

    #[inline(never)]
    fn read8_shared(&self, addr: u32) -> u8 {
        let Some(o) = Self::page_of(addr) else { return 0 };
        self.map[o / PAGE].iter().fold(0, |v, &(bank, off)| v | self.vram[BANK_START[bank] + off + o % PAGE])
    }

    /// Halfwords never cross a page, so one lookup serves both bytes.
    #[inline]
    pub fn read16(&self, addr: u32) -> u16 {
        let addr = addr & !1;
        match self.window[(addr as usize >> 14) & (WINDOW_PAGES - 1)] {
            UNMAPPED => 0,
            SHARED => u16::from(self.read8_shared(addr)) | (u16::from(self.read8_shared(addr + 1)) << 8),
            base => rd16(&self.vram, base as usize + (addr as usize & (PAGE - 1))),
        }
    }

    /// The ARM7's view: banks C and D at 0x06000000 (two 128 KB slots, mirrored).
    pub fn read7(&self, addr: u32) -> u8 {
        match self.arm7[((addr >> 17) & 1) as usize] {
            UNMAPPED => 0,
            base => self.vram[base as usize + (addr as usize & 0x1_FFFF)],
        }
    }

    pub fn write7(&mut self, addr: u32, v: u8) {
        let base = self.arm7[((addr >> 17) & 1) as usize];
        if base != UNMAPPED {
            self.vram[base as usize + (addr as usize & 0x1_FFFF)] = v;
        }
    }

    /// Words never cross a page either: one lookup.
    #[inline]
    pub fn read32(&self, addr: u32) -> u32 {
        let addr = addr & !3;
        match self.window[(addr as usize >> 14) & (WINDOW_PAGES - 1)] {
            UNMAPPED => 0,
            SHARED => u32::from(self.read16(addr)) | (u32::from(self.read16(addr + 2)) << 16),
            base => {
                let o = base as usize + (addr as usize & (PAGE - 1));
                u32::from_le_bytes([self.vram[o], self.vram[o + 1], self.vram[o + 2], self.vram[o + 3]])
            }
        }
    }

    pub fn write8(&mut self, addr: u32, v: u8) {
        let Some(o) = Self::page_of(addr) else { return };
        for i in 0..self.map[o / PAGE].len() {
            let (bank, off) = self.map[o / PAGE][i];
            self.vram[BANK_START[bank] + off + o % PAGE] = v;
        }
    }

    fn ext_color(&self, slot: Option<(usize, usize)>, index: usize) -> Option<u16> {
        let (bank, off) = slot?;
        Some(rd16(self.bank(bank), off + index * 2))
    }
}

/// Everything the renderer reads, borrowed from the bus.
pub struct Mem<'a> {
    pub io: &'a [u8],
    pub pal: &'a [u8],
    pub oam: &'a [u8],
    pub main: &'a [u8],
}

fn io16(io: &[u8], reg: usize) -> u16 {
    rd16(io, reg)
}

fn io32(io: &[u8], reg: usize) -> u32 {
    u32::from(rd16(io, reg)) | (u32::from(rd16(io, reg + 2)) << 16)
}

fn bgr555(c: u16) -> u32 {
    let (r, g, b) = (u32::from(c & 31), u32::from((c >> 5) & 31), u32::from((c >> 10) & 31));
    ((r << 3 | r >> 2) << 16) | ((g << 3 | g >> 2) << 8) | (b << 3 | b >> 2)
}

/// Which background is being drawn: engine, number, its BGxCNT and the engine's DISPCNT.
#[derive(Clone, Copy)]
struct Bg {
    e: usize,
    n: usize,
    cnt: u16,
    disp: u32,
}

/// A background line's "nothing drawn here" marker. Colours are kept to 15 bits (the top bit
/// of a palette entry is never shown), so it can't clash with a real colour.
const NONE: u16 = 0x8000;

/// One candidate pixel: colour (BGR555), layer (0–3 BG, 4 OBJ, 5 backdrop), priority, and
/// whether a semi-transparent sprite drew it.
#[derive(Clone, Copy)]
struct Px {
    color: u16,
    layer: u8,
    prio: u8,
    semi: bool,
}

const OBJ_SIZES: [[(i32, i32); 4]; 3] = [
    [(8, 8), (16, 16), (32, 32), (64, 64)],
    [(16, 8), (32, 8), (32, 16), (64, 32)],
    [(8, 16), (8, 32), (16, 32), (32, 64)],
];

impl Gpu {
    /// Latch the affine reference points (at the start of each frame, and when written).
    pub fn latch_affine(&mut self, io: &[u8]) {
        for (e, refs) in self.affine.iter_mut().enumerate() {
            for (r, bg) in refs.iter_mut().zip([0x28usize, 0x38]) {
                let base = e * 0x1000 + bg;
                let x = (io32(io, base) << 4) as i32 >> 4;
                let y = (io32(io, base + 4) << 4) as i32 >> 4;
                *r = Affine { x, y };
            }
        }
    }

    /// A write to BG2X/BG2Y/BG3X/BG3Y reloads that internal reference point.
    pub fn latch_affine_reg(&mut self, io: &[u8], addr: u32) {
        let e = ((addr >> 12) & 1) as usize;
        let o = (addr & 0xFFF) as usize;
        let i = if o >= 0x38 { 1 } else { 0 };
        let base = e * 0x1000 + if i == 0 { 0x28 } else { 0x38 };
        if o < 0x28 || (0x30..0x38).contains(&o) {
            return;
        }
        self.affine[e][i] = Affine { x: (io32(io, base) << 4) as i32 >> 4, y: (io32(io, base + 4) << 4) as i32 >> 4 };
    }

    /// Draw `line` of both screens.
    pub fn render_line(&mut self, line: usize, m: &Mem) {
        let started = self.picture_hash.is_some().then(std::time::Instant::now);
        self.draw_line(line, m);
        if let Some(t) = started {
            self.draw_nanos += t.elapsed().as_nanos() as u64;
        }
        if line == H - 1
            && let Some(h) = self.picture_hash.as_mut()
        {
            for &px in self.screens[0].iter().chain(&self.screens[1]) {
                *h = (*h ^ u64::from(px)).wrapping_mul(0x0000_0100_0000_01B3);
            }
        }
    }

    fn draw_line(&mut self, line: usize, m: &Mem) {
        if line == 0 {
            self.latch_affine(m.io);
        }
        for e in 0..2 {
            let row = self.render_engine(e, line, m);
            self.screens[e][line * W..(line + 1) * W].copy_from_slice(&row);
        }
        if line == H - 1 {
            self.frames_drawn += 1;
        }
    }

    fn render_engine(&mut self, e: usize, line: usize, m: &Mem) -> [u32; W] {
        let io = m.io;
        let disp = io32(io, e * 0x1000);
        let mut out = [0u32; W];
        // Power: an engine switched off shows black.
        if io16(io, 0x304) & if e == 0 { 2 } else { 0x200 } == 0 {
            return out;
        }
        let gfx = self.compose(e, line, m);
        let shown: [u16; W] = match (disp >> 16) & 3 {
            0 => [0x7FFF; W],
            2 if e == 0 => {
                // VRAM display: a bank shown as a 256×192 direct-colour picture.
                let bank = ((disp >> 18) & 3) as usize;
                std::array::from_fn(|x| rd16(self.bank(bank), (line * W + x) * 2))
            }
            3 if e == 0 => [0; W], // main-memory display FIFO: not emulated yet
            _ => gfx,
        };
        if e == 0 {
            self.capture(line, m, &gfx);
        }
        for (px, c) in out.iter_mut().zip(shown) {
            *px = bgr555(c);
        }
        self.brightness(e, io, out)
    }

    /// Display capture: copy engine A's picture (and/or a VRAM picture) into a VRAM bank, one
    /// line at a time, during the frame after the game sets DISPCAPCNT bit 31.
    fn capture(&mut self, line: usize, m: &Mem, gfx: &[u16; W]) {
        let cnt = io32(m.io, 0x64);
        if line == 0 {
            self.capturing = cnt & (1 << 31) != 0;
        }
        if !self.capturing {
            return;
        }
        let (width, height) = [(128, 128), (256, 64), (256, 128), (256, 192)][((cnt >> 20) & 3) as usize];
        if line < height {
            let disp = io32(m.io, 0);
            let read_bank = ((disp >> 18) & 3) as usize;
            let read_at = ((cnt >> 26) & 3) as usize * 0x8000 + line * W * 2;
            let (eva, evb) = ((cnt & 31).min(16), ((cnt >> 8) & 31).min(16));
            let write_bank = ((cnt >> 16) & 3) as usize;
            let write_at = ((cnt >> 18) & 3) as usize * 0x8000 + line * width * 2;
            for (x, &g) in gfx.iter().enumerate().take(width) {
                // Source A: the 2D picture (3D isn't emulated, so "3D only" captures nothing).
                let a = if cnt & (1 << 24) != 0 { 0 } else { g | 0x8000 };
                let b = rd16(self.bank(read_bank), (read_at + x * 2) % 0x2_0000);
                let c = match (cnt >> 29) & 3 {
                    0 => a,
                    1 => b,
                    _ => {
                        let (aa, ab) = (u32::from(a >> 15), u32::from(b >> 15));
                        let ch = |s: u32| ((u32::from(a >> s) & 31) * aa * eva + (u32::from(b >> s) & 31) * ab * evb) / 16;
                        let mix = |s: u32| ch(s).min(31) << s;
                        (mix(0) | mix(5) | mix(10)) as u16 | if (aa != 0 && eva != 0) || (ab != 0 && evb != 0) { 0x8000 } else { 0 }
                    }
                };
                let o = (write_at + x * 2) % 0x2_0000;
                self.bank_mut(write_bank)[o..o + 2].copy_from_slice(&c.to_le_bytes());
            }
        }
        if line + 1 == height.min(H) {
            self.capturing = false;
            self.capture_done = true;
        }
    }

    /// Engine `e`'s picture for one line, before master brightness, as BGR555.
    fn compose(&mut self, e: usize, line: usize, m: &Mem) -> [u16; W] {
        let io = m.io;
        let r = e * 0x1000;
        let disp = io32(io, r);
        let mut out = [0u16; W];
        if disp & 0x80 != 0 {
            out.fill(0x7FFF); // forced blank
            return out;
        }
        let pal_base = e * 0x400;
        let backdrop = rd16(m.pal, pal_base);
        // Per layer: a line of colours (or NONE) for BG0-3, and which layers were drawn.
        let mut bg: [[u16; W]; 4] = [[NONE; W]; 4];
        let mut drawn = [false; 4];
        let bg_mode = disp & 7;
        for (n, layer) in bg.iter_mut().enumerate() {
            if disp & (1 << (8 + n)) == 0 {
                continue;
            }
            let kind = match (bg_mode, n) {
                (_, 0) if e == 0 && disp & 8 != 0 => continue, // 3D: not emulated yet
                (0, _) | (1..=5, 0 | 1) | (1 | 3, 2) => 0,      // text
                (1, 3) | (2, 2 | 3) | (4, 2) => 1,             // affine
                (3 | 4, 3) | (5, 2 | 3) => 2,                   // extended
                (6, 2) if e == 0 => 3,                          // large bitmap
                _ => continue,
            };
            let ctx = Bg { e, n, cnt: io16(io, r + 8 + 2 * n), disp };
            drawn[n] = true;
            match kind {
                0 => self.text_bg(&ctx, line, m, layer),
                _ => self.affine_bg(&ctx, kind, m, layer),
            }
        }
        // Advance the affine reference points for the next line.
        for (i, a) in self.affine[e].iter_mut().enumerate() {
            let base = r + 0x20 + i * 0x10;
            a.x = a.x.wrapping_add(io16(io, base + 2) as i16 as i32);
            a.y = a.y.wrapping_add(io16(io, base + 6) as i16 as i32);
        }
        let mut obj: [Option<Px>; W] = [None; W];
        let mut obj_window = [false; W];
        if disp & 0x1000 != 0 {
            self.sprites(e, line, m, &mut obj, &mut obj_window);
        }

        // Windows decide which layers and effects appear at each pixel.
        let win_on = (disp >> 13) & 7;
        let winin = io16(io, r + 0x48);
        let winout = io16(io, r + 0x4A);
        let mut enable = [0x3Fu16; W];
        if win_on != 0 {
            enable = [winout & 0x3F; W];
            if win_on & 4 != 0 {
                for x in 0..W {
                    if obj_window[x] {
                        enable[x] = (winout >> 8) & 0x3F;
                    }
                }
            }
            for w in (0..2).rev() {
                if win_on & (1 << w) == 0 {
                    continue;
                }
                let h = io16(io, r + 0x40 + 2 * w);
                let v = io16(io, r + 0x44 + 2 * w);
                let (x1, x2) = ((h >> 8) as usize, (h & 0xFF) as usize);
                let (y1, y2) = ((v >> 8) as usize, (v & 0xFF) as usize);
                let in_y = if y1 <= y2 { line >= y1 && line < y2 } else { line >= y1 || line < y2 };
                if !in_y {
                    continue;
                }
                for (x, en) in enable.iter_mut().enumerate() {
                    let in_x = if x1 <= x2 { x >= x1 && x < x2 } else { x >= x1 || x < x2 };
                    if in_x {
                        *en = (winin >> (8 * w)) & 0x3F;
                    }
                }
            }
        }

        let bldcnt = io16(io, r + 0x50);
        let alpha = io16(io, r + 0x52);
        let (eva, evb) = (u32::from(alpha & 31).min(16), u32::from((alpha >> 8) & 31).min(16));
        let evy = u32::from(io16(io, r + 0x54) & 31).min(16);
        let prios: [u8; 4] = std::array::from_fn(|n| (io16(io, r + 8 + 2 * n) & 3) as u8);
        // The drawn backgrounds from front to back: lower priority value first, then
        // lower-numbered. A sprite goes in front of backgrounds of its own priority.
        let mut order = [(0usize, 0u8); 4];
        let mut layers = 0;
        for p in 0..4u8 {
            for n in 0..4 {
                if drawn[n] && prios[n] == p {
                    order[layers] = (n, p);
                    layers += 1;
                }
            }
        }
        let order = &order[..layers];
        let backdrop_px = Px { color: backdrop & 0x7FFF, layer: 5, prio: 4, semi: false };
        // Most lines blend nothing (no blending mode, no semi-transparent sprite): then only
        // the front thing at each pixel matters.
        // Paint back to front, so the front thing ends up on top: per priority level,
        // higher-numbered backgrounds first, then sprites of that priority. Each pixel keeps
        // the front two things painted (the second matters only for blending), packed as
        // colour | layer << 16 | semi-transparent << 20.
        let blending = (bldcnt >> 6) & 3 != 0 || obj.iter().any(|p| p.is_some_and(|p| p.semi));
        let back = u32::from(backdrop_px.color) | 5 << 16;
        let mut tops = [back; W];
        let mut seconds = [back; W];
        let windowed = win_on != 0;
        for p in (0..4u8).rev() {
            for &(n, lp) in order.iter().rev() {
                if lp != p {
                    continue;
                }
                let layer = &bg[n];
                for x in 0..W {
                    let c = layer[x];
                    if c != NONE && (!windowed || enable[x] & (1 << n) != 0) {
                        if blending {
                            seconds[x] = tops[x];
                        }
                        tops[x] = u32::from(c) | (n as u32) << 16;
                    }
                }
            }
            if disp & 0x1000 != 0 {
                for x in 0..W {
                    if let Some(o) = obj[x]
                        && o.prio == p
                        && (!windowed || enable[x] & 0x10 != 0)
                    {
                        if blending {
                            seconds[x] = tops[x];
                        }
                        tops[x] = u32::from(o.color & 0x7FFF) | 4 << 16 | u32::from(o.semi) << 20;
                    }
                }
            }
        }
        if !blending {
            for (o, &t) in out.iter_mut().zip(&tops) {
                *o = t as u16;
            }
            return out;
        }
        let unpack = |v: u32| Px { color: v as u16, layer: ((v >> 16) & 7) as u8, prio: 0, semi: v & (1 << 20) != 0 };
        for x in 0..W {
            let en = enable[x];
            let (top, second) = (unpack(tops[x]), unpack(seconds[x]));
            let first_target = bldcnt & (1 << top.layer) != 0;
            let second_target = bldcnt & (1 << (8 + second.layer)) != 0;
            let effects = en & 0x20 != 0;
            let mut c = top.color;
            if top.semi && second_target {
                c = blend(top.color, second.color, eva, evb);
            } else if effects && first_target {
                match (bldcnt >> 6) & 3 {
                    1 if second_target => c = blend(top.color, second.color, eva, evb),
                    2 => c = fade(top.color, evy, true),
                    3 => c = fade(top.color, evy, false),
                    _ => {}
                }
            }
            out[x] = c;
        }
        out
    }

    fn brightness(&self, e: usize, io: &[u8], mut out: [u32; W]) -> [u32; W] {
        let mb = io16(io, e * 0x1000 + 0x6C);
        let factor = u32::from(mb & 31).min(16);
        let mode = mb >> 14;
        if factor == 0 || mode == 0 || mode == 3 {
            return out;
        }
        for px in &mut out {
            let ch = |v: u32| -> u32 {
                if mode == 1 { v + (255 - v) * factor / 16 } else { v - v * factor / 16 }
            };
            *px = (ch(*px >> 16 & 0xFF) << 16) | (ch(*px >> 8 & 0xFF) << 8) | ch(*px & 0xFF);
        }
        out
    }

    /// Where background data lives for engine `e` (BG area base).
    fn bg_base(e: usize) -> u32 {
        if e == 0 { 0x0600_0000 } else { 0x0620_0000 }
    }

    fn bg_color(&self, ctx: &Bg, m: &Mem, index: usize, palette: usize, wide: bool) -> u16 {
        let Bg { e, n, cnt, disp } = *ctx;
        if wide && disp & (1 << 30) != 0 {
            // Extended palettes: BG0/BG1 can pick slot 2/3 instead.
            let slot = if n < 2 && cnt & (1 << 13) != 0 { n + 2 } else { n };
            let slots = if e == 0 { &self.ext.bg_a } else { &self.ext.bg_b };
            return self.ext_color(slots[slot], palette * 256 + index).unwrap_or(0);
        }
        let i = if wide { index } else { palette * 16 + index };
        rd16(m.pal, e * 0x400 + i * 2)
    }

    fn text_bg(&self, ctx: &Bg, line: usize, m: &Mem, out: &mut [u16; W]) {
        let io = m.io;
        let Bg { e, n, cnt, disp } = *ctx;
        let r = e * 0x1000;
        let hofs = (io16(io, r + 0x10 + 4 * n) & 0x1FF) as usize;
        let vofs = (io16(io, r + 0x12 + 4 * n) & 0x1FF) as usize;
        let (char_extra, screen_extra) = if e == 0 { (((disp >> 24) & 7) * 0x1_0000, ((disp >> 27) & 7) * 0x1_0000) } else { (0, 0) };
        let char_base = Self::bg_base(e) + char_extra + u32::from((cnt >> 2) & 15) * 0x4000;
        let screen_base = Self::bg_base(e) + screen_extra + u32::from((cnt >> 8) & 31) * 0x800;
        let wide = cnt & 0x80 != 0;
        let (wbits, hbits) = match cnt >> 14 {
            0 => (256, 256),
            1 => (512, 256),
            2 => (256, 512),
            _ => (512, 512),
        };
        let y = (line + vofs) % hbits;
        // Draw a tile row (up to 8 pixels) at a time: one map entry and one or two VRAM
        // fetches per tile instead of per pixel.
        let mut sx = 0;
        while sx < W {
            let x = (sx + hofs) % wbits;
            // 32×32-tile screen blocks, laid out left to right then top to bottom.
            let block = (x / 256) + if wbits == 512 { (y / 256) * 2 } else { y / 256 };
            let entry_at = screen_base + (block as u32) * 0x800 + (((y % 256) / 8) * 32 + (x % 256) / 8) as u32 * 2;
            let entry = self.read16(entry_at);
            let tile = u32::from(entry & 0x3FF);
            let hflip = entry & 0x400 != 0;
            let ty = if entry & 0x800 != 0 { 7 - y % 8 } else { y % 8 } as u32;
            let palette = usize::from(entry >> 12);
            // The row's eight colour indices, left to right as stored.
            let row: u64 = if wide {
                let at = char_base + tile * 64 + ty * 8;
                u64::from(self.read32(at)) | (u64::from(self.read32(at + 4)) << 32)
            } else {
                u64::from(self.read32(char_base + tile * 32 + ty * 4))
            };
            let first = x % 8;
            for tx in first..8 {
                if sx >= W {
                    break;
                }
                let t = if hflip { 7 - tx } else { tx };
                let index = if wide { ((row >> (t * 8)) & 0xFF) as usize } else { ((row >> (t * 4)) & 0xF) as usize };
                if index != 0 {
                    out[sx] = if wide || disp & (1 << 30) != 0 {
                        self.bg_color(ctx, m, index, palette, wide)
                    } else {
                        rd16(m.pal, e * 0x400 + (palette * 16 + index) * 2)
                    } & 0x7FFF;
                }
                sx += 1;
            }
        }
    }

    /// Affine, extended (16-bit map, 256-colour bitmap, direct-colour bitmap) and large bitmap
    /// backgrounds, all of which step through a rotated and scaled plane.
    fn affine_bg(&self, ctx: &Bg, kind: u8, m: &Mem, out: &mut [u16; W]) {
        let io = m.io;
        let Bg { e, n, cnt, disp } = *ctx;
        let r = e * 0x1000;
        let i = n - 2;
        let pa = i32::from(io16(io, r + 0x20 + i * 0x10) as i16);
        let pc = i32::from(io16(io, r + 0x24 + i * 0x10) as i16);
        let start = self.affine[e][i];
        let wrap = cnt & (1 << 13) != 0;
        let size = (cnt >> 14) as usize;
        let (char_extra, screen_extra) = if e == 0 { (((disp >> 24) & 7) * 0x1_0000, ((disp >> 27) & 7) * 0x1_0000) } else { (0, 0) };
        let char_base = Self::bg_base(e) + char_extra + u32::from((cnt >> 2) & 15) * 0x4000;
        let screen_base = Self::bg_base(e) + screen_extra + u32::from((cnt >> 8) & 31) * 0x800;
        // What the plane is, and its size.
        enum Plane {
            Tiles8,
            Tiles16,
            Bitmap8,
            Bitmap16,
        }
        let (plane, w, h) = match kind {
            1 => (Plane::Tiles8, 128 << size, 128 << size),
            2 if cnt & 0x80 == 0 => (Plane::Tiles16, 128 << size, 128 << size),
            2 => {
                let (w, h) = [(128, 128), (256, 256), (512, 256), (512, 512)][size];
                (if cnt & 4 != 0 { Plane::Bitmap16 } else { Plane::Bitmap8 }, w, h)
            }
            _ => {
                let (w, h) = [(512, 1024), (1024, 512), (512, 256), (512, 512)][size];
                (Plane::Bitmap8, w, h)
            }
        };
        let bitmap_base = Self::bg_base(e) + u32::from((cnt >> 8) & 31) * 0x4000;
        for (sx, px) in out.iter_mut().enumerate() {
            let fx = start.x + pa * sx as i32;
            let fy = start.y + pc * sx as i32;
            let (mut x, mut y) = (fx >> 8, fy >> 8);
            if wrap {
                x = x.rem_euclid(w);
                y = y.rem_euclid(h);
            } else if x < 0 || y < 0 || x >= w || y >= h {
                continue;
            }
            let (x, y) = (x as u32, y as u32);
            let c = match plane {
                Plane::Tiles8 => {
                    let tile = u32::from(self.read8(screen_base + (y / 8) * (w as u32 / 8) + x / 8));
                    let index = self.read8(char_base + tile * 64 + (y % 8) * 8 + x % 8);
                    (index != 0).then(|| rd16(m.pal, e * 0x400 + usize::from(index) * 2))
                }
                Plane::Tiles16 => {
                    let entry = self.read16(screen_base + ((y / 8) * (w as u32 / 8) + x / 8) * 2);
                    let tile = u32::from(entry & 0x3FF);
                    let tx = if entry & 0x400 != 0 { 7 - x % 8 } else { x % 8 };
                    let ty = if entry & 0x800 != 0 { 7 - y % 8 } else { y % 8 };
                    let index = usize::from(self.read8(char_base + tile * 64 + ty * 8 + tx));
                    (index != 0).then(|| self.bg_color(ctx, m, index, usize::from(entry >> 12), true))
                }
                Plane::Bitmap8 => {
                    let index = usize::from(self.read8(bitmap_base + y * w as u32 + x));
                    (index != 0).then(|| rd16(m.pal, e * 0x400 + index * 2))
                }
                Plane::Bitmap16 => {
                    let c = self.read16(bitmap_base + (y * w as u32 + x) * 2);
                    (c & 0x8000 != 0).then_some(c & 0x7FFF)
                }
            };
            if let Some(c) = c {
                *px = c & 0x7FFF;
            }
        }
    }

    fn sprites(&self, e: usize, line: usize, m: &Mem, out: &mut [Option<Px>; W], window: &mut [bool; W]) {
        let io = m.io;
        let disp = io32(io, e * 0x1000);
        let oam = &m.oam[e * 0x400..e * 0x400 + 0x400];
        let obj_base = if e == 0 { 0x0640_0000u32 } else { 0x0660_0000 };
        let one_d = disp & 0x10 != 0;
        let boundary = if one_d { 32u32 << ((disp >> 20) & 3) } else { 32 };
        // Highest priority sprite is the lowest-numbered one, so draw from the back.
        for i in (0..128).rev() {
            let a0 = rd16(oam, i * 8);
            let a1 = rd16(oam, i * 8 + 2);
            let a2 = rd16(oam, i * 8 + 4);
            let affine = a0 & 0x100 != 0;
            if !affine && a0 & 0x200 != 0 {
                continue; // hidden
            }
            let shape = usize::from(a0 >> 14);
            if shape == 3 {
                continue;
            }
            let (w, h) = OBJ_SIZES[shape][usize::from(a1 >> 14)];
            let double = affine && a0 & 0x200 != 0;
            let (bw, bh) = if double { (w * 2, h * 2) } else { (w, h) };
            let mut y = i32::from(a0 & 0xFF);
            if y >= 192 {
                y -= 256;
            }
            let row = line as i32 - y;
            if row < 0 || row >= bh {
                continue;
            }
            let mut x0 = i32::from(a1 & 0x1FF);
            if x0 >= 256 {
                x0 -= 512;
            }
            let mode = (a0 >> 10) & 3;
            let wide = a0 & 0x2000 != 0;
            let tile = u32::from(a2 & 0x3FF);
            let prio = ((a2 >> 10) & 3) as u8;
            let palette = usize::from(a2 >> 12);
            let (pa, pb, pc, pd) = if affine {
                let g = usize::from((a1 >> 9) & 31) * 32;
                let p = |k: usize| i32::from(rd16(oam, g + k * 8 + 6) as i16);
                (p(0), p(1), p(2), p(3))
            } else {
                (256, 0, 0, 256)
            };
            for col in 0..bw {
                let sx = x0 + col;
                if !(0..256).contains(&sx) {
                    continue;
                }
                // Texture coordinates inside the sprite.
                let (tx, ty) = if affine {
                    let (cx, cy) = (col - bw / 2, row - bh / 2);
                    let tx = ((pa * cx + pb * cy) >> 8) + w / 2;
                    let ty = ((pc * cx + pd * cy) >> 8) + h / 2;
                    if tx < 0 || ty < 0 || tx >= w || ty >= h {
                        continue;
                    }
                    (tx, ty)
                } else {
                    let tx = if a1 & 0x1000 != 0 { w - 1 - col } else { col };
                    let ty = if a1 & 0x2000 != 0 { h - 1 - row } else { row };
                    (tx, ty)
                };
                let (tx, ty) = (tx as u32, ty as u32);
                let color = if mode == 3 {
                    // Bitmap sprite: 16-bit pixels.
                    let at = if disp & 0x40 != 0 {
                        obj_base + tile * (128 << ((disp >> 22) & 1)) + (ty * w as u32 + tx) * 2
                    } else {
                        let width = if disp & 0x20 != 0 { 256 } else { 128 };
                        let mask = if disp & 0x20 != 0 { 0x1F } else { 0xF };
                        obj_base + ((tile & mask) * 8 + (tile & !mask) * 64 + ty * width + tx) * 2
                    };
                    let c = self.read16(at);
                    if c & 0x8000 == 0 {
                        continue;
                    }
                    c & 0x7FFF
                } else {
                    let (tcol, trow) = (tx / 8, ty / 8);
                    let bytes_per_tile = if wide { 64 } else { 32 };
                    let tile_at = if one_d {
                        tile * boundary + (trow * (w as u32 / 8) + tcol) * bytes_per_tile
                    } else {
                        let step = if wide { 2 } else { 1 };
                        (tile + trow * 32 + tcol * step) * 32
                    };
                    let index = if wide {
                        usize::from(self.read8(obj_base + tile_at + (ty % 8) * 8 + tx % 8))
                    } else {
                        let b = self.read8(obj_base + tile_at + (ty % 8) * 4 + (tx % 8) / 2);
                        usize::from(if tx & 1 != 0 { b >> 4 } else { b & 15 })
                    };
                    if index == 0 {
                        continue;
                    }
                    if wide && disp & (1 << 31) != 0 {
                        let slot = if e == 0 { self.ext.obj_a } else { self.ext.obj_b };
                        self.ext_color(slot, palette * 256 + index).unwrap_or(0)
                    } else {
                        let i = if wide { index } else { palette * 16 + index };
                        rd16(m.pal, e * 0x400 + 0x200 + i * 2)
                    }
                };
                let sx = sx as usize;
                if mode == 2 {
                    window[sx] = true;
                    continue;
                }
                // Between sprites the lower OAM number always wins, whatever the priority
                // bits say; those bits only rank the winning pixel against backgrounds in
                // compose. Drawing back-to-front, the later (lower-numbered) sprite simply
                // overwrites, carrying its own priority and semi flag.
                out[sx] = Some(Px { color, layer: 4, prio, semi: mode == 1 });
            }
        }
    }
}

fn blend(a: u16, b: u16, eva: u32, evb: u32) -> u16 {
    let ch = |s: u32| -> u32 {
        let x = (u32::from(a) >> s) & 31;
        let y = (u32::from(b) >> s) & 31;
        ((x * eva + y * evb) / 16).min(31)
    };
    (ch(0) | (ch(5) << 5) | (ch(10) << 10)) as u16
}

fn fade(c: u16, evy: u32, up: bool) -> u16 {
    let ch = |s: u32| -> u32 {
        let x = (u32::from(c) >> s) & 31;
        if up { x + (31 - x) * evy / 16 } else { x - x * evy / 16 }
    };
    (ch(0) | (ch(5) << 5) | (ch(10) << 10)) as u16
}

/// Both screens as one 256×384 image, top screen first. `swap` is POWCNT1 bit 15: engine A
/// shows on the top screen when it is set.
pub fn stacked(gpu: &Gpu, swap: bool) -> Vec<u32> {
    let (top, bottom) = if swap { (&gpu.screens[0], &gpu.screens[1]) } else { (&gpu.screens[1], &gpu.screens[0]) };
    let mut v = Vec::with_capacity(W * H * 2);
    v.extend_from_slice(top);
    v.extend_from_slice(bottom);
    v
}

/// Write both screens (top first) as a PNG.
pub fn save_png(gpu: &Gpu, swap: bool, path: &std::path::Path) -> Result<(), String> {
    let px = stacked(gpu, swap);
    let file = std::fs::File::create(path).map_err(|e| format!("can't create {}: {e}", path.display()))?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), W as u32, (H * 2) as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    let data: Vec<u8> = px.iter().flat_map(|&c| [(c >> 16) as u8, (c >> 8) as u8, c as u8]).collect();
    writer.write_image_data(&data).map_err(|e| e.to_string())
}
