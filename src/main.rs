//! `nds-recomp`: static recompiler for Nintendo DS ROMs.
//!
//! Milestone 1 commands:
//!   nds-recomp info <rom.nds>
//!   nds-recomp analyse <rom.nds> [--json <out.json>]
//!   nds-recomp dump <rom.nds> <folder>     write the decompressed ARM9, autoloads and overlays

use nds_recomp::{analyse, report, rom::Rom};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "usage:
  nds-recomp info <rom.nds>
  nds-recomp analyse <rom.nds> [--json <out.json>]
  nds-recomp dump <rom.nds> <folder>
  nds-recomp replay <rom.nds> <report folder>   run a recorded session again (interpreter)
  nds-recomp analyse7 <rom.nds>   capture and map the sound processor's (ARM7's) code
  nds-recomp run <rom.nds> [--frames N] [--trace] [--save <file>] [--screenshot <png>] [--press A-B:keys] [--touch A-B:x,y] [--dump-ram <file>]   interpreter only
  nds-recomp disasm <rom.nds> <segment> <hex address> [count] [--thumb]
  nds-recomp disasm-raw <file> <hex base> <hex address> [count] [--thumb]
  nds-recomp gen <rom.nds> <out folder> [--only seg1,seg2] [--harvest-dir <dir>]   write the recompiled game as Rust
  nds-recomp play <rom.nds> [--save <file>]   play in a window on the interpreter alone
  nds-recomp build <rom.nds> [--out <folder>] [--timings] [--progress] [--allow-online] [--no-play-code] [--verify] [--jobs N] [--normal-priority]   recompile the game into a Windows .exe, in one step";

