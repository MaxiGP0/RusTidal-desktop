//! Embeds `assets/icon.ico` as the Windows executable resource so Explorer,
//! shortcuts and the taskbar show the RusTidal mark. Builds on other targets
//! or without `windres` simply skip the resource (the runtime window icon is
//! still loaded from `assets/icon.png` by `main.rs`).

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn find_windres() -> Option<PathBuf> {
    if let Some(path) = env::var_os("WINDRES") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            for name in ["windres.exe", "windres"] {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        let candidate = PathBuf::from(local)
            .join("tidal-desktop")
            .join("toolchain")
            .join("mingw64")
            .join("bin")
            .join("windres.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");
    // Resource-compiler discovery depends on these environment variables; a
    // change (for example installing windres or setting WINDRES) must re-run
    // this script instead of reusing a build that skipped the icon.
    println!("cargo:rerun-if-env-changed=WINDRES");
    println!("cargo:rerun-if-env-changed=PATH");
    println!("cargo:rerun-if-env-changed=LOCALAPPDATA");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let icon = manifest_dir.join("assets").join("icon.ico");
    if !icon.is_file() {
        println!("cargo:warning=assets/icon.ico missing; executable icon not embedded");
        return;
    }
    // `cargo:rerun-if-changed` is relative to the manifest dir; also watch the
    // crate-relative asset explicitly when Cargo re-runs from another package.
    println!("cargo:rerun-if-changed={}", icon.display());

    let Some(windres) = find_windres() else {
        println!("cargo:warning=windres not found; executable icon not embedded");
        return;
    };

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let rc_path = out_dir.join("tidal-desktop-icon.rc");
    let obj_path = out_dir.join("tidal-desktop-icon.o");
    let escaped_icon = icon
        .to_string_lossy()
        .replace('\\', "/")
        .replace('"', "\\\"");
    if let Err(err) = std::fs::write(&rc_path, format!("1 ICON \"{escaped_icon}\"\n")) {
        println!("cargo:warning=could not write icon resource script: {err}");
        return;
    }

    match Command::new(&windres)
        .arg("--input")
        .arg(&rc_path)
        .arg("--output")
        .arg(&obj_path)
        .arg("--output-format=coff")
        .status()
    {
        Ok(status) if status.success() && obj_path.is_file() => {
            println!(
                "cargo:rustc-link-arg-bin=tidal-desktop={}",
                obj_path.display()
            );
        }
        Ok(status) => {
            println!(
                "cargo:warning=windres failed ({}); executable icon not embedded",
                status
            );
        }
        Err(err) => {
            println!("cargo:warning=could not run windres ({err}); executable icon not embedded");
        }
    }
}
