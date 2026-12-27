//! Rust code generation: every function the analysis found becomes a Rust function that calls
//! the same `Cpu::ex_*` methods the interpreter uses, with the decoded instruction as a
//! constant, so the two can't disagree about what an instruction does.
//!
//! Output is a cargo workspace: one library crate per segment (so they compile in parallel)
//! and a `game` binary that lists their function tables and starts the runtime. The generated
//! code holds no art, text or sound: those are read from the ROM at launch.

use crate::analyse::{Analysis, Function, Segment, segments_with};
use crate::arm::{AL, AluIns, AluOp, Ins, Kind, MemIns, MemSize, Offset, Operand, R_ZERO, ShiftOp, decode_arm, decode_thumb};
use crate::decode::Mode;
use crate::rom::{Rom, le16, le32};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::{Path, PathBuf};

pub struct Options {
    /// Folder of the nds-recomp crate, for the generated crates' path dependency.
    pub runtime_crate: PathBuf,
    /// Only these segments (empty: all).
    pub only: Vec<String>,
    pub rom_hash: u64,
    /// The ROM to open when the exe is started without one (double-clicked).
    pub default_rom: Option<String>,
    /// Which recompiler build made it (shown in About).
    pub build: String,
    /// Link with rust-lld (see `rust_lld_available`).
    pub fast_linker: bool,
}

/// The nds-recomp source folder, found at RUN time: the generated workspace uses `nds-core`
/// from it by path, and the folder the builder was *compiled* in is only right on the PC that
/// built it. Looked for next to the running exe and up its parent folders (the folder itself,
/// or an `nds-recomp` folder inside it), then the compile-time folder if it still exists.
pub fn find_runtime_crate() -> Option<PathBuf> {
    let is_it = |d: &Path| std::fs::read_to_string(d.join("Cargo.toml")).is_ok_and(|t| t.contains("name = \"nds-recomp\""));
    if let Ok(exe) = std::env::current_exe()
        && let Some(start) = exe.parent()
    {
        for dir in start.ancestors() {
            if is_it(dir) {
                return Some(dir.to_path_buf());
            }
            let beside = dir.join("nds-recomp");
            if is_it(&beside) {
                return Some(beside);
            }
        }
    }
    Some(PathBuf::from(env!("CARGO_MANIFEST_DIR"))).filter(|p| is_it(p))
}

/// Whether this PC's Rust toolchain includes rust-lld (it normally does).
pub fn rust_lld_available() -> bool {
    std::process::Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()).join("lib/rustlib/x86_64-pc-windows-msvc/bin/rust-lld.exe"))
        .is_some_and(|p| p.exists())
}

pub struct Summary {
    pub crates: usize,
    pub functions: usize,
    pub instructions: usize,
    pub bytes: usize,
}

fn fn_name(f: &Function) -> String {
    format!("f_{:08x}_{}", f.addr, if f.mode == Mode::Thumb { "t" } else { "a" })
}

fn crate_name(seg: &str) -> String {
    format!("seg_{seg}")
}

fn decode_at(seg: &Segment, at: u32, mode: Mode) -> Option<Ins> {
    let o = at.checked_sub(seg.base)? as usize;
    Some(match mode {
        Mode::Arm => decode_arm(le32(&seg.data, o)?, at),
        Mode::Thumb => decode_thumb(le16(&seg.data, o)?, le16(&seg.data, o + 2), at),
    })
}

/// Register `n` as read by the instruction at `at` (r15 is a constant: the instruction's
/// address plus 8 in ARM state, plus 4 in Thumb state).
fn reg(n: u8, at: u32, thumb: bool) -> String {
    match n {
        15 => format!("{:#x}u32", at.wrapping_add(if thumb { 4 } else { 8 })),
        R_ZERO => "0u32".into(),
        _ => format!("c.r[{n}]"),
    }
}

