//! Build script: compiles the reference lcms2 C sources into a static library
//! so differential tests can call the real exported C symbols (and the
//! non-static `_cms*` internals) directly.
//!
//! The C reference is CARGO-DRIVEN: on a fresh clone `cargo test` compiles it
//! with the `cc` crate — no autotools, no cmake. lcms2 is ~26 flat C files and
//! needs only its two include dirs. The oracle is keyed on the submodule's git
//! SHA via a stamp file so an unchanged tree never rebuilds.
//!
//! `shims/` holds small C translation units that re-export `static` functions
//! the parity tests need to reach through a public-looking symbol.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const STAMP_FILE: &str = ".lcms-cref-stamp";

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    // crates/lcms-cref -> crates -> rust -> repo root
    let repo_root = manifest
        .ancestors()
        .nth(3)
        .expect("lcms-cref must live at <repo>/rust/crates/lcms-cref")
        .to_path_buf();

    let c_root = repo_root.join("reference/lcms2");
    if !c_root.join("src").exists() {
        panic!(
            "C reference submodule missing at {}.\n\
             Run: git submodule update --init",
            c_root.display(),
        );
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let stamp_path = out_dir.join(STAMP_FILE);

    // Rebuild only when the submodule HEAD (or this script) changes.
    let submodule_head = repo_root.join(".git/modules/reference/lcms2/HEAD");
    println!("cargo:rustc-check-cfg=cfg(has_iccdev)");
    println!("cargo:rerun-if-env-changed=LCMS_CREF_MATH");
    println!("cargo:rerun-if-env-changed=LCMS_BENCH_ICCDEV_SRC");
    println!("cargo:rerun-if-env-changed=LCMS_BENCH_ICCDEV_LIB");
    let math_mode = env::var("LCMS_CREF_MATH")
        .ok()
        .unwrap_or_else(|| "abi".into());
    // Reusing the stamped C archive still needs the Rust shim's math mode.
    if math_mode == "sys" {
        println!("cargo:rustc-cfg=math_sys");
    }
    // 32-bit x86 compiles with SSE2 math (below); the target is part of the
    // key so a cached archive built with other flags is never reused.
    let target = env::var("TARGET").unwrap_or_default();
    // v8 redirects the Windows oracle's math calls to private symbols.
    let mut stamp_key = format!("lcms-cref-v8:{math_mode}:{target}:");
    if submodule_head.exists() {
        println!("cargo:rerun-if-changed={}", submodule_head.display());
        stamp_key.push_str(&fs::read_to_string(&submodule_head).unwrap_or_default());
    }
    // Key the stamp on shim contents too — they change far more often
    // than the pinned submodule
    let shims_key_dir = manifest.join("shims");
    if shims_key_dir.exists() {
        let mut shim_files: Vec<PathBuf> = fs::read_dir(&shims_key_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().map(|x| x == "c" || x == "h").unwrap_or(false))
            .collect();
        shim_files.sort();
        for f in &shim_files {
            println!("cargo:rerun-if-changed={}", f.display());
            stamp_key.push_str(&fs::read_to_string(f).unwrap_or_default());
        }
    }
    if fs::read_to_string(&stamp_path).unwrap_or_default() == stamp_key
        && out_dir.join(archive_name()).exists()
    {
        emit_link(&out_dir);
        build_optional_comparators(&c_root, &manifest, &out_dir);
        return;
    }

    let src_dir = c_root.join("src");
    let mut c_files: Vec<PathBuf> = fs::read_dir(&src_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().map(|x| x == "c").unwrap_or(false))
        .collect();
    c_files.sort();

    let shims_dir = manifest.join("shims");
    if shims_dir.exists() {
        for e in fs::read_dir(&shims_dir).unwrap().filter_map(|e| e.ok()) {
            let p = e.path();
            if p.extension().map(|x| x == "c").unwrap_or(false) {
                c_files.push(p);
            }
        }
    }

    for f in &c_files {
        println!("cargo:rerun-if-changed={}", f.display());
    }

    let mut b = cc::Build::new();
    b.files(&c_files)
        .include(c_root.join("include"))
        .include(&src_dir)
        .include(&shims_dir)
        .opt_level(2)
        .warnings(false)
        .flag_if_supported("-fno-strict-aliasing") // the half-float union trick
        .out_dir(&out_dir);
    // The Windows CRT owns the public math symbols. Redirect only our C
    // translation units, leaving the stock-C benchmark and the CRT alone.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") && math_mode != "sys" {
        if b.get_compiler().is_like_msvc() {
            b.flag("/FIwindows_math.h");
        } else {
            b.flag("-include").flag("windows_math.h");
        }
    }
    // On 32-bit x86, C compilers default to x87 math with 80-bit
    // intermediates, while Rust's i686 targets use SSE2: the oracle would
    // round differently from the port (seen as one-code differences in
    // float RGB transforms). Match Rust's float model there.
    // (MSVC already defaults to SSE2 on x86; flag_if_supported's probe can
    // fail for a cross target and drop the flags silently, so set them.)
    if env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86")
        && env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        b.flag("-msse2").flag("-mfpmath=sse");
    }
    // Rust never fuses a*b+c into one FMA, but GCC (-ffp-contract=fast) and
    // clang (=on) do wherever the target has FMA: aarch64 always, so on
    // Apple silicon and Linux arm64 the oracle rounded differently from the
    // port (c_parity_intrp, c_parity_cam02 on macOS). Turn contraction off.
    // x86_64 baseline has no FMA, so its code is unchanged. MSVC does not
    // contract under its default /fp:precise.
    // (Not -fsigned-char: on aarch64 Linux both `char` and `wchar_t` are
    // unsigned, and only char's sign can be changed by a flag; flipping it
    // alone just moves the non-ASCII v2 text difference from 'desc' to
    // 'text'. See rust/CLAUDE.md, envelope guard 3.)
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        b.flag("-ffp-contract=off");
    }
    b.compile("lcms2cref");

    fs::write(&stamp_path, &stamp_key).unwrap();
    emit_link(&out_dir);
    build_optional_comparators(&c_root, &manifest, &out_dir);
}

