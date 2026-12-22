// SPDX-License-Identifier: MPL-2.0
//! Renders the verbatim baseline of Bareed's original `packaging/setup.slint`
//! into `$MAKTAB_BAREED_BASELINE_DIR` (used by CI's `compare.py` against
//! `maktab-setup` built with `MAKTAB_SETUP_BRAND=bareed` to prove 0 changed
//! pixels in light and dark, main and compact views).

use slint::ComponentHandle;

slint::slint! {
    #[edition = "1.19"]
    export { BareedOriginalSetup } from "tests/fixtures/bareed_original.slint";
}

#[test]
fn bareed_original_fixture_builds_cleanly() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = BareedOriginalSetup::new().unwrap();
    ui.set_version("0.6.57".into());
    ui.set_location(r"C:\Users\Name\AppData\Local\Programs\Bareed".into());
    ui.set_dark(true);
    ui.set_compact(false);
    assert!(ui.get_dark());
}

/// Renders Bareed's baseline PNGs into `$MAKTAB_BAREED_BASELINE_DIR`.
#[test]
#[ignore = "writes PNG files; run on its own"]
fn render_bareed_baseline() {
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
    use slint::platform::{Platform, PlatformError, WindowAdapter};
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
    ui.set_location(r"C:\Users\Name\AppData\Local\Programs\Bareed".into());

    let shots: &[(&str, bool, bool, bool, u32, u32)] = &[
        ("install-en-dark", false, true, false, 540, 380),
        ("install-en-light", false, false, false, 540, 380),
        ("compact-en-dark", false, true, true, 340, 112),
        ("compact-en-light", false, false, true, 340, 112),
        ("compact-ar-dark", true, true, true, 340, 112),
        ("compact-ar-light", true, false, true, 340, 112),
    ];

    for &(name, arabic, dark, compact, w, h) in shots {
        ui.set_compact(compact);
        ui.set_dark(dark);
        ui.set_arabic(arabic);
        ui.set_updating(compact);
        ui.set_busy(compact);
        ui.set_finished(false);
        ui.set_failed(false);
        ui.set_noted(false);
        ui.set_message("".into());
        window.set_size(slint::PhysicalSize::new(w, h));
        slint::platform::update_timers_and_animations();
        let mut pixels = vec![slint::Rgb8Pixel::default(); (w * h) as usize];
        window.request_redraw();
        window.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, w as usize);
        });
        let file = fs::File::create(folder.join(format!("{name}.png"))).unwrap();
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), w, h);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&bytes)
            .unwrap();
    }
}