/// A shifted register as Rust: (value, shifter carry-out if it differs from the C flag).
fn shifted(x: &str, shift: ShiftOp, n: u8) -> (String, Option<String>) {
    match (shift, n) {
        (ShiftOp::Lsl, 0) => (x.into(), None),
        (ShiftOp::Lsl, n) => (format!("({x} << {n})"), Some(format!("(({x} >> {}) & 1 != 0)", 32 - u32::from(n)))),
        (ShiftOp::Lsr, 32) => ("0u32".into(), Some(format!("({x} >> 31 != 0)"))),
        (ShiftOp::Lsr, n) => (format!("({x} >> {n})"), Some(format!("(({x} >> {}) & 1 != 0)", n - 1))),
        (ShiftOp::Asr, 32) => (format!("((({x}) as i32 >> 31) as u32)"), Some(format!("({x} >> 31 != 0)"))),
        (ShiftOp::Asr, n) => (format!("((({x}) as i32 >> {n}) as u32)"), Some(format!("(({x} >> {}) & 1 != 0)", n - 1))),
        (ShiftOp::Ror, n) => (format!("{x}.rotate_right({n})"), Some(format!("(({x} >> {}) & 1 != 0)", n - 1))),
    }
}

/// Straight Rust for a data-processing instruction, or `None` to use the shared method.
fn fast_alu(a: &AluIns, at: u32, thumb: bool) -> Option<String> {
    use AluOp::*;
    if a.rd == 15 {
        return None; // writes the PC: keep the shared jump handling
    }
    let mut code = String::from("{ ");
    let (b, carry) = match a.op2 {
        Operand::Imm { value, carry } => (format!("{value:#x}u32"), carry.map(|c| c.to_string())),
        Operand::Reg { rm, shift, amount } => {
            let _ = write!(code, "let x = {}; ", reg(rm, at, thumb));
            shifted("x", shift, amount)
        }
        Operand::Rrx { rm } => {
            let _ = write!(code, "let x = {}; ", reg(rm, at, thumb));
            ("((u32::from(c.c) << 31) | (x >> 1))".into(), Some("(x & 1 != 0)".into()))
        }
        Operand::RegShift { .. } => return None,
    };
    let _ = write!(code, "let b: u32 = {b}; let a: u32 = {}; ", reg(a.rn, at, thumb));
    let logical = matches!(a.op, And | Tst | Eor | Teq | Orr | Bic | Mov | Mvn);
    if logical {
        if a.s && let Some(cy) = &carry {
            // The shifter's carry must be taken before the result overwrites a source.
            let _ = write!(code, "let sc: bool = {cy}; ");
        }
        let expr = match a.op {
            And | Tst => "a & b",
            Eor | Teq => "a ^ b",
            Orr => "a | b",
            Bic => "a & !b",
            Mov => "b",
            _ => "!b",
        };
        let _ = write!(code, "let _ = a; let res: u32 = {expr}; ");
        if a.s {
            code.push_str("c.n = res >> 31 != 0; c.z = res == 0; ");
            if carry.is_some() {
                code.push_str("c.c = sc; ");
            }
        }
    } else if a.s {
        let call = match a.op {
            Sub | Cmp => "Cpu::add_flags(a, !b, true)",
            Rsb => "Cpu::add_flags(b, !a, true)",
            Add | Cmn => "Cpu::add_flags(a, b, false)",
            Adc => "Cpu::add_flags(a, b, c.c)",
            Sbc => "Cpu::add_flags(a, !b, c.c)",
            _ => "Cpu::add_flags(b, !a, c.c)",
        };
        let _ = write!(code, "let (res, cf, vf) = {call}; c.n = res >> 31 != 0; c.z = res == 0; c.c = cf; c.v = vf; ");
    } else {
        let expr = match a.op {
            Sub | Cmp => "a.wrapping_sub(b)",
            Rsb => "b.wrapping_sub(a)",
            Add | Cmn => "a.wrapping_add(b)",
            Adc => "a.wrapping_add(b).wrapping_add(u32::from(c.c))",
            Sbc => "a.wrapping_sub(b).wrapping_sub(u32::from(!c.c))",
            _ => "b.wrapping_sub(a).wrapping_sub(u32::from(!c.c))",
        };
        let _ = write!(code, "let res: u32 = {expr}; ");
    }
    if a.op.is_test() {
        code.push_str("let _ = res; ");
    } else {
        let _ = write!(code, "c.r[{}] = res; ", a.rd);
    }
    code.push('}');
    Some(code)
}

