// SPDX-License-Identifier: MPL-2.0
//! Renders the verbatim baseline of Bareed's original `packaging/setup.slint`
//! (pinned to Hamza-Labs-Core/Bareed commit
//! `05bf71979bd5bdcf8c86c45432e3c5c34d57b957`) into `$MAKTAB_BAREED_BASELINE_DIR`,
//! used by CI's `compare.py` against `maktab-setup` built with
//! `MAKTAB_SETUP_BRAND=bareed` to prove 0 changed pixels across 20 states
//! (software renderer: install, confirm, error, notice, finished, compact EN/AR,
//! and 125%/150%/200% high-DPI, light and dark).
//!
//! Mechanical changes made when copying `packaging/setup.slint` from Bareed
//! `05bf71979bd5bdcf8c86c45432e3c5c34d57b957` into
//! `tests/fixtures/bareed_original.slint` (zero layout/style/text changes):
//! 1. Added SPDX header comment and `import "../../../ui/fonts/Alexandria-UI.ttf";`
//!    (pinned by `FONT_ALEXANDRIA_SHA256` below) so Slint renders with the exact
//!    bundled Alexandria font without OS font-registration side effects.
//! 2. Renamed exported component `Setup` -> `BareedOriginalSetup` to avoid
//!    colliding with `setup/ui/bareed_setup.slint`'s `Setup`.
//! 3. Updated the three `@image-url("../website/...")` paths to
//!    `../../ui/bareed/logo.png` and `../../ui/bareed/logo-small.svg` (both
//!    pinned by SHA-256 below to Bareed `05bf71979bd5bdcf8c86c45432e3c5c34d57b957`).
//! 4. Removed five inline developer comments (`// Installed...`, `// Bareed is open...`,
//!    `// Only the top bar...`, `// Selectable...`, `// No drag-to-pan...`).

use slint::ComponentHandle;

/// Upstream Bareed commit that `bareed_original.slint` and Bareed's logo assets
/// were extracted from verbatim.
const BAREED_SOURCE_COMMIT: &str = "05bf71979bd5bdcf8c86c45432e3c5c34d57b957";
const FIXTURE_SLINT_SHA256: &str =
    "232d87f790556a44492b2a1ec46e10e78ecff34f6ae11b579690e7c92d84daaf";
const LOGO_PNG_SHA256: &str = "54eb5820da0ebbd6ba5ed443fd2dbefd954fd4f1f36e7087e415a84c09b125b1";
const LOGO_SMALL_SVG_SHA256: &str =
    "63cad2e2b89713bc9c11ead77816db2262b8bc562941a7ac189a483446863e2a";
const FONT_ALEXANDRIA_SHA256: &str =
    "5aae4d351fa7115958256e580ee4b2659a65ddaeddffb846f62539edd7a29dcd";

slint::slint! {
    #[edition = "1.19"]
    export { BareedOriginalSetup } from "tests/fixtures/bareed_original.slint";
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut state = [
        0x6a09_e667u32,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let mut padded = bytes.to_vec();
    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, c) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*c);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for (&k, &wi) in K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = String::with_capacity(64);
    for word in state {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

#[test]
fn bareed_parity_fixture_and_assets_match_pinned_checksums() {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert_eq!(BAREED_SOURCE_COMMIT.len(), 40);
    for (rel, expected) in [
        ("tests/fixtures/bareed_original.slint", FIXTURE_SLINT_SHA256),
        ("ui/bareed/logo.png", LOGO_PNG_SHA256),
        ("ui/bareed/logo-small.svg", LOGO_SMALL_SVG_SHA256),
        ("../ui/fonts/Alexandria-UI.ttf", FONT_ALEXANDRIA_SHA256),
    ] {
        let bytes = std::fs::read(manifest.join(rel)).unwrap();
        let actual = sha256_hex(&bytes);
        assert_eq!(
            actual, expected,
            "{rel} drifted from pinned Bareed {BAREED_SOURCE_COMMIT} checksum"
        );
    }
}

#[test]
fn bareed_original_fixture_builds_cleanly() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = BareedOriginalSetup::new().unwrap();
    ui.set_version("0.6.57".into());
    ui.set_location(r"C:\Users\Name\AppData\Local\Programs\Bareed\current".into());
    ui.set_dark(true);
    ui.set_compact(false);
    assert!(ui.get_dark());
}

