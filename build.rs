// SPDX-License-Identifier: MPL-2.0
//! Publish the kit's `.slint` folder to the build scripts of dependent crates.
//! Cargo exposes it to them as `DEP_MAKTAB_KIT_UI_DIR`; they pass it to
//! `slint_build` as the `maktab-kit` library path.
fn main() {
    let dir = std::path::Path::new(&std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("ui");
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::metadata=UI_DIR={}", dir.display());
}