/// Straight Rust for a simple load or store (`[rn, #imm]` or `[rn, rm, lsl #n]`, no write-back),
/// or `None` to use the shared method. With `arm7` set, stores always return `None`: the shared
/// `ex_mem` checks `bus.halt_request` (a HALTCNT sleep request) after every store, and the fast
/// path does not, so a recompiled ARM7 store must go through `ex_mem` to halt at the right
/// instruction (A2). ARM7 loads stay fast.
fn fast_mem(m: &MemIns, at: u32, thumb: bool, arm7: bool) -> Option<String> {
    if !m.pre || m.wback || m.size == MemSize::Dword || m.rd == 15 || (arm7 && !m.load) {
        return None;
    }
    let off = match m.off {
        Offset::OffImm(v) => format!("{v:#x}u32"),
        Offset::OffReg { rm, shift: ShiftOp::Lsl, amount } => format!("({} << {amount})", reg(rm, at, thumb)),
        _ => return None,
    };
    let op = if m.up { "wrapping_add" } else { "wrapping_sub" };
    let addr = format!("let addr = {}.{op}({off}); ", reg(m.rn, at, thumb));
    let rd = m.rd;
    let body = match (m.load, m.size) {
        (true, MemSize::Word) => format!("c.r[{rd}] = c.bus.read32(addr).rotate_right((addr & 3) * 8);"),
        (true, MemSize::Byte) => format!("c.r[{rd}] = u32::from(c.bus.read8(addr));"),
        (true, MemSize::Half) => format!("c.r[{rd}] = u32::from(c.bus.read16(addr));"),
        (true, MemSize::SByte) => format!("c.r[{rd}] = c.bus.read8(addr) as i8 as i32 as u32;"),
        (true, MemSize::SHalf) => format!("c.r[{rd}] = c.bus.read16(addr) as i16 as i32 as u32;"),
        (false, MemSize::Word) => format!("let v = c.r[{rd}]; c.bus.write32(addr, v);"),
        (false, MemSize::Byte) => format!("let v = c.r[{rd}] as u8; c.bus.write8(addr, v);"),
        _ => format!("let v = c.r[{rd}] as u16; c.bus.write16(addr, v);"),
    };
    Some(format!("{{ {addr}{body} }}"))
}

