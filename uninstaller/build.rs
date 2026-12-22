// SPDX-License-Identifier: MPL-2.0
//! Build-time configuration for the lightweight Windows TaskDialog uninstaller.

use std::{env, fs, path::PathBuf};

fn var(name: &str) -> Option<String> {
    println!("cargo::rerun-if-env-changed={name}");
    env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn file(name: &str) -> Option<PathBuf> {
    let path = PathBuf::from(var(name)?);
    let path = fs::canonicalize(&path).unwrap_or_else(|e| panic!("{name}={}: {e}", path.display()));
    println!("cargo::rerun-if-changed={}", path.display());
    Some(path)
}

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=uninstall.manifest");

    let app = var("MAKTAB_UNINSTALL_APP").unwrap_or_else(|| "Bareed".into());
    assert!(
        !app.is_empty() && app.len() <= 40 && app.bytes().all(|b| b.is_ascii_alphanumeric()),
        "MAKTAB_UNINSTALL_APP must be ASCII letters and digits"
    );
    let is_bareed = app.eq_ignore_ascii_case("Bareed");
    let app_ar = var("MAKTAB_UNINSTALL_APP_AR").unwrap_or_else(|| {
        if is_bareed {
            "بريد".into()
        } else {
            app.clone()
        }
    });
    let version =
        var("MAKTAB_UNINSTALL_VERSION").unwrap_or_else(|| env::var("CARGO_PKG_VERSION").unwrap());
    let url = var("MAKTAB_UNINSTALL_URL").unwrap_or_else(|| {
        if is_bareed {
            "https://bareed.hamzalabs.dev/".into()
        } else {
            "https://maktab.hamzalabs.dev".into()
        }
    });
    let layout = var("MAKTAB_UNINSTALL_LAYOUT")
        .unwrap_or_else(|| if is_bareed { "versioned" } else { "flat" }.into());
    let registry_key = var("MAKTAB_UNINSTALL_REGISTRY_KEY").unwrap_or_else(|| {
        if is_bareed {
            "Bareed".into()
        } else {
            format!("HamzaLabs.{app}")
        }
    });
    let name = var("MAKTAB_UNINSTALL_NAME").unwrap_or_else(|| {
        if is_bareed {
            "BareedUninstall.exe".into()
        } else {
            "uninstall.exe".into()
        }
    });
    let profile_subpath = var("MAKTAB_UNINSTALL_PROFILE_SUBPATH").unwrap_or_else(|| {
        if is_bareed {
            r"Bareed\Desktop".into()
        } else {
            app.clone()
        }
    });
    assert!(
        !profile_subpath.is_empty()
            && !profile_subpath.starts_with(['\\', '/'])
            && !profile_subpath.ends_with(['\\', '/'])
            && !profile_subpath.contains(':')
            && profile_subpath
                .split(['\\', '/'])
                .all(|seg| !seg.is_empty() && seg != "." && seg != ".."),
        "MAKTAB_UNINSTALL_PROFILE_SUBPATH must be a clean relative app folder subpath"
    );
    let app_container = var("MAKTAB_UNINSTALL_APP_CONTAINER").unwrap_or_else(|| {
        if is_bareed {
            "hamzalabs.bareed.attachmentviewer".into()
        } else {
            String::new()
        }
    });

    for (k, v) in [
        ("APP", app.as_str()),
        ("APP_AR", app_ar.as_str()),
        ("VERSION", version.as_str()),
        ("URL", url.as_str()),
        ("LAYOUT", layout.as_str()),
        ("REGISTRY_KEY", registry_key.as_str()),
        ("NAME", name.as_str()),
        ("PROFILE_SUBPATH", profile_subpath.as_str()),
        ("APP_CONTAINER", app_container.as_str()),
    ] {
        println!("cargo::rustc-env=MAKTAB_UNINSTALL_{k}={v}");
    }

    if env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    if env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|e| e == "msvc") {
        println!("cargo::rustc-link-arg-bin=maktab-uninstall=/DEPENDENTLOADFLAG:0x800");
    }

    let icon = file("MAKTAB_UNINSTALL_ICON");
    let quote = |p: &PathBuf| {
        p.display()
            .to_string()
            .trim_start_matches(r"\\?\")
            .replace('\\', "\\\\")
    };
    let mut rc = String::new();
    if let Some(icon) = &icon {
        rc += &format!("101 ICON \"{}\"\n", quote(icon));
    }
    rc += &format!("1 24 \"{}\"\n", quote(&manifest.join("uninstall.manifest")));
    let script = out.join("uninstall.rc");
    fs::write(&script, rc).unwrap();
    embed_resource::compile(&script, embed_resource::NONE)
        .manifest_required()
        .expect("compile uninstaller Windows resources");
}