fn load(path: &Path) -> Result<Rom, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
    Rom::parse(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

fn run(args: &[String]) -> Result<(), String> {
    let cmd = args.first().map(String::as_str).ok_or(USAGE)?;
    let rom_path = PathBuf::from(args.get(1).ok_or(USAGE)?);
    match cmd {
        "info" => {
            print!("{}", report::info(&load(&rom_path)?));
        }
        "analyse" | "analyze" => {
            let rom = load(&rom_path)?;
            let json = match args.get(2).map(String::as_str) {
                Some("--json") => Some(PathBuf::from(args.get(3).ok_or(USAGE)?)),
                Some(other) => return Err(format!("unknown option {other}\n{USAGE}")),
                None => None,
            };
            print!("{}", report::info(&rom));
            println!();
            let a = analyse::analyse(&rom);
            print!("{}", report::analysis(&a));
            if let Some(path) = json {
                let text = serde_json::to_string_pretty(&a).map_err(|e| e.to_string())?;
                std::fs::write(&path, text).map_err(|e| format!("can't write {}: {e}", path.display()))?;
                println!("Details written to {}", path.display());
            }
        }
        "replay" => {
            let bytes = std::fs::read(&rom_path).map_err(|e| format!("can't read {}: {e}", rom_path.display()))?;
            let folder = PathBuf::from(args.get(2).ok_or(USAGE)?);
            let hash = nds_recomp::runtime::fnv(&bytes, nds_recomp::runtime::FNV_START);
            let out = nds_recomp::runtime::run_on_big_stack(move || {
                let mut cpu = nds_recomp::runtime::boot_with(bytes, &[], &[], true)?;
                nds_recomp::runtime::replay(&mut cpu, &folder, hash)
            })?;
            print!("{out}");
        }
        "analyse7" => {
            let bytes = std::fs::read(&rom_path).map_err(|e| format!("can't read {}: {e}", rom_path.display()))?;
            let rom = Rom::parse(&bytes).map_err(|e| e.to_string())?;
            let started = std::time::Instant::now();
            let code7 = nds_recomp::runtime::run_on_big_stack(move || nds_recomp::arm7code::capture(&bytes, 1300))?;
            println!("Captured in {:.1} s:", started.elapsed().as_secs_f64());
            for x in &code7 {
                println!("  {:<14} {:#010x}  {:>6} bytes, {} block starts seen", x.name, x.base, x.data.len(), x.entries.len());
            }
            let a = nds_recomp::arm7code::analyse(&rom, &code7);
            print!("{}", report::analysis(&a));
        }
        "dump" => {
            let rom = load(&rom_path)?;
            let dir = PathBuf::from(args.get(2).ok_or(USAGE)?);
            std::fs::create_dir_all(dir.join("overlays")).map_err(|e| e.to_string())?;
            let write = |name: PathBuf, data: &[u8]| {
                std::fs::write(&name, data).map_err(|e| format!("can't write {}: {e}", name.display()))
            };
            write(dir.join("arm9.bin"), &rom.arm9.image)?;
            write(dir.join("arm7.bin"), &rom.arm7.image)?;
            for seg in analyse::arm9_segments(&rom) {
                let name = match seg.kind {
                    analyse::SegKind::Overlay(id) => dir.join("overlays").join(format!("ov{id:03}.bin")),
                    _ => dir.join(format!("section_{}.bin", seg.name)),
                };
                write(name, &seg.data)?;
            }
            println!("Wrote the decompressed ARM9, ARM7, autoloads and {} overlays to {}", rom.arm9_overlays.len(), dir.display());
        }
        "build" => build(
            &rom_path,
            args.iter().position(|a| a == "--out").and_then(|i| args.get(i + 1)).map(PathBuf::from),
            BuildFlags {
                timings: args.iter().any(|a| a == "--timings"),
                progress: args.iter().any(|a| a == "--progress"),
                allow_online: args.iter().any(|a| a == "--allow-online"),
                no_harvest: args.iter().any(|a| a == "--no-play-code"),
                verify: args.iter().any(|a| a == "--verify"),
                jobs: args.iter().position(|a| a == "--jobs").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()),
                normal_priority: args.iter().any(|a| a == "--normal-priority"),
            },
        )?,
        "gen" => {
            let bytes = std::fs::read(&rom_path).map_err(|e| format!("can't read {}: {e}", rom_path.display()))?;
            let rom = Rom::parse(&bytes).map_err(|e| e.to_string())?;
            let out = PathBuf::from(args.get(2).ok_or(USAGE)?);
            let only: Vec<String> = args
                .iter()
                .position(|a| a == "--only")
                .and_then(|i| args.get(i + 1))
                .map(|l| l.split(',').map(str::to_string).collect())
                .unwrap_or_default();
            let extras = args
                .iter()
                .position(|a| a == "--harvest-dir")
                .and_then(|i| args.get(i + 1))
                .map(|d| nds_recomp::harvest::load(Path::new(d)))
                .unwrap_or_default();
            let a = analyse::analyse_with(&rom, &extras);
            let runtime_crate = nds_recomp::codegen::find_runtime_crate()
                .ok_or("can't find the recompiler's source (the nds-recomp folder): keep this exe next to it")?;
            let opts = nds_recomp::codegen::Options {
                runtime_crate,
                only,
                rom_hash: nds_recomp::runtime::fnv(&bytes, nds_recomp::runtime::FNV_START),
                default_rom: std::fs::canonicalize(&rom_path).ok().map(|p| p.display().to_string()),
                build: format!("{}, built {} UTC", recompiler_commit(), nds_recomp::runtime::utc_stamp()),
                fast_linker: nds_recomp::codegen::rust_lld_available(),
            };
            // The sound processor's code: captured by running the intro (see `arm7code`).
            let code7 = nds_recomp::runtime::run_on_big_stack({
                let bytes = bytes.clone();
                move || nds_recomp::arm7code::capture(&bytes, 1300)
            })?;
            let a7 = nds_recomp::arm7code::analyse(&rom, &code7);
            let s = nds_recomp::codegen::generate(&rom, &extras, &a, Some((&code7, &a7)), &out, &opts)?;
            println!(
                "Wrote {} crates: {} functions, {} instructions, {:.1} MB of Rust, to {}",
                s.crates,
                s.functions,
                s.instructions,
                s.bytes as f64 / 1e6,
                out.display()
            );
            println!("Build it with: cargo build --release --manifest-path {}", out.join("Cargo.toml").display());
        }
        "disasm-raw" => {
            let data = std::fs::read(&rom_path).map_err(|e| e.to_string())?;
            let hex = |i: usize| -> Result<u32, String> {
                u32::from_str_radix(args.get(i).ok_or(USAGE)?.trim_start_matches("0x"), 16).map_err(|e| e.to_string())
            };
            let (base, mut at) = (hex(2)?, hex(3)?);
            let count: u32 = args.get(4).and_then(|c| c.parse().ok()).unwrap_or(32);
            let thumb = args.iter().any(|a| a == "--thumb");
            for _ in 0..count {
                let o = at.wrapping_sub(base) as usize;
                let ins = if thumb {
                    nds_recomp::arm::decode_thumb(nds_recomp::rom::le16(&data, o).ok_or("past the end")?, nds_recomp::rom::le16(&data, o + 2), at)
                } else {
                    nds_recomp::arm::decode_arm(nds_recomp::rom::le32(&data, o).ok_or("past the end")?, at)
                };
                println!("{at:08x}  c{:<2} {:?}", ins.cond, ins.kind);
                at += u32::from(ins.len);
            }
        }
        "disasm" => {
            let rom = load(&rom_path)?;
            let seg_name = args.get(2).ok_or(USAGE)?;
            let addr = u32::from_str_radix(args.get(3).ok_or(USAGE)?.trim_start_matches("0x"), 16).map_err(|e| e.to_string())?;
            let count: u32 = args.get(4).and_then(|c| c.parse().ok()).unwrap_or(32);
            let thumb = args.iter().any(|a| a == "--thumb");
            let segs = analyse::arm9_segments(&rom);
            let seg = segs.iter().find(|s| &s.name == seg_name).ok_or("no such segment")?;
            let mut at = addr;
            for _ in 0..count {
                let o = (at - seg.base) as usize;
                let ins = if thumb {
                    let h = nds_recomp::rom::le16(&seg.data, o).ok_or("past the end")?;
                    nds_recomp::arm::decode_thumb(h, nds_recomp::rom::le16(&seg.data, o + 2), at)
                } else {
                    nds_recomp::arm::decode_arm(nds_recomp::rom::le32(&seg.data, o).ok_or("past the end")?, at)
                };
                let raw = if thumb { format!("{:04x}", nds_recomp::rom::le16(&seg.data, o).unwrap_or(0)) } else { format!("{:08x}", nds_recomp::rom::le32(&seg.data, o).unwrap_or(0)) };
                println!("{at:08x}  {raw:>8}  c{:<2} {:?}", ins.cond, ins.kind);
                at += u32::from(ins.len);
            }
        }
        #[cfg(windows)]
        "play" => {
            let bytes = std::fs::read(&rom_path).map_err(|e| format!("can't read {}: {e}", rom_path.display()))?;
            let title = Rom::parse(&bytes).map(|r| r.title).unwrap_or_default();
            let save = args
                .iter()
                .position(|a| a == "--save")
                .and_then(|i| args.get(i + 1))
                .map(PathBuf::from)
                .or_else(|| Some(rom_path.with_extension("sav")));
            let real7 = !args.iter().position(|a| a == "--arm7").and_then(|i| args.get(i + 1)).is_some_and(|v| v == "hle");
            nds_recomp::window::play(bytes, &[], &[], format!("{title} (interpreter)"), nds_recomp::window::PlayOptions {
                native: false,
                native7: false,
                save,
                real7,
                harvest: None,
                reports: args.iter().position(|a| a == "--report-dir").and_then(|i| args.get(i + 1)).map(PathBuf::from),
                title: title.clone(),
                quit_after: args.iter().position(|a| a == "--quit-after").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()),
            })?;
        }
        "run" => {
            let bytes = std::fs::read(&rom_path).map_err(|e| format!("can't read {}: {e}", rom_path.display()))?;
            let frames = args.iter().position(|a| a == "--frames").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(60);
            let save = args.iter().position(|a| a == "--save").and_then(|i| args.get(i + 1)).map(PathBuf::from);
            let screenshot = args.iter().position(|a| a == "--screenshot").and_then(|i| args.get(i + 1)).map(PathBuf::from);
            let script = nds_recomp::runtime::parse_script(args)?;
            let trace_from = args.iter().position(|a| a == "--trace-from").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(0);
            let real7 = !args.iter().position(|a| a == "--arm7").and_then(|i| args.get(i + 1)).is_some_and(|v| v == "hle");
            let wav = args.iter().position(|a| a == "--wav").and_then(|i| args.get(i + 1)).map(PathBuf::from);
            let frame_times = args.iter().position(|a| a == "--frame-times").and_then(|i| args.get(i + 1)).map(PathBuf::from);
            let harvest = args.iter().position(|a| a == "--harvest").and_then(|i| args.get(i + 1)).map(PathBuf::from);
            let opts = nds_recomp::runtime::RunOptions { frames, save, screenshot, script, trace_from, real7, wav, frame_times, harvest, native: false, native7: false, trace: args.iter().any(|a| a == "--trace"), progress: false, frame_by_frame: false };
            let dump_ram = args.iter().position(|a| a == "--dump-ram").and_then(|i| args.get(i + 1)).cloned();
            let out = nds_recomp::runtime::run_on_big_stack(move || -> Result<String, String> {
                let mut cpu = nds_recomp::runtime::boot_with(bytes, &[], &[], opts.real7)?;
                let out = nds_recomp::runtime::run(&mut cpu, &opts);
                if let Some(path) = dump_ram {
                    std::fs::write(&path, &cpu.bus.main).map_err(|e| e.to_string())?;
                    std::fs::write(format!("{path}.dtcm"), &cpu.bus.dtcm).map_err(|e| e.to_string())?;
                    std::fs::write(format!("{path}.wram7"), &cpu.bus.hw7.wram).map_err(|e| e.to_string())?;
                    std::fs::write(format!("{path}.wram"), &cpu.bus.wram).map_err(|e| e.to_string())?;
                    for (bank, data) in "abcdefghi".chars().zip(cpu.bus.gpu.banks()) {
                        std::fs::write(format!("{path}.vram_{bank}"), data).map_err(|e| e.to_string())?;
                    }
                }
                Ok(out)
            })?;
            print!("{out}");
        }
        _ => return Err(format!("unknown command {cmd}\n{USAGE}")),
    }
    Ok(())
}