/// The statement for one instruction: `true` from an `ex_*` method means the PC moved. `tick`
/// is the CPU's time per instruction (1 for the ARM9, 2 for the ARM7: `Cpu::tick`).
fn emit_ins(out: &mut String, ins: &Ins, at: u32, thumb: bool, tick: u64) {
    // The common forms as straight Rust (they never move the PC).
    let fast = match &ins.kind {
        Kind::Alu(a) => fast_alu(a, at, thumb),
        Kind::Mem(m) => fast_mem(m, at, thumb, tick == 2),
        _ => None,
    };
    if let Some(code) = fast {
        if ins.cond == AL {
            let _ = writeln!(out, "c.bus.now += {tick}; {code}");
        } else {
            let _ = writeln!(out, "c.bus.now += {tick}; if c.cond({}) {code}", ins.cond);
        }
        return;
    }
    let call = match &ins.kind {
        Kind::Alu(a) => format!("c.ex_alu(&{a:?}, {at:#x})"),
        Kind::Mul(m) => format!("c.ex_mul(&{m:?}, {at:#x})"),
        Kind::MulLong(m) => format!("c.ex_mul_long(&{m:?}, {at:#x})"),
        Kind::HalfMul(m) => format!("c.ex_half_mul(&{m:?}, {at:#x})"),
        Kind::Q(m) => format!("c.ex_q(&{m:?}, {at:#x})"),
        Kind::Clz(m) => format!("c.ex_clz(&{m:?}, {at:#x})"),
        Kind::Mrs(m) => format!("c.ex_mrs(&{m:?}, {at:#x})"),
        Kind::Msr(m) => format!("c.ex_msr(&{m:?}, {at:#x})"),
        Kind::Mem(m) => format!("c.ex_mem(&{m:?}, {at:#x})"),
        Kind::Block(b) => format!("c.ex_block(&{b:?}, {at:#x})"),
        Kind::Swp(s) => format!("c.ex_swp(&{s:?}, {at:#x})"),
        Kind::Branch(b) => format!("c.ex_branch(&{b:?}, {at:#x})"),
        Kind::Bx(b) => format!("c.ex_bx(&{b:?}, {at:#x})"),
        Kind::Swi(s) => format!("c.ex_swi(&{s:?}, {at:#x})"),
        Kind::Cp(p) => format!("c.ex_cp(&{p:?}, {at:#x})"),
        Kind::Nop => {
            let _ = writeln!(out, "c.bus.now += {tick};");
            return;
        }
        Kind::Undef => format!("c.ex_undef({at:#x})"),
    };
    // Branches and PC-relative jump tables stay in this function; any other jump (returns,
    // jumps through registers) goes back to the caller's dispatch loop, so a recursive call
    // never carries on running its caller's code inside the callee's frame.
    let local = match &ins.kind {
        Kind::Branch(_) => true,
        Kind::Alu(a) => a.rn == 15,
        Kind::Mem(m) => m.rn == 15,
        _ => false,
    };
    let then = if local { "continue" } else { "return" };
    let _ = write!(out, "c.bus.now += {tick}; ");
    if ins.cond == AL {
        let _ = writeln!(out, "if {call} {{ {then}; }}");
    } else {
        let _ = writeln!(out, "if c.cond({}) && {call} {{ {then}; }}", ins.cond);
    }
}

/// One function: a loop that dispatches on the PC to the straight-line run starting there.
fn emit_function(out: &mut String, f: &Function, seg: &Segment, tick: u64) -> usize {
    let body: BTreeMap<u32, u8> = f.body.iter().copied().collect();
    let labels: BTreeSet<u32> = f.labels.iter().copied().collect();
    let thumb = f.mode == Mode::Thumb;
    let _ = writeln!(out, "pub fn {}(c: &mut Cpu) {{", fn_name(f));
    let _ = writeln!(out, "    loop {{");
    let _ = writeln!(out, "        if c.stopping || c.unwind || c.t != {thumb} {{ return; }}");
    let _ = writeln!(out, "        match c.pc {{");
    let mut count = 0;
    for &label in &labels {
        let _ = writeln!(out, "            {label:#x} => {{");
        let mut at = label;
        loop {
            let Some(ins) = decode_at(seg, at, f.mode) else {
                let _ = writeln!(out, "                c.pc = {at:#x}; continue;");
                break;
            };
            out.push_str("                ");
            emit_ins(out, &ins, at, thumb, tick);
            count += 1;
            if ins.cond == AL && ins.ends_block() {
                out.push_str("                continue;\n");
                break;
            }
            let next = at.wrapping_add(u32::from(ins.len));
            if labels.contains(&next) || !body.contains_key(&next) {
                let _ = writeln!(out, "                c.pc = {next:#x}; continue;");
                break;
            }
            at = next;
        }
        let _ = writeln!(out, "            }}");
    }
    let _ = writeln!(out, "            _ => return,");
    let _ = writeln!(out, "        }}");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "}}\n");
    count
}

/// Rust per generated crate (bytes). Smaller pieces spread the compile over more cores; much
/// smaller ones add per-crate overhead.
const CHUNK: usize = 3_000_000;

// Generated code is never edited by hand: no lints (formatting thousands of warnings is slow).
const PRELUDE: &str = "#![allow(warnings, clippy::all)]
// Generated by nds-recomp from a ROM. It contains translated game code: keep it private.
use nds_core::arm::{*, AluOp::*, ShiftOp::*, Operand::*, MemSize::*, Offset::*, HalfMulOp::*, QOp::*};
use nds_core::cpu::Cpu;
use nds_core::runtime::FnDef;
";

