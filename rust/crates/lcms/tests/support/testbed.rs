//! Testbed profiles for tests, from any clean checkout.
//!
//! The upstream submodule (`reference/lcms2/testbed`) commits a few real
//! profiles (`test1.icc` ... `test5.icc`, `ibm-t61.icc`, `crayons.icc`). The
//! rest of the testbed's profiles (`sRGBlcms2.icc`, `lcms2cmyk.icc`, ...) are
//! written by running upstream's `testcms2`; this repository commits those
//! outputs under `rust/` (see `GENERATED`). A local testbed run may leave
//! copies inside the submodule too; they are never read, so every host sees
//! the same bytes.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

/// The profiles upstream's `testcms2` writes (`CreateTestProfiles` and
/// `CheckLinking`), committed under `rust/`.
pub const GENERATED: &[&str] = &[
    "aRGBlcms2.icc",
    "bchslcms2.icc",
    "brightness.icc",
    "glablcms2.icc",
    "gray3lcms2.icc",
    "graylcms2.icc",
    "labv2lcms2.icc",
    "labv4lcms2.icc",
    "lcms2cmyk.icc",
    "lcms2link.icc",
    "lcms2link2.icc",
    "limitlcms2.icc",
    "linlcms2.icc",
    "nullcms2.icc",
    "sRGBlcms2.icc",
    "xyzlcms2.icc",
];

/// The upstream testbed directory in the submodule.
pub fn upstream_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../reference/lcms2/testbed")
}

/// Where a testbed profile lives: `rust/` for a generated one, the
/// submodule otherwise.
pub fn path(name: &str) -> PathBuf {
    if GENERATED.contains(&name) {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(name)
    } else {
        upstream_dir().join(name)
    }
}

/// The bytes of a testbed profile.
pub fn read(name: &str) -> Vec<u8> {
    let p = path(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("testbed profile {}: {e}", p.display()))
}

/// Every testbed profile name (`.icc`/`.icm`), sorted: the submodule's
/// committed ones plus `GENERATED`, the same on every host.
pub fn names() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(upstream_dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".icc") || n.ends_with(".icm"))
        .filter(|n| !GENERATED.contains(&n.as_str()))
        .chain(GENERATED.iter().map(|n| n.to_string()))
        .collect();
    names.sort();
    names
}