fn build_optional_comparators(c_root: &Path, manifest: &Path, out_dir: &Path) {
    if env::var_os("CARGO_FEATURE_FAST_FLOAT").is_some() {
        let ff_root = c_root.join("plugins/fast_float");
        let ff_src = ff_root.join("src");
        let mut ff_files: Vec<PathBuf> = fs::read_dir(&ff_src)
            .expect("fast_float plugin sources missing")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().map(|x| x == "c").unwrap_or(false))
            .collect();
        ff_files.sort();
        for f in &ff_files {
            println!("cargo:rerun-if-changed={}", f.display());
        }
        let mut b = cc::Build::new();
        b.files(&ff_files)
            .include(c_root.join("include"))
            .include(ff_root.join("include"))
            .include(&ff_src)
            .opt_level(2)
            .warnings(false)
            .flag_if_supported("-fno-strict-aliasing")
            .out_dir(out_dir);
        b.compile("lcms2ff");
    }

    if let (Some(icc_src), Some(icc_lib)) = (
        env::var_os("LCMS_BENCH_ICCDEV_SRC"),
        env::var_os("LCMS_BENCH_ICCDEV_LIB"),
    ) {
        let shim = manifest.join("shims/iccdev_bench.cpp");
        println!("cargo:rerun-if-changed={}", shim.display());
        let mut b = cc::Build::new();
        b.cpp(true)
            .file(&shim)
            .include(&icc_src)
            .include(&icc_lib)
            .opt_level(2)
            .warnings(false)
            .flag_if_supported("-std=c++17")
            .out_dir(out_dir);
        b.compile("iccdevbench");
        println!(
            "cargo:rustc-link-search=native={}",
            PathBuf::from(icc_lib).display()
        );
        println!("cargo:rustc-link-lib=static=IccProfLib2-static");
        println!("cargo:rustc-link-lib=dylib=stdc++");
        println!("cargo:rustc-cfg=has_iccdev");
    }
}

fn emit_link(out_dir: &Path) {
    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=lcms2cref");
    // lcms2 calls into libm — except musl, where libm is inside libc
    // and the system -lm search would pull glibc's static libm.
    let fam = std::env::var("CARGO_CFG_TARGET_FAMILY").unwrap_or_default();
    let envv = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if fam == "unix" && envv != "musl" {
        println!("cargo:rustc-link-lib=m");
    }
}

/// The static archive `cc` writes: `lcms2cref.lib` with MSVC.
fn archive_name() -> &'static str {
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        "lcms2cref.lib"
    } else {
        "liblcms2cref.a"
    }
}