fn write_bytes(path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
    }
    if std::fs::read(path).ok().as_deref() == Some(data) {
        return Ok(());
    }
    std::fs::write(path, data).map_err(|e| format!("can't write {}: {e}", path.display()))
}

/// Build settings for the generated program (see the comments in the text).
pub const HARDENING: &str = r#"# Written by nds-recomp. Hardening for the built program:
# - crt-static: the C runtime is built in, so no Visual C++ Redistributable has to be installed.
# - /DEPENDENTLOADFLAG:0x800: Windows loads the program's DLLs from System32 only, so a DLL
#   dropped next to the exe can never be loaded in place of a system one ("DLL planting").
[target.x86_64-pc-windows-msvc]
rustflags = ["-C", "target-feature=+crt-static", "-C", "link-arg=/DEPENDENTLOADFLAG:0x800"]
"#;

/// Proof that `HARDENING` reached the built program: cargo lets environment variables and
/// config files elsewhere override the generated `.cargo/config.toml`, so the exe itself is
/// checked - crt-static means none of the dynamic C runtime's DLLs may be imported, and
/// /DEPENDENTLOADFLAG:0x800 writes 0x800 into the load-config directory's DependentLoadFlags.
pub fn verify_hardened(pe: &[u8]) -> Result<(), String> {
    let u16_at = |at: usize| pe.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]])).ok_or_else(|| format!("the file ends before {:#x}", at + 2));
    let u32_at = |at: usize| pe.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).ok_or_else(|| format!("the file ends before {:#x}", at + 4));
    if u16_at(0)? != 0x5a4d {
        return Err("it has no MZ header".into());
    }
    let pe_at = u32_at(0x3c)? as usize;
    if u32_at(pe_at)? != 0x4550 {
        return Err("it has no PE signature".into());
    }
    let opt = pe_at + 24;
    if u16_at(opt)? != 0x20b {
        return Err("it isn't a 64-bit program".into());
    }
    let dirs = u32_at(opt + 108)? as usize;
    let dir = |i: usize| if i < dirs { u32_at(opt + 112 + i * 8) } else { Ok(0) };
    // Where an address in the loaded program (RVA) sits in the file, via the section headers.
    let sections = u16_at(pe_at + 6)? as usize;
    let shdr = opt + u16_at(pe_at + 20)? as usize;
    let file_at = |rva: u32| -> Result<usize, String> {
        for s in 0..sections {
            let h = shdr + s * 40;
            let va = u32_at(h + 12)?;
            if rva >= va && rva - va < u32_at(h + 8)?.max(u32_at(h + 16)?) {
                return Ok((u32_at(h + 20)? + (rva - va)) as usize);
            }
        }
        Err(format!("address {rva:#x} is outside every section"))
    };
    let imports = dir(1)?;
    if imports != 0 {
        let mut d = file_at(imports)?;
        loop {
            let name = u32_at(d + 12)?; // IMAGE_IMPORT_DESCRIPTOR.Name; 0 ends the list
            if name == 0 {
                break;
            }
            let dll: String = pe.get(file_at(name)?..).unwrap_or(&[]).iter().take_while(|&&b| b != 0).take(64).map(|b| b.to_ascii_lowercase() as char).collect();
            if ["vcruntime", "msvcp", "api-ms-win-crt-", "ucrtbase"].iter().any(|p| dll.starts_with(p)) {
                return Err(format!("the C runtime isn't built in (it imports {dll})"));
            }
            d += 20;
        }
    }
    let cfg = dir(10)?;
    if cfg == 0 {
        return Err("it has no load-config directory, so DLLs aren't restricted to System32".into());
    }
    let at = file_at(cfg)?;
    if u32_at(at)? < 80 || u16_at(at + 78)? & 0x800 == 0 {
        return Err("its DLLs aren't restricted to System32 (DependentLoadFlags lost)".into());
    }
    Ok(())
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
    }
    // Leave unchanged files alone so cargo doesn't rebuild them.
    if std::fs::read_to_string(path).ok().as_deref() == Some(text) {
        return Ok(());
    }
    std::fs::write(path, text).map_err(|e| format!("can't write {}: {e}", path.display()))
}

