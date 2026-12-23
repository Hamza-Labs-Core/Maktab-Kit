// SPDX-License-Identifier: MPL-2.0
//! Compiles `ui/suite_setup.slint` with Maktab-Kit tokens/icons and embeds the
//! per-user Windows manifest, DLL search hardening flag, version info, and icon.

use std::{collections::HashMap, env, fs, path::PathBuf};

fn var(name: &str) -> Option<String> {
    println!("cargo::rerun-if-env-changed={name}");
    env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo::rerun-if-changed=launcher.swift");
        assert!(
            std::process::Command::new("xcrun")
                .args(["swiftc", "-O", "launcher.swift", "-o"])
                .arg(out.join("launcher"))
                .status()
                .expect("Swift compiler")
                .success()
        );
    }
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=ui");

    let version =
        var("MAKTAB_SUITE_VERSION").unwrap_or_else(|| env::var("CARGO_PKG_VERSION").unwrap());
    let numbers: Vec<u16> = version
        .split(['.', '-', '+'])
        .take(3)
        .map(|n| {
            n.parse()
                .unwrap_or_else(|_| panic!("MAKTAB_SUITE_VERSION {version} is not x.y.z"))
        })
        .collect();
    assert!(
        numbers.len() == 3,
        "MAKTAB_SUITE_VERSION {version} is not x.y.z"
    );
    println!("cargo::rustc-env=MAKTAB_SUITE_VERSION={version}");

    println!("cargo::rerun-if-env-changed=MAKTAB_SETUP_TEST_UI");
    let test_ui = env::var("MAKTAB_SETUP_TEST_UI").as_deref() == Ok("1");
    let kit_ui = manifest.join("../ui");
    let setup_art = manifest.join("../setup/ui/artwork");
    let bareed_ui = manifest.join("../setup/ui/bareed");
    let config = slint_build::CompilerConfiguration::new()
        .with_library_paths(HashMap::from([
            ("maktab-kit".to_string(), kit_ui),
            ("suite-art".to_string(), setup_art),
            ("bareed-ui".to_string(), bareed_ui),
        ]))
        .with_debug_info(env::var("PROFILE").as_deref() == Ok("debug") || test_ui);
    slint_build::compile_with_config(manifest.join("ui/suite_setup.slint"), config)
        .expect("compile suite_setup.slint");

    if env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    // `maktab-uninstall` built for Maktab. Without it the program works from
    // where it is and never installs itself.
    let uninstaller = var("MAKTAB_SUITE_UNINSTALLER").map(PathBuf::from);
    assert!(
        uninstaller.is_some() || var("MAKTAB_SUITE_VERSION").is_none(),
        "A release needs MAKTAB_SUITE_UNINSTALLER"
    );
    let bytes = uninstaller.map_or_else(Vec::new, |path| {
        println!("cargo::rerun-if-changed={}", path.display());
        fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    });
    fs::write(out.join("uninstall.exe"), bytes).unwrap();
    if env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|e| e == "msvc") {
        println!("cargo::rustc-link-arg-bin=maktab-suite-setup=/DEPENDENTLOADFLAG:0x800");
    }

    let quote = |p: &std::path::Path| {
        p.display()
            .to_string()
            .trim_start_matches(r"\\?\")
            .replace('\\', "\\\\")
    };
    let manifest_xml = manifest.join("../setup/setup.manifest");
    println!("cargo::rerun-if-changed={}", manifest_xml.display());
    let mut rc = String::new();
    // Always there: without it Windows shows its default program icon.
    let icon =
        var("MAKTAB_SUITE_ICON").map_or_else(|| manifest.join("icons/maktab.ico"), PathBuf::from);
    let icon = fs::canonicalize(&icon)
        .unwrap_or_else(|e| panic!("The icon {} is missing: {e}", icon.display()));
    println!("cargo::rerun-if-changed={}", icon.display());
    rc += &format!("1 ICON \"{}\"\n", quote(&icon));
    let (a, b, c) = (numbers[0], numbers[1], numbers[2]);
    rc += &format!("1 24 \"{}\"\n", quote(&manifest_xml));
    rc += &format!(
        r#"1 VERSIONINFO
FILEVERSION {a},{b},{c},0
PRODUCTVERSION {a},{b},{c},0
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "CompanyName", "Hamza Labs"
      VALUE "FileDescription", "Maktab Setup"
      VALUE "FileVersion", "{version}"
      VALUE "ProductName", "Maktab"
      VALUE "ProductVersion", "{version}"
      VALUE "LegalCopyright", "MPL-2.0"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    );
    let script = out.join("suite_setup.rc");
    fs::write(&script, rc).unwrap();
    embed_resource::compile(&script, embed_resource::NONE)
        .manifest_required()
        .expect("compile Windows resources for Maktab Setup");
}