/// ROM in, exe out: analyse, generate the Rust, compile it, and put the program beside the ROM.
/// Options for `build`.
struct BuildFlags {
    /// Write cargo's timing chart.
    timings: bool,
    /// Print `@progress <step> <done> <total>` lines for the builder window.
    progress: bool,
    /// Let cargo download crates missing from this PC's cache (off: offline only).
    allow_online: bool,
    /// Leave out the code recorded while the game was played (the harvest folder).
    no_harvest: bool,
    /// After building: recompiled must equal interpreted on a short headless run.
    verify: bool,
    /// Compile with at most this many processes (default: every core).
    jobs: Option<u32>,
    /// Compile at normal priority (default: below normal, so the PC stays responsive).
    normal_priority: bool,
}

/// A progress line for the builder window (`--progress`): step 1-6, done of total.
fn progress(on: bool, step: u32, done: u64, total: u64) {
    if on {
        println!("@progress {step} {done} {total}");
    }
}

fn build(rom_path: &Path, out: Option<PathBuf>, flags: BuildFlags) -> Result<(), String> {
    let (timings, show) = (flags.timings, flags.progress);
    let started = std::time::Instant::now();
    let bytes = std::fs::read(rom_path).map_err(|e| format!("can't read {}: {e}", rom_path.display()))?;
    let rom = Rom::parse(&bytes).map_err(|e| format!("{}: {e}", rom_path.display()))?;
    let stem = rom_path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "game".into());
    let dir = rom_path.parent().map(Path::to_path_buf).unwrap_or_default();
    let out = out.unwrap_or_else(|| dir.join(format!("{stem} (native)")));
    let source = out.join("source");
    // Code the game builds while running isn't in the ROM: play the intro to record it, and
    // add whatever the game recorded while being played (its harvest folder).
    let harvest_dir = out.join("harvest");
    // The generated workspace uses `nds-core` by path: find the source now, before the long
    // intro run, so a moved checkout or a copied builder exe stops with a clear message up
    // front instead of a raw cargo error at step 4.
    let runtime_crate = nds_recomp::codegen::find_runtime_crate()
        .ok_or("can't find the recompiler's source (the nds-recomp folder): keep this exe next to it")?;
    progress(show, 1, 0, 1);
    println!("1/4  Playing the intro to record code the game creates as it runs ...");
    let code7 = {
        let bytes = bytes.clone();
        let dir = harvest_dir.clone();
        let (report, code7) = nds_recomp::runtime::run_on_big_stack(move || -> Result<(String, Vec<nds_recomp::harvest::Extra>), String> {
            let mut cpu = nds_recomp::runtime::boot_with(bytes, &[], &[], true)?;
            // The same run captures the sound processor's (ARM7's) code (see `arm7code`).
            nds_recomp::arm7code::begin(&mut cpu);
            let opts = nds_recomp::runtime::RunOptions {
                frames: 1300,
                save: None,
                screenshot: None,
                script: Vec::new(),
                trace_from: 0,
                real7: true,
                wav: None,
                frame_times: None,
                harvest: Some(dir),
                native: false,
                native7: false,
                trace: false,
                progress: show,
                frame_by_frame: true,
            };
            let report = nds_recomp::runtime::run(&mut cpu, &opts);
            Ok((report, nds_recomp::arm7code::take(&mut cpu)))
        })?;
        if let Some(line) = report.lines().find(|l| l.starts_with("Recorded")) {
            println!("     {line}");
        }
        code7
    };
    let extras = if flags.no_harvest {
        // Only what the intro run just recorded is kept: start from an empty folder next time.
        Vec::new()
    } else {
        nds_recomp::harvest::load(&harvest_dir)
    };
    progress(show, 2, 0, 1);
    println!("2/4  Studying the code in {} ({} recorded snapshots) ...", rom.title, extras.len());
    let a = analyse::analyse_with(&rom, &extras);
    let a7 = nds_recomp::arm7code::analyse(&rom, &code7);
    println!("     {} functions found, and {} in the sound processor's code", a.functions.len(), a7.functions.len());
    progress(show, 3, 0, 1);
    println!("3/4  Writing it out as Rust ...");
    let opts = nds_recomp::codegen::Options {
        runtime_crate,
        only: Vec::new(),
        rom_hash: nds_recomp::runtime::fnv(&bytes, nds_recomp::runtime::FNV_START),
        default_rom: std::fs::canonicalize(rom_path).ok().map(|p| p.display().to_string()),
        build: format!("{}, built {} UTC", recompiler_commit(), nds_recomp::runtime::utc_stamp()),
        fast_linker: nds_recomp::codegen::rust_lld_available(),
    };
    let s = nds_recomp::codegen::generate(&rom, &extras, &a, Some((&code7, &a7)), &source, &opts)?;
    println!("     {} crates, {} instructions", s.crates, s.instructions);
    progress(show, 4, 0, s.crates as u64 + 60);
    println!("4/4  Compiling for this PC (this takes several minutes the first time) ...");
    // Use the crates already on this PC first; fetch them only if something is missing.
    let cargo = |offline: bool| {
        let mut c = std::process::Command::new("cargo");
        // Run from the source folder so cargo uses its `.cargo/config.toml` (hardening); the
        // manifest path is then relative to that folder.
        c.args(["build", "--release", "--manifest-path", "Cargo.toml"]);
        // The player's environment must not override that config: a global RUSTFLAGS (or a
        // compiler wrapper standing in for rustc) would silently strip the hardening.
        for v in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS", "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"] {
            c.env_remove(v);
        }
        if timings {
            // An HTML chart of where the compile time went: source\target\cargo-timings\.
            c.arg("--timings");
        }
        c.current_dir(&source);
        // How hard the PC works on it; the program built is the same either way.
        if let Some(j) = flags.jobs {
            c.args(["--jobs", &j.max(1).to_string()]);
        }
        // Below-normal priority (default): full speed on an idle PC, but other programs come
        // first.
        #[cfg(windows)]
        if !flags.normal_priority {
            use std::os::windows::process::CommandExt;
            const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x4000;
            c.creation_flags(BELOW_NORMAL_PRIORITY_CLASS);
        }
        if offline {
            c.arg("--offline");
        }
        if !show {
            return c.status().map_err(|e| format!("can't run cargo (is Rust installed?): {e}"));
        }
        // For the builder window: count crates as they finish (cargo's JSON messages on stdout;
        // its own messages stay on stderr).
        c.arg("--message-format=json-render-diagnostics");
        c.stdout(std::process::Stdio::piped());
        let mut child = c.spawn().map_err(|e| format!("can't run cargo (is Rust installed?): {e}"))?;
        let total = s.crates as u64 + 60;
        let mut done = 0u64;
        if let Some(out) = child.stdout.take() {
            use std::io::BufRead;
            for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                if line.contains("\"reason\":\"compiler-artifact\"") {
                    done += 1;
                    progress(true, 4, done.min(total - 1), total);
                }
            }
        }
        child.wait().map_err(|e| format!("cargo: {e}"))
    };
    let mut status = cargo(true)?;
    if !status.success() && flags.allow_online {
        // Only with the player's OK (--allow-online): nothing goes online by itself.
        println!("     Retrying with crates downloaded from the internet (allowed) ...");
        status = cargo(false)?;
    } else if !status.success() {
        println!("     Compiling offline failed. If crates are missing from this PC, building again with --allow-online lets cargo download them.");
    }
    if !status.success() {
        return Err(format!("compiling failed ({status}); the generated source is in {}", source.display()));
    }
    progress(show, 5, 0, 1);
    let exe = out.join(format!("{stem}.exe"));
    let built = source.join("target/release/game.exe");
    // Cargo config files elsewhere on this PC can still override the hardening in the generated
    // `.cargo/config.toml`: prove on the exe itself that it took, or don't ship it.
    let pe = std::fs::read(&built).map_err(|e| format!("can't read the built program {}: {e}", built.display()))?;
    nds_recomp::codegen::verify_hardened(&pe).map_err(|e| {
        format!("the built program lost its hardening: {e}. A RUSTFLAGS setting or a cargo config elsewhere on this PC likely overrode the build flags; remove it and build again. The new program wasn't put in place; the generated source is in {}", source.display())
    })?;
    drop(pe);
    if flags.verify {
        // The same short run (600 frames with a touch) recompiled and interpreted: the game
        // state must be identical, or the build isn't used.
        println!("     Checking: recompiled = interpreted on a short run ...");
        let hash = |interp: bool| -> Result<String, String> {
            let mut c = std::process::Command::new(&built);
            c.arg(rom_path).args(["--frames", "600", "--touch", "400-410:128,150"]);
            if interp {
                c.arg("--interp");
            }
            let o = c.output().map_err(|e| format!("can't run the built program: {e}"))?;
            let text = String::from_utf8_lossy(&o.stdout).into_owned();
            text.lines().find(|l| l.starts_with("State hash")).map(str::to_string).ok_or_else(|| format!("the check run printed no state:\n{text}"))
        };
        let (n, i) = (hash(false)?, hash(true)?);
        if n != i {
            return Err(format!("the check failed: recompiled and interpreted differ ({n} / {i}). The new program wasn't put in place; the generated source is in {}", source.display()));
        }
        println!("     Check passed: {n}");
        progress(show, 5, 1, 2);
    }
    std::fs::copy(&built, &exe).map_err(|e| format!("can't copy the program to {} (is the game still open?): {e}", exe.display()))?;
    // Keep every build, named by when it was made and which recompiler commit made it.
    let commit = recompiler_commit();
    let version = out.join("versions").join(format!("{}-{commit}", nds_recomp::runtime::utc_stamp()));
    std::fs::create_dir_all(&version).map_err(|e| format!("can't create {}: {e}", version.display()))?;
    std::fs::copy(&built, version.join(format!("{stem}.exe"))).map_err(|e| format!("can't keep a copy in {}: {e}", version.display()))?;
    let info = format!("recompiler commit: {commit}\nbuilt (UTC): {}\nROM: {}\n", nds_recomp::runtime::utc_stamp(), rom_path.display());
    std::fs::write(version.join("VERSION.txt"), info).map_err(|e| e.to_string())?;
    // And a second copy on this PC's own disk, outside OneDrive. Only where
    // %USERPROFILE%\Backups\nds-recomp already exists (the owner made it; players haven't),
    // and best-effort: the game is already in place, so a failed backup must not fail the build.
    let backup = std::env::var_os("USERPROFILE")
        .map(|home| PathBuf::from(home).join("Backups").join("nds-recomp"))
        .filter(|root| root.is_dir())
        .map(|root| root.join("builds").join(&stem).join(version.file_name().unwrap_or_default()));
    let backed_up = backup.as_ref().is_some_and(|dir| {
        let copy = || -> Result<(), String> {
            std::fs::create_dir_all(dir).map_err(|e| format!("can't create the backup folder {}: {e}", dir.display()))?;
            for f in [format!("{stem}.exe"), "VERSION.txt".to_string()] {
                std::fs::copy(version.join(&f), dir.join(&f)).map_err(|e| format!("can't back up {f} to {}: {e}", dir.display()))?;
            }
            Ok(())
        };
        match copy() {
            Ok(()) => true,
            Err(e) => {
                println!("     Warning: couldn't back up the build: {e}");
                false
            }
        }
    });
    progress(show, 6, 1, 1);
    println!("\nDone in {:.0} s. Your game: {}", started.elapsed().as_secs_f64(), exe.display());
    println!("This build is also kept in {}", version.display());
    if backed_up && let Some(dir) = &backup {
        println!("and backed up to {}", dir.display());
    }
    println!("Double-click it, or run it with a ROM path. It reads the art, sound and text from the ROM each time it starts.");
    Ok(())
}

/// The recompiler's git commit (short), with `-dirty` when it has uncommitted changes.
fn recompiler_commit() -> String {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(env!("CARGO_MANIFEST_DIR"))
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    match git(&["rev-parse", "--short", "HEAD"]) {
        Some(hash) if git(&["status", "--porcelain"]).is_some_and(|s| !s.is_empty()) => format!("{hash}-dirty"),
        Some(hash) => hash,
        None => "nogit".into(),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Double-clicked (no arguments), or a ROM dropped on it: the builder window.
    #[cfg(windows)]
    if args.is_empty() || (args.len() == 1 && args[0].to_ascii_lowercase().ends_with(".nds")) {
        // The console window Windows opened just for us isn't needed: close it.
        // SAFETY: plain console calls on our own process.
        unsafe {
            use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
            let mut ids = [0u32; 2];
            if GetConsoleProcessList(ids.as_mut_ptr(), 2) == 1 {
                FreeConsole();
            }
        }
        nds_recomp::builder::run(args.first().map(PathBuf::from));
        return ExitCode::SUCCESS;
    }
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
