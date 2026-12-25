use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=src/bin/studio/macos_tray.m");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86_64") => "x86_64",
        Ok(other) => panic!("unsupported macOS target architecture: {other}"),
        Err(err) => panic!("missing CARGO_CFG_TARGET_ARCH: {err}"),
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("missing OUT_DIR"));
    let obj_path = out_dir.join("macos_tray.o");
    let lib_path = out_dir.join("liblizi_macos_tray.a");

    let status = Command::new("clang")
        .args([
            "-c",
            "-fobjc-arc",
            "-O2",
            "-Wall",
            "-Wextra",
            "-arch",
            arch,
            "-mmacosx-version-min=11.0",
            "src/bin/studio/macos_tray.m",
            "-o",
        ])
        .arg(&obj_path)
        .status()
        .expect("failed to invoke clang to compile macos_tray.m");
    assert!(status.success(), "clang failed to compile macos_tray.m");

    let status = Command::new("ar")
        .args(["rcs"])
        .arg(&lib_path)
        .arg(&obj_path)
        .status()
        .expect("failed to invoke ar to archive liblizi_macos_tray.a");
    assert!(
        status.success(),
        "ar failed to archive liblizi_macos_tray.a"
    );

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=lizi_macos_tray");
    println!("cargo:rustc-link-lib=framework=Cocoa");
    println!("cargo:rustc-link-lib=framework=CoreFoundation");
    println!("cargo:rustc-link-lib=framework=WebKit");
}
