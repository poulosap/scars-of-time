// Shared by the recompiler's own build.rs and the build.rs written for every generated game:
// put the Project Scars of Time icon (icon.ico) into the program as Windows resource 1, using the
// Windows SDK's resource compiler (rc.exe, part of the C++ build tools). If rc.exe can't be
// found, the program is built without an icon: never a failed build over it.

fn find_rc() -> Option<std::path::PathBuf> {
    if let Some(rc) = std::env::var_os("RC").map(std::path::PathBuf::from).filter(|p| p.exists()) {
        return Some(rc);
    }
    let root = std::env::var_os("ProgramFiles(x86)").map(std::path::PathBuf::from)?.join("Windows Kits").join("10").join("bin");
    let mut versions: Vec<std::path::PathBuf> = std::fs::read_dir(&root).ok()?.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.join("x64").join("rc.exe").exists()).collect();
    versions.sort();
    versions.pop().map(|v| v.join("x64").join("rc.exe"))
}

fn embed_icon(ico: &std::path::Path) {
    println!("cargo:rerun-if-changed={}", ico.display());
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let Some(rc) = find_rc() else {
        println!("cargo:warning=rc.exe (Windows SDK) not found: building without the icon");
        return;
    };
    let Ok(ico) = std::fs::canonicalize(ico) else { return };
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default());
    let script = out.join("icon.rc");
    let path = ico.display().to_string().trim_start_matches(r"\\?\").replace('\\', "\\\\");
    if std::fs::write(&script, format!("1 ICON \"{path}\"\n")).is_err() {
        return;
    }
    let res = out.join("icon.res");
    let ok = std::process::Command::new(rc).arg("/nologo").arg("/fo").arg(&res).arg(&script).status().is_ok_and(|s| s.success());
    if ok {
        println!("cargo:rustc-link-arg-bins={}", res.display());
    } else {
        println!("cargo:warning=rc.exe failed: building without the icon");
    }
}