/// Renders all 20 Bareed baseline PNGs into `$MAKTAB_BAREED_BASELINE_DIR`.
#[test]
#[ignore = "writes PNG files; run on its own"]
fn render_bareed_baseline() {
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
    use slint::platform::{Platform, PlatformError, WindowAdapter, WindowEvent};
    use std::{env, fs, path::PathBuf, rc::Rc};

    struct Headless(Rc<MinimalSoftwareWindow>);
    impl Platform for Headless {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
            Ok(self.0.clone())
        }
    }

    let folder = PathBuf::from(
        env::var_os("MAKTAB_BAREED_BASELINE_DIR").unwrap_or_else(|| "bareed-baseline".into()),
    );
    fs::create_dir_all(&folder).unwrap();
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone()))).unwrap();
    window.set_size(slint::PhysicalSize::new(540, 380));

    let ui = BareedOriginalSetup::new().unwrap();
    ui.show().unwrap();
    let version = env::var("MAKTAB_SETUP_VERSION").unwrap_or_else(|_| "0.6.57".into());
    ui.set_version(version.into());
    ui.set_location(r"C:\Users\Name\AppData\Local\Programs\Bareed\current".into());

    let render = |name: &str, logical_w: u32, logical_h: u32, scale: f32| {
        let pw = (logical_w as f32 * scale).round() as u32;
        let ph = (logical_h as f32 * scale).round() as u32;
        window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        window.set_size(slint::PhysicalSize::new(pw, ph));
        slint::platform::update_timers_and_animations();
        let mut pixels = vec![slint::Rgb8Pixel::default(); (pw * ph) as usize];
        window.request_redraw();
        window.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, pw as usize);
        });
        let file = fs::File::create(folder.join(format!("{name}.png"))).unwrap();
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), pw, ph);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&bytes)
            .unwrap();
    };

    // 1. Compact EN/AR light/dark (4 states)
    for &(name, arabic, dark) in &[
        ("compact-en-dark", false, true),
        ("compact-en-light", false, false),
        ("compact-ar-dark", true, true),
        ("compact-ar-light", true, false),
    ] {
        ui.set_compact(true);
        ui.set_dark(dark);
        ui.set_arabic(arabic);
        ui.set_updating(true);
        ui.set_busy(true);
        ui.set_finished(false);
        ui.set_failed(false);
        ui.set_noted(false);
        ui.set_confirm(false);
        ui.set_message("".into());
        render(name, 340, 112, 1.0);
    }

    // 2. Full-window states + High-DPI 125%/150%/200% in dark & light (16 states -> 20 total)
    for (dark, suffix) in [(true, "dark"), (false, "light")] {
        ui.set_compact(false);
        ui.set_arabic(false);
        ui.set_dark(dark);
        ui.set_busy(false);

        // Ready install (100%, 125%, 150%, 200%)
        ui.set_updating(false);
        ui.set_confirm(false);
        ui.set_finished(false);
        ui.set_failed(false);
        ui.set_noted(false);
        ui.set_message("".into());
        render(&format!("install-en-{suffix}"), 540, 380, 1.0);
        for (scale, pct) in [(1.25f32, "125"), (1.5f32, "150"), (2.0f32, "200")] {
            render(&format!("install-en-{suffix}-{pct}"), 540, 380, scale);
        }

        // Update confirmation
        ui.set_updating(true);
        ui.set_confirm(true);
        ui.set_message(
            "Bareed is open. Setup will close it to finish, so save your work in Bareed first."
                .into(),
        );
        render(&format!("confirm-en-{suffix}"), 540, 380, 1.0);

        // Error + Copy button
        ui.set_updating(false);
        ui.set_confirm(false);
        ui.set_failed(true);
        ui.set_message("Windows refused access to that folder (os error 5).".into());
        render(&format!("error-en-{suffix}"), 540, 380, 1.0);

        // Finished with notice + Copy button
        ui.set_failed(false);
        ui.set_finished(true);
        ui.set_noted(true);
        ui.set_message("Installed for this user. Start menu shortcut could not be written.".into());
        render(&format!("notice-en-{suffix}"), 540, 380, 1.0);

        // Finished cleanly
        ui.set_noted(false);
        ui.set_message(
            "Installed for this user. Your existing mail and settings were left untouched.".into(),
        );
        render(&format!("finished-en-{suffix}"), 540, 380, 1.0);
    }
}
