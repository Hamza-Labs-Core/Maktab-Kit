// SPDX-License-Identifier: MPL-2.0
//! The title bars with a graphic, drawn with the software renderer without
//! opening a window:
//! `cargo run -p maktab-kit-gallery --bin graphic_shots -- <folder>`.
//!
//! `cashmere-<app>-<language>-<theme>@<scale>.png`: the cashmere of each app.
//! `cashmere-wide-*` is a window of 1920px, and one of 2560px, wider than the
//! cloth, where it repeats.
//!
//! `cashmere-document-*` is a dark document window, `cashmere-buttons-*` one
//! with the page, help and settings buttons.
//!
//! In the others the graphic is a plain test picture (black and white stripes,
//! the hardest there is to read on) with the app's accent as its tint, both as strong as the
//! kit allows: `test-<app>-…` for the seven accents, `test-stretched-…`, and
//! `none-…` without a graphic. Every picture shows `TitleBar`, `PlainTitleBar`
//! and a bar the app draws itself.
use maktab_kit_gallery::{
    Accents, BarGraphic, BareedTheme, GraphicSample, MaktabHelp, MaktabSettings, PageSample,
    PageView, TEST_TILE, Tokens, test_picture,
};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, Rgb8Pixel};
use std::path::{Path, PathBuf};
use std::rc::Rc;

const WIDTH: f32 = 1100.;
const HEIGHT: f32 = 118.;

struct Headless(Rc<MinimalSoftwareWindow>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn save(window: &MinimalSoftwareWindow, scale: f32, path: &Path) {
    save_wide(window, WIDTH, scale, path);
}

fn save_wide(window: &MinimalSoftwareWindow, wide: f32, scale: f32, path: &Path) {
    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: scale,
    });
    let (width, height) = ((wide * scale) as u32, (HEIGHT * scale) as u32);
    window.set_size(slint::PhysicalSize::new(width, height));
    slint::platform::update_timers_and_animations();
    let mut pixels = vec![Rgb8Pixel::default(); (width * height) as usize];
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render(&mut pixels, width as usize);
    });
    let file = std::fs::File::create(path).expect("create picture");
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    encoder
        .write_header()
        .and_then(|mut w| w.write_image_data(&bytes))
        .expect("write picture");
    println!("{}", path.display());
}

fn main() {
    let folder = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| ".".into()));
    std::fs::create_dir_all(&folder).expect("picture folder");
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone()))).expect("platform");
    let ui = GraphicSample::new().expect("the sample");
    ui.show().expect("show");
    let (tokens, theme) = (ui.global::<Tokens>(), ui.global::<BareedTheme>());
    tokens.set_reduced_motion(true);

    let accents = ui.global::<Accents>();
    let apps = [
        ("maktab", accents.get_maktab()),
        ("nosos", accents.get_nosos()),
        ("jadawel", accents.get_jadawel()),
        ("shara2e7", accents.get_shara2e7()),
        ("wathaeq", accents.get_wathaeq()),
        ("rosoom", accents.get_rosoom()),
        ("bareed", accents.get_bareed()),
    ];
    for (index, (app, accent)) in apps.into_iter().enumerate() {
        ui.set_app(index as i32);
        tokens.set_accent(accent);
        let graphic = BarGraphic {
            picture: test_picture(false),
            picture_rtl: test_picture(true),
            tile_width: TEST_TILE,
            strength: 1.,
            tint: accent,
            tint_strength: 1.,
            ..Default::default()
        };
        for (look, rtl, dark) in [
            ("arabic-dark", true, true),
            ("arabic-light", true, false),
            ("english-dark", false, true),
            ("english-light", false, false),
        ] {
            tokens.set_rtl(rtl);
            tokens.set_dark(dark);
            theme.set_rtl(rtl);
            theme.set_dark(dark);
            if index > 0 {
                ui.set_graphic(ui.invoke_cashmere(index as i32, dark));
                for (scale, called) in [(1_f32, "1x"), (1.25, "1.25x"), (1.5, "1.5x"), (2., "2x")] {
                    if scale.fract() != 0. && app != "nosos" {
                        continue;
                    }
                    let file = format!("cashmere-{app}-{look}@{called}.png");
                    save(&window, scale, &folder.join(file));
                }
            }
            if app == "nosos" {
                for wide in [1920., 2560.] {
                    let file = format!("cashmere-wide-{look}-{wide}.png");
                    save_wide(&window, wide, 1., &folder.join(file));
                }
                if dark {
                    tokens.set_document_chrome(true);
                    let file = format!("cashmere-document-{look}@1x.png");
                    save(&window, 1., &folder.join(file));
                    let (help, settings) =
                        (ui.global::<MaktabHelp>(), ui.global::<MaktabSettings>());
                    let page = ui.global::<PageView>();
                    help.set_ready(true);
                    settings.set_ready(true);
                    page.set_samples(slint::ModelRc::from([PageSample::default()]));
                    let file = format!("cashmere-buttons-{look}@1x.png");
                    save_wide(&window, 1200., 1., &folder.join(file));
                    help.set_ready(false);
                    settings.set_ready(false);
                    page.set_samples(slint::ModelRc::default());
                    tokens.set_document_chrome(false);
                }
            }
            let name = |what: &str, scale: &str| folder.join(format!("{what}-{look}@{scale}.png"));
            ui.set_graphic(graphic.clone());
            save(&window, 1., &name(&format!("test-{app}"), "1x"));
            // The rest once: it is the same for every accent.
            if app != "nosos" {
                continue;
            }
            ui.set_graphic(BarGraphic {
                stretched: true,
                ..graphic.clone()
            });
            save(&window, 1., &name("test-stretched", "1x"));
            ui.set_graphic(BarGraphic::default());
            save(&window, 1., &name("none", "1x"));
        }
    }
}
