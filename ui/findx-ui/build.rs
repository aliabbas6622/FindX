// Embeds assets/findx.ico as the exe's icon resource using the Windows SDK's rc.exe
// (no extra crates). Skipped silently if rc.exe isn't found.
use std::{env, fs, path::PathBuf, process::Command};

fn find_rc() -> Option<PathBuf> {
    let bin = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut vers: Vec<_> = fs::read_dir(bin).ok()?.flatten().map(|e| e.path()).collect();
    vers.sort();
    vers.iter().rev().map(|v| v.join("x64").join("rc.exe")).find(|p| p.exists())
}

fn main() {
    println!("cargo:rerun-if-changed=assets/findx.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let (Some(rc), Ok(out)) = (find_rc(), env::var("OUT_DIR")) else { return };
    let out = PathBuf::from(out);
    let ico = fs::canonicalize("assets/findx.ico").unwrap();
    let script = out.join("findx.rc");
    let path = ico.display().to_string();
    let path = path.trim_start_matches(r"\\?\").replace('\\', "/");
    fs::write(&script, format!("1 ICON \"{}\"\n", path)).unwrap();
    let res = out.join("findx.res");
    if Command::new(rc).arg("/nologo").arg("/fo").arg(&res).arg(&script).status().map(|s| s.success()).unwrap_or(false) {
        println!("cargo:rustc-link-arg-bins={}", res.display());
    }
}
