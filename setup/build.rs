// SPDX-License-Identifier: MPL-2.0
//! Brand the setup for one app from `MAKTAB_SETUP_*` variables:
//!
//! | Variable | Meaning | Default |
//! | --- | --- | --- |
//! | `MAKTAB_SETUP_BRAND` | Built-in suite preset (`nosos`, `jadawel`, `wathaeq`, `rosoom`, `shara2e7`, `bareed`, `maktab`) | inferred from `MAKTAB_SETUP_APP`, else `maktab` |
//! | `MAKTAB_SETUP_APP` | English name, also the install folder and `<App>.exe` | preset or `Maktab` |
//! | `MAKTAB_SETUP_APP_AR` | Arabic name | preset or `مكتب` |
//! | `MAKTAB_SETUP_VERSION` | The app's version (`x.y.z`) | this crate's |
//! | `MAKTAB_SETUP_URL` | Home page for Installed apps | the suite website |
//! | `MAKTAB_SETUP_ICON` | `.ico` for the setup file | none |
//! | `MAKTAB_SETUP_LOGO` | `.png` or `.svg` shown in the window | preset's suite icon |
//! | `MAKTAB_SETUP_COMPACT_LOGO` | Optional wide/compact logo (e.g. Bareed compact window) | `MAKTAB_SETUP_LOGO` (or Bareed's `logo.png`) |
//! | `MAKTAB_SETUP_ARTWORK` | Optional `.svg` or `.png` header artwork band | preset's domain artwork |
//! | `MAKTAB_SETUP_ACCENT` | `#rrggbb` app color (light/dark WCAG AA shades derived automatically) | preset's color |
//! | `MAKTAB_SETUP_TAGLINE` | Short English tagline shown in the header | preset's English tagline |
//! | `MAKTAB_SETUP_TAGLINE_AR` | Short Arabic tagline shown in the header | preset's Arabic tagline |
//! | `MAKTAB_SETUP_FONT` | UI font family | `Alexandria` |
//! | `MAKTAB_SETUP_RADIUS` | Corner radius in logical px (`0..=24`) | preset's radius |
//! | `MAKTAB_SETUP_BG_LIGHT` / `_DARK` | Optional explicit background override (`#rrggbb`) | derived |
//! | `MAKTAB_SETUP_HEADER_LIGHT` / `_DARK` | Optional explicit header band override (`#rrggbb`) | derived |
//! | `MAKTAB_SETUP_SURFACE_LIGHT` / `_DARK` | Optional explicit card surface override (`#rrggbb`) | derived |
//! | `MAKTAB_SETUP_BUTTON_LIGHT` / `_DARK` | Optional explicit primary button override (`#rrggbb`) | derived |
//! | `MAKTAB_SETUP_BUTTON_TEXT_LIGHT` / `_DARK` | Optional explicit primary button text override (`#rrggbb`) | derived (WCAG AA) |
//! | `MAKTAB_SETUP_TEXT_LIGHT` / `_DARK` | Optional explicit body text override (`#rrggbb`) | derived |
//! | `MAKTAB_SETUP_WINDOW` | Optional custom `.slint` file replacing `ui/setup.slint` (compile-time checked) | `ui/setup.slint` (or `ui/bareed_setup.slint` for `bareed`) |
//! | `MAKTAB_SETUP_LAYOUT` | `flat` (`Programs\<App>`) or `versioned` (`Programs\<App>\current`) | `flat` (or `versioned` for `bareed`) |
//! | `MAKTAB_SETUP_REGISTRY_KEY` | HKCU Uninstall subkey name | `HamzaLabs.<App>` (or `Bareed` for `bareed`) |
//! | `MAKTAB_SETUP_UNINSTALLER_NAME` | Installed uninstaller filename | `uninstall.exe` (or `BareedUninstall.exe` for `bareed`) |
//! | `MAKTAB_SETUP_FAILURE_FLAG_MIN_VERSION` | Min semver accepting `--update-failed` on relaunch | none (or `0.6.35` for `bareed`) |
//! | `MAKTAB_SETUP_LINUX_DESKTOP_ID` | Linux `.desktop` file stem | `dev.hamzalabs.<stem>` |
//! | `MAKTAB_SETUP_PAYLOAD_SUBDIR` | Optional prefix inside payload `.tgz` (e.g. `app`) | empty |
//! | `MAKTAB_SETUP_DELETES_DATA` | `true`: the uninstaller can also delete `%LOCALAPPDATA%\<App>`, if the user ticks it (`flat` layout) | `false` |
//! | `MAKTAB_SETUP_PAYLOAD` | `.tgz` of the app folder | none: build the uninstaller |
//! | `MAKTAB_SETUP_PAYLOAD_LATER` | Windows: a setup without its payload, which `embed_payload.py` puts in once the app is signed. A `.tgz` of about the same size, for the size shown in the window | none |