/// Write the workspace. `arm7`: the sound processor's captured code and its analysis (see
/// `arm7code`), translated into its own crates (names starting `a7_`) with the ARM7's timing.
pub fn generate(
    rom: &Rom,
    extras: &[crate::harvest::Extra],
    analysis: &Analysis,
    arm7: Option<(&[crate::harvest::Extra], &Analysis)>,
    out: &Path,
    opts: &Options,
) -> Result<Summary, String> {
    let mut segs = segments_with(rom, extras);
    let mut by_seg: BTreeMap<String, Vec<&Function>> = BTreeMap::new();
    for f in &analysis.functions {
        if f.suspect || (!opts.only.is_empty() && !opts.only.contains(&f.segment)) {
            continue;
        }
        by_seg.entry(f.segment.clone()).or_default().push(f);
    }
    // Recorded code (ARM9 run-time code, ARM7 snapshots) keeps its bytes in its crate.
    let mut recorded: Vec<&crate::harvest::Extra> = extras.iter().collect();
    if let Some((code7, a7)) = arm7 {
        segs.extend(crate::arm7code::segments(code7));
        recorded.extend(code7.iter());
        for f in &a7.functions {
            if f.suspect || (!opts.only.is_empty() && !opts.only.contains(&f.segment)) {
                continue;
            }
            by_seg.entry(f.segment.clone()).or_default().push(f);
        }
    }
    let runtime = opts.runtime_crate.display().to_string().replace('\\', "/");
    let mut summary = Summary { crates: 0, functions: 0, instructions: 0, bytes: 0 };
    let mut members = Vec::new();
    // Which crate holds each recorded segment's bytes (its first chunk).
    let mut data_crate: BTreeMap<String, String> = BTreeMap::new();
    for (name, funcs) in &by_seg {
        let Some(seg) = segs.iter().find(|s| &s.name == name) else { continue };
        // Each function's Rust and table entry, then cut into crates of about CHUNK bytes:
        // the compiler checks each crate on one core, so even pieces keep every core busy.
        // Functions never refer to each other directly (calls go through `Cpu::call`), so
        // where the cuts fall changes nothing in the program.
        let tick = if name.starts_with(crate::arm7code::PREFIX) { 2 } else { 1 };
        let mut pieces: Vec<(String, String)> = Vec::new();
        for f in funcs {
            let mut code = String::new();
            summary.instructions += emit_function(&mut code, f, seg, tick);
            let start = f.body.first().map_or(f.addr, |b| b.0);
            let end = f.body.last().map_or(f.addr, |b| b.0 + u32::from(b.1));
            let labels: Vec<String> = f.labels.iter().map(|l| format!("{l:#x}")).collect();
            let entry = format!(
                "    FnDef {{ addr: {:#x}, thumb: {}, seg: {name:?}, start: {start:#x}, end: {end:#x}, labels: &[{}], f: {} }},\n",
                f.addr,
                f.mode == Mode::Thumb,
                labels.join(", "),
                fn_name(f)
            );
            pieces.push((code, entry));
        }
        let total: usize = pieces.iter().map(|p| p.0.len()).sum();
        let chunks = total.div_ceil(CHUNK).max(1);
        let per = total.div_ceil(chunks);
        let mut groups: Vec<Vec<(String, String)>> = vec![Vec::new()];
        let mut size = 0;
        for p in pieces {
            if size >= per && groups.len() < chunks {
                groups.push(Vec::new());
                size = 0;
            }
            size += p.0.len();
            if let Some(g) = groups.last_mut() {
                g.push(p);
            }
        }
        for (i, group) in groups.iter().enumerate() {
            let krate = if groups.len() == 1 { crate_name(name) } else { format!("{}_{i:02}", crate_name(name)) };
            let mut code = String::from(PRELUDE);
            let mut table = String::from("\npub static FUNCS: &[FnDef] = &[\n");
            for (c, e) in group {
                code.push_str(c);
                table.push_str(e);
            }
            table.push_str("];\n");
            code.push_str(&table);
            if i == 0
                && let Some(x) = recorded.iter().find(|x| &x.name == name)
            {
                // Recorded code isn't in the ROM: keep its bytes, to check memory against.
                write_bytes(&out.join(&krate).join("data.bin"), &x.data)?;
                let _ = writeln!(code, "\npub static DATA: &[u8] = include_bytes!(\"../data.bin\");\npub const BASE: u32 = {:#x};", x.base);
                data_crate.insert(name.clone(), krate.clone());
            }
            summary.functions += group.len();
            summary.bytes += code.len();
            write(&out.join(&krate).join("src/lib.rs"), &code)?;
            write(
                &out.join(&krate).join("Cargo.toml"),
                &format!(
                    "[package]\nname = \"{krate}\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\nnds-core = {{ path = \"{runtime}/core\" }}\n"
                ),
            )?;
            members.push(krate);
            summary.crates += 1;
        }
    }
    // Crates left from an earlier build with a different split: remove them (generated only).
    if let Ok(read) = std::fs::read_dir(out) {
        for e in read.filter_map(Result::ok) {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with("seg_") && !members.contains(&n) && e.path().is_dir() {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    let deps: String = members.iter().map(|m| format!("{m} = {{ path = \"../{m}\" }}\n")).collect();
    write(
        &out.join("game/Cargo.toml"),
        &format!(
            "[package]\nname = \"game\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\nnds-recomp = {{ path = \"{runtime}\" }}\n{deps}"
        ),
    )?;
    // The program's icon (Project Scars of Time), put in by a small build script.
    write_bytes(&out.join("game/icon.ico"), include_bytes!("../assets/icon.ico"))?;
    write(
        &out.join("game/build.rs"),
        &format!("// Written by nds-recomp: puts the icon into the program.\n{}\nfn main() {{\n    embed_icon(std::path::Path::new(\"icon.ico\"));\n}}\n", include_str!("../assets/icon_build.rs")),
    )?;
    let tables: Vec<String> = members.iter().map(|m| format!("{m}::FUNCS")).collect();
    let extra_list: Vec<String> = recorded
        .iter()
        .filter_map(|x| data_crate.get(&x.name).map(|k| format!("({:?}, {k}::BASE, {k}::DATA)", x.name)))
        .collect();
    write(
        &out.join("game/src/main.rs"),
        &format!(
            "// Generated by nds-recomp. Run: game [rom.nds] [--interp] [--frames N] [--save F]\n// A windowed program: no console window opens when it is double-clicked.\n#![windows_subsystem = \"windows\"]\nstatic TABLES: nds_recomp::runtime::Tables = &[{}];\nstatic EXTRAS: nds_recomp::runtime::Extras = &[{}];\n\nfn main() -> std::process::ExitCode {{\n    nds_recomp::runtime::game_main(TABLES, EXTRAS, {:#x}, {:?}, {:?})\n}}\n",
            tables.join(", "),
            extra_list.join(", "),
            opts.rom_hash,
            opts.default_rom,
            opts.build
        ),
    )?;
    // Experiment aid: NDS_RECOMP_GEN_OPT_LEVEL sets the generated crates' optimisation level
    // (to measure build time against game speed); normal builds use 2.
    let gen_opt = std::env::var("NDS_RECOMP_GEN_OPT_LEVEL").ok().filter(|v| ["0", "1", "2", "3", "s"].contains(&v.as_str()));
    let mut all = members.clone();
    all.push("game".into());
    let list: Vec<String> = all.iter().map(|m| format!("\"{m}\"")).collect();
    write(
        &out.join("Cargo.toml"),
        &format!(
            "[workspace]\nresolver = \"3\"\nmembers = [{}]\n\n[profile.release]\nopt-level = {}\ncodegen-units = 16\ndebug = false\nincremental = false\n{}",
            list.join(", "),
            gen_opt.as_deref().unwrap_or("2"),
            // The runtime keeps its own level when the generated code's is changed.
            if gen_opt.is_some() { "\n[profile.release.package.nds-core]\nopt-level = 2\n[profile.release.package.nds-recomp]\nopt-level = 2\n[profile.release.package.game]\nopt-level = 2\n" } else { "" }
        ),
    )?;
    write(&out.join(".gitignore"), "target/\n")?;
    std::fs::create_dir_all(out.join(".cargo")).map_err(|e| format!("can't create {}: {e}", out.join(".cargo").display()))?;
    // Rust's own linker (rust-lld) when the toolchain has it: much faster than Microsoft's for
    // a program this size, with the same hardening flags (checked: static CRT, load flag).
    let config = if opts.fast_linker { HARDENING.replace("[target.x86_64-pc-windows-msvc]\n", "[target.x86_64-pc-windows-msvc]\nlinker = \"rust-lld\"\n") } else { HARDENING.to_string() };
    write(&out.join(".cargo/config.toml"), &config)?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    /// A minimal PE32+: one section mapping RVA 0x1000..0x1200 to file 0x200..0x400, a
    /// load-config there (DependentLoadFlags = `dlf`) and one import (`dll`, nul-terminated).
    fn pe(dll: &[u8], dlf: u16) -> Vec<u8> {
        let mut p = vec![0u8; 0x400];
        p[0] = b'M';
        p[1] = b'Z';
        p[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        p[0x40..0x44].copy_from_slice(b"PE\0\0");
        p[0x46..0x48].copy_from_slice(&1u16.to_le_bytes()); // one section
        p[0x54..0x56].copy_from_slice(&240u16.to_le_bytes()); // optional header size
        p[0x58..0x5a].copy_from_slice(&0x20bu16.to_le_bytes()); // PE32+
        p[0xc4..0xc8].copy_from_slice(&16u32.to_le_bytes()); // data directories
        p[0xd0..0xd4].copy_from_slice(&0x1100u32.to_le_bytes()); // imports: RVA, size
        p[0xd4..0xd8].copy_from_slice(&40u32.to_le_bytes());
        p[0x118..0x11c].copy_from_slice(&0x1000u32.to_le_bytes()); // load config: RVA, size
        p[0x11c..0x120].copy_from_slice(&0x140u32.to_le_bytes());
        p[0x150..0x154].copy_from_slice(&0x200u32.to_le_bytes()); // section: virtual size,
        p[0x154..0x158].copy_from_slice(&0x1000u32.to_le_bytes()); // address, raw size, raw at
        p[0x158..0x15c].copy_from_slice(&0x200u32.to_le_bytes());
        p[0x15c..0x160].copy_from_slice(&0x200u32.to_le_bytes());
        p[0x200..0x204].copy_from_slice(&0x140u32.to_le_bytes()); // load config Size
        p[0x24e..0x250].copy_from_slice(&dlf.to_le_bytes()); // DependentLoadFlags
        p[0x30c..0x310].copy_from_slice(&0x1180u32.to_le_bytes()); // import descriptor's Name
        p[0x380..0x380 + dll.len()].copy_from_slice(dll);
        p
    }

    #[test]
    fn hardened_pe_passes() {
        assert_eq!(super::verify_hardened(&pe(b"KERNEL32.dll\0", 0x800)), Ok(()));
    }

    #[test]
    fn dynamic_crt_import_fails() {
        let e = super::verify_hardened(&pe(b"VCRUNTIME140.dll\0", 0x800)).unwrap_err();
        assert!(e.contains("vcruntime140.dll"), "{e}");
    }

    #[test]
    fn missing_dependent_load_flag_fails() {
        let e = super::verify_hardened(&pe(b"KERNEL32.dll\0", 0)).unwrap_err();
        assert!(e.contains("System32"), "{e}");
    }

    #[test]
    fn short_or_odd_files_error_not_panic() {
        assert!(super::verify_hardened(&[]).is_err());
        assert!(super::verify_hardened(b"MZ").is_err());
        assert!(super::verify_hardened(&pe(b"KERNEL32.dll\0", 0x800)[..0x100]).is_err());
    }
}
