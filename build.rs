//! Builds the restricted accounts' shell (launcher/main.rs) for Windows builds;
//! `src/host.rs` puts it into the library. No separate build step, so the app's
//! `npm run build` stays one command and the two always match.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=launcher/main.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("Cargo sets {name}"));
    let out = std::path::Path::new(&var("OUT_DIR")).join("access-portal-shell.exe");
    let mut rustc = Command::new(var("RUSTC"));
    rustc
        .args(["--edition=2021", "--crate-name=access_portal_shell", "--crate-type=bin"])
        .args(["--target", &var("TARGET")])
        .args(["-C", "opt-level=z", "-C", "lto", "-C", "panic=abort", "-C", "codegen-units=1", "-C", "strip=symbols"])
        // Needs no Visual C++ runtime on the computer.
        .args(["-C", "target-feature=+crt-static"]);
    if let Ok(linker) = std::env::var("RUSTC_LINKER") {
        rustc.arg("-C").arg(format!("linker={linker}"));
    }
    let status = rustc.arg("-o").arg(&out).arg("launcher/main.rs").status().expect("running rustc");
    assert!(status.success(), "building the launcher failed");
}