#[path = "src/theme.rs"]
#[allow(dead_code)]
mod theme;

use std::{collections::HashMap, env, fs, path::PathBuf};
use theme::{PaletteOverrides, Rgb, default_preset, derive_palette, preset_for};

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

fn color_var(name: &str) -> Option<Rgb> {
    let raw = var(name)?;
    Some(Rgb::parse_hex(&raw).unwrap_or_else(|e| panic!("{name}: {e}")))
}

fn slint_path(path: &std::path::Path) -> String {
    let s = path.display().to_string().replace('\\', "/");
    s.trim_start_matches("//?/").to_owned()
}

fn slint_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=src/theme.rs");
    println!("cargo::rerun-if-changed=ui");

    let explicit_brand = var("MAKTAB_SETUP_BRAND");
    let raw_app = var("MAKTAB_SETUP_APP");
    let preset = explicit_brand
        .as_deref()
        .and_then(preset_for)
        .or_else(|| raw_app.as_deref().and_then(preset_for))
        .unwrap_or_else(default_preset);
    let is_bareed = preset.id == "bareed";

    let app = raw_app.unwrap_or_else(|| preset.app.to_owned());
    // The folder, the executable and a registry key are named after it.
    assert!(
        !app.is_empty() && app.len() <= 40 && app.bytes().all(|b| b.is_ascii_alphanumeric()),
        "MAKTAB_SETUP_APP must be ASCII letters and digits, e.g. Wathaeq"
    );
    let arabic = var("MAKTAB_SETUP_APP_AR").unwrap_or_else(|| preset.app_ar.to_owned());
    assert!(
        !arabic.contains(['"', '\\', '\n']),
        "MAKTAB_SETUP_APP_AR has a quote, backslash or line break"
    );
    let version =
        var("MAKTAB_SETUP_VERSION").unwrap_or_else(|| env::var("CARGO_PKG_VERSION").unwrap());
    let numbers: Vec<u16> = version
        .split(['.', '-', '+'])
        .take(3)
        .map(|n| {
            n.parse()
                .unwrap_or_else(|_| panic!("MAKTAB_SETUP_VERSION {version} is not x.y.z"))
        })
        .collect();
    assert!(
        numbers.len() == 3,
        "MAKTAB_SETUP_VERSION {version} is not x.y.z"
    );
    let url = var("MAKTAB_SETUP_URL").unwrap_or_else(|| {
        if is_bareed {
            "https://bareed.hamzalabs.dev/".into()
        } else {
            "https://maktab.hamzalabs.dev".into()
        }
    });
    assert!(
        url.starts_with("https://") && !url.contains(['"', ' ']),
        "MAKTAB_SETUP_URL must be an https URL"
    );

    let accent_hex = var("MAKTAB_SETUP_ACCENT").unwrap_or_else(|| preset.accent_hex.to_owned());
    let accent_rgb =
        Rgb::parse_hex(&accent_hex).unwrap_or_else(|e| panic!("MAKTAB_SETUP_ACCENT: {e}"));
    // The poster and the primary action use the same pair of inks.
    // Explicit app branding still takes precedence.
    let inks = match preset.id {
        "nosos" => Some(("#215ada", "#83b6ff")),
        "jadawel" => Some(("#00674b", "#62e2af")),
        "shara2e7" => Some(("#a43900", "#ffac71")),
        "rosoom" => Some(("#006676", "#59dbeb")),
        "wathaeq" => Some(("#bc1748", "#ff91ad")),
        _ => None,
    }
    .filter(|_| accent_hex == preset.accent_hex);
    let overrides = PaletteOverrides {
        bg_light: color_var("MAKTAB_SETUP_BG_LIGHT")
            .or_else(|| inks.map(|_| Rgb::parse_hex("#ffffff").unwrap())),
        bg_dark: color_var("MAKTAB_SETUP_BG_DARK")
            .or_else(|| inks.map(|_| Rgb::parse_hex("#13151c").unwrap())),
        header_light: color_var("MAKTAB_SETUP_HEADER_LIGHT"),
        header_dark: color_var("MAKTAB_SETUP_HEADER_DARK"),
        surface_light: color_var("MAKTAB_SETUP_SURFACE_LIGHT"),
        surface_dark: color_var("MAKTAB_SETUP_SURFACE_DARK"),
        button_light: color_var("MAKTAB_SETUP_BUTTON_LIGHT")
            .or_else(|| inks.map(|pair| Rgb::parse_hex(pair.0).unwrap())),
        button_dark: color_var("MAKTAB_SETUP_BUTTON_DARK")
            .or_else(|| inks.map(|pair| Rgb::parse_hex(pair.1).unwrap())),
        button_text_light: color_var("MAKTAB_SETUP_BUTTON_TEXT_LIGHT")
            .or_else(|| inks.map(|_| Rgb::parse_hex("#ffffff").unwrap())),
        button_text_dark: color_var("MAKTAB_SETUP_BUTTON_TEXT_DARK")
            .or_else(|| inks.map(|_| Rgb::parse_hex("#0d1522").unwrap())),
        text_light: color_var("MAKTAB_SETUP_TEXT_LIGHT")
            .or_else(|| inks.map(|_| Rgb::parse_hex("#121625").unwrap())),
        text_dark: color_var("MAKTAB_SETUP_TEXT_DARK")
            .or_else(|| inks.map(|_| Rgb::parse_hex("#fafaff").unwrap())),
    };
    let palette = derive_palette(accent_rgb).with_overrides(overrides);

    let tagline_en = var("MAKTAB_SETUP_TAGLINE").unwrap_or_else(|| preset.tagline_en.to_owned());
    let tagline_ar = var("MAKTAB_SETUP_TAGLINE_AR").unwrap_or_else(|| preset.tagline_ar.to_owned());
    let font = var("MAKTAB_SETUP_FONT").unwrap_or_else(|| preset.font.to_owned());
    let radius_px: u16 = var("MAKTAB_SETUP_RADIUS")
        .map(|v| {
            let n: u16 = v
                .parse()
                .unwrap_or_else(|_| panic!("MAKTAB_SETUP_RADIUS must be an integer 0..=24"));
            assert!(n <= 24, "MAKTAB_SETUP_RADIUS must be 0..=24");
            n
        })
        .unwrap_or(preset.radius_px);

    let logo = file("MAKTAB_SETUP_LOGO").unwrap_or_else(|| {
        if is_bareed {
            manifest.join("ui/bareed/logo-small.svg")
        } else {
            manifest.join(preset.logo_rel)
        }
    });
    let compact_logo = file("MAKTAB_SETUP_COMPACT_LOGO").unwrap_or_else(|| {
        if is_bareed {
            manifest.join("ui/bareed/logo.png")
        } else {
            logo.clone()
        }
    });
    let artwork = file("MAKTAB_SETUP_ARTWORK").unwrap_or_else(|| manifest.join(preset.artwork_rel));
    let icon = file("MAKTAB_SETUP_ICON");
    let payload = file("MAKTAB_SETUP_PAYLOAD");
    let later = file("MAKTAB_SETUP_PAYLOAD_LATER");
    assert!(
        later.is_none() || payload.is_none() && env::var_os("CARGO_CFG_WINDOWS").is_some(),
        "MAKTAB_SETUP_PAYLOAD_LATER is only for Windows, and not with MAKTAB_SETUP_PAYLOAD"
    );
    println!("cargo::rustc-check-cfg=cfg(maktab_payload_later)");
    if later.is_some() {
        println!("cargo::rustc-cfg=maktab_payload_later");
    }

    let layout_mode = var("MAKTAB_SETUP_LAYOUT")
        .unwrap_or_else(|| if is_bareed { "versioned" } else { "flat" }.into());
    assert!(
        matches!(layout_mode.as_str(), "flat" | "versioned"),
        "MAKTAB_SETUP_LAYOUT must be 'flat' or 'versioned'"
    );
    let deletes_data = var("MAKTAB_SETUP_DELETES_DATA").unwrap_or_else(|| "false".into());
    assert!(
        matches!(deletes_data.as_str(), "true" | "false"),
        "MAKTAB_SETUP_DELETES_DATA must be 'true' or 'false'"
    );
    assert!(
        deletes_data == "false"
            || layout_mode == "flat"
                && ["Nosos", "Jadawel", "Wathaeq", "Rosoom", "Shara2e7"].contains(&app.as_str()),
        "MAKTAB_SETUP_DELETES_DATA is only for the suite's own apps with the flat layout"
    );
    let registry_key = var("MAKTAB_SETUP_REGISTRY_KEY").unwrap_or_else(|| {
        if is_bareed {
            "Bareed".into()
        } else {
            format!("HamzaLabs.{app}")
        }
    });
    let uninstaller_name = var("MAKTAB_SETUP_UNINSTALLER_NAME").unwrap_or_else(|| {
        if is_bareed {
            "BareedUninstall.exe".into()
        } else {
            "uninstall.exe".into()
        }
    });
    let failure_flag_min = var("MAKTAB_SETUP_FAILURE_FLAG_MIN_VERSION").unwrap_or_else(|| {
        if is_bareed {
            "0.6.35".into()
        } else {
            String::new()
        }
    });
    let linux_desktop_id = var("MAKTAB_SETUP_LINUX_DESKTOP_ID")
        .unwrap_or_else(|| format!("dev.hamzalabs.{}", app.to_ascii_lowercase()));
    let payload_subdir = var("MAKTAB_SETUP_PAYLOAD_SUBDIR").unwrap_or_else(|| {
        if is_bareed {
            "app".into()
        } else {
            String::new()
        }
    });

    for (key, value) in [
        ("BRAND", preset.id),
        ("APP", app.as_str()),
        ("APP_AR", arabic.as_str()),
        ("VERSION", version.as_str()),
        ("URL", url.as_str()),
        ("LAYOUT", layout_mode.as_str()),
        ("DELETES_DATA", deletes_data.as_str()),
        ("REGISTRY_KEY", registry_key.as_str()),
        ("UNINSTALLER_NAME", uninstaller_name.as_str()),
        ("FAILURE_FLAG_MIN_VERSION", failure_flag_min.as_str()),
        ("LINUX_DESKTOP_ID", linux_desktop_id.as_str()),
        ("PAYLOAD_SUBDIR", payload_subdir.as_str()),
    ] {
        println!("cargo::rustc-env=MAKTAB_SETUP_{key}={value}");
    }

    // An empty payload makes the uninstaller.
    let payload = payload.unwrap_or_else(|| {
        let empty = out.join("no-payload.tgz");
        fs::write(&empty, b"").unwrap();
        empty
    });
    println!(
        "cargo::rustc-env=MAKTAB_SETUP_PAYLOAD_FILE={}",
        payload.display()
    );

    // Generate `@setup-brand/brand.slint` with every derived WCAG AA color,
    // logo, compact logo, artwork, font, radius, and taglines.
    let brand = out.join("brand");
    fs::create_dir_all(&brand).unwrap();
    let logo_url = slint_path(&logo);
    let compact_logo_url = slint_path(&compact_logo);
    let artwork_url = slint_path(&artwork);
    let package = later.as_ref().unwrap_or(&payload);
    let package_mb = package
        .metadata()
        .map_or(0, |m| m.len().div_ceil(1_000_000));
    let (l, d) = (palette.light, palette.dark);
    fs::write(
        brand.join("brand.slint"),
        format!(
            "// Generated by maktab-setup's build.rs.\n\
export global Brand {{\n\
    out property <int> package-mb: {package_mb};\n\
    out property <image> logo: @image-url(\"{logo_url}\");\n\
    out property <image> compact-logo: @image-url(\"{compact_logo_url}\");\n\
    out property <image> artwork: @image-url(\"{artwork_url}\");\n\
    out property <color> accent: {accent};\n\
    out property <string> font: \"{font}\";\n\
    out property <length> radius: {radius_px}px;\n\
    out property <string> tagline-en: \"{tag_en}\";\n\
    out property <string> tagline-ar: \"{tag_ar}\";\n\
    out property <color> bg-light: {l_bg};\n\
    out property <color> bg-dark: {d_bg};\n\
    out property <color> header-light: {l_hdr};\n\
    out property <color> header-dark: {d_hdr};\n\
    out property <color> surface-light: {l_surf};\n\
    out property <color> surface-dark: {d_surf};\n\
    out property <color> border-light: {l_bdr};\n\
    out property <color> border-dark: {d_bdr};\n\
    out property <color> border-strong-light: {l_bdrs};\n\
    out property <color> border-strong-dark: {d_bdrs};\n\
    out property <color> text-light: {l_txt};\n\
    out property <color> text-dark: {d_txt};\n\
    out property <color> text-muted-light: {l_mut};\n\
    out property <color> text-muted-dark: {d_mut};\n\
    out property <color> button-light: {l_btn};\n\
    out property <color> button-dark: {d_btn};\n\
    out property <color> button-hover-light: {l_btnh};\n\
    out property <color> button-hover-dark: {d_btnh};\n\
    out property <color> button-active-light: {l_btna};\n\
    out property <color> button-active-dark: {d_btna};\n\
    out property <color> button-text-light: {l_btnt};\n\
    out property <color> button-text-dark: {d_btnt};\n\
    out property <color> accent-ink-light: {l_aink};\n\
    out property <color> accent-ink-dark: {d_aink};\n\
    out property <color> track-light: {l_trk};\n\
    out property <color> track-dark: {d_trk};\n\
    out property <color> focus-light: {l_foc};\n\
    out property <color> focus-dark: {d_foc};\n\
}}\n",
            accent = palette.accent,
            font = slint_escape(&font),
            tag_en = slint_escape(&tagline_en),
            tag_ar = slint_escape(&tagline_ar),
            l_bg = l.bg,
            d_bg = d.bg,
            l_hdr = l.header_bg,
            d_hdr = d.header_bg,
            l_surf = l.surface,
            d_surf = d.surface,
            l_bdr = l.border,
            d_bdr = d.border,
            l_bdrs = l.border_strong,
            d_bdrs = d.border_strong,
            l_txt = l.text,
            d_txt = d.text,
            l_mut = l.text_muted,
            d_mut = d.text_muted,
            l_btn = l.button,
            d_btn = d.button,
            l_btnh = l.button_hover,
            d_btnh = d.button_hover,
            l_btna = l.button_active,
            d_btna = d.button_active,
            l_btnt = l.button_text,
            d_btnt = d.button_text,
            l_aink = l.accent_ink,
            d_aink = d.accent_ink,
            l_trk = l.track,
            d_trk = d.track,
            l_foc = l.focus,
            d_foc = d.focus,
        ),
    )
    .unwrap();

    let window_slint = file("MAKTAB_SETUP_WINDOW").unwrap_or_else(|| {
        if let Some(custom_rel) = preset.custom_window_rel {
            manifest.join(custom_rel)
        } else {
            manifest.join("ui/setup.slint")
        }
    });
    println!("cargo::rustc-check-cfg=cfg(maktab_default_setup_window)");
    if window_slint == manifest.join("ui/setup.slint") {
        println!("cargo::rustc-cfg=maktab_default_setup_window");
    }

    println!("cargo::rerun-if-env-changed=MAKTAB_SETUP_TEST_UI");
    let test_ui = env::var("MAKTAB_SETUP_TEST_UI").as_deref() == Ok("1");
    let kit = manifest.join("../ui");
    let config = slint_build::CompilerConfiguration::new()
        .with_library_paths(HashMap::from([
            ("maktab-kit".to_string(), kit),
            ("setup-brand".to_string(), brand),
        ]))
        .with_debug_info(env::var("PROFILE").as_deref() == Ok("debug") || test_ui);
    slint_build::compile_with_config(&window_slint, config).expect("compile the setup UI");

    if env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    if env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|e| e == "msvc") {
        println!("cargo::rustc-link-arg-bin=maktab-setup=/DEPENDENTLOADFLAG:0x800");
    }
    // The manifest keeps Windows from asking for administrator rights (its
    // installer detection would, for a file named "...Setup" or "uninstall").
    let uninstaller = package.metadata().map(|m| m.len() == 0).unwrap_or(true);
    let what = if uninstaller { "Uninstall" } else { "Setup" };
    let (a, b, c) = (numbers[0], numbers[1], numbers[2]);
    let quote = |p: &PathBuf| {
        p.display()
            .to_string()
            .trim_start_matches(r"\\?\")
            .replace('\\', "\\\\")
    };
    let mut rc = String::new();
    if let Some(icon) = &icon {
        rc += &format!("1 ICON \"{}\"\n", quote(icon));
    }
    rc += &format!("1 24 \"{}\"\n", quote(&manifest.join("setup.manifest")));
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
      VALUE "FileDescription", "{app} {what}"
      VALUE "FileVersion", "{version}"
      VALUE "ProductName", "{app}"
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
    println!("cargo::rerun-if-changed=setup.manifest");
    let script = out.join("setup.rc");
    fs::write(&script, rc).unwrap();
    embed_resource::compile(&script, embed_resource::NONE)
        .manifest_required()
        .expect("compile the Windows resources (icon, manifest, version)");
}
