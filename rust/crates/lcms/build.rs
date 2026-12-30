use std::env;
use std::process::Command;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(has_optimize_attr)");
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=RUSTC");

    if rustc_supports_optimize_attr() {
        println!("cargo::rustc-cfg=has_optimize_attr");
    }
}

/// `#[optimize(size)]` / `#[optimize(speed)]` stabilized in Rust 1.101.0.
/// Pre-stabilization `1.101.0-nightly` toolchains still reject it without
/// `#![feature(optimize_attribute)]`, so require stable `1.101+` or `>= 1.102`.
fn rustc_supports_optimize_attr() -> bool {
    let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let Ok(out) = Command::new(rustc).arg("--version").output() else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(ver) = text.split_whitespace().nth(1) else {
        return false;
    };
    let is_prerelease = ver.contains('-');
    let mut parts = ver.split('.');
    let major: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor: u32 = parts
        .next()
        .and_then(|s| s.split('-').next())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    major > 1 || (major == 1 && (minor >= 102 || (minor == 101 && !is_prerelease)))
}
