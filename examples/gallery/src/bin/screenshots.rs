// SPDX-License-Identifier: MPL-2.0
//! Render the gallery with the software renderer, without opening a window:
//! `cargo run -p maktab-kit-gallery --bin screenshots -- <folder> [width height]`.
//!
//! Writes Arabic and English, dark and light, plus the open command palette
//! and the open suite switcher, as PNG files.
use maktab_kit_gallery::{Gallery, Tokens, wire};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter};
use slint::{ComponentHandle, Rgb8Pixel};
use std::path::{Path, PathBuf};
use std::rc::Rc;

struct Headless(Rc<MinimalSoftwareWindow>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn save(window: &MinimalSoftwareWindow, width: u32, height: u32, path: &Path) {
    slint::platform::update_timers_and_animations();
    let mut pixels = vec![Rgb8Pixel::default(); (width * height) as usize];
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render(&mut pixels, width as usize);
    });
    let file = std::fs::File::create(path).expect("create screenshot");
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    encoder
        .write_header()
        .and_then(|mut w| w.write_image_data(&bytes))
        .expect("write screenshot");
    println!("{}", path.display());
}

fn main() {
    let mut args = std::env::args().skip(1);
    let folder = PathBuf::from(args.next().unwrap_or_else(|| ".".into()));
    let width: u32 = args.next().and_then(|a| a.parse().ok()).unwrap_or(1440);
    let height: u32 = args.next().and_then(|a| a.parse().ok()).unwrap_or(900);
    std::fs::create_dir_all(&folder).expect("screenshot folder");

    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone()))).expect("platform");
    window.set_size(slint::PhysicalSize::new(width, height));
    let ui = Gallery::new().expect("gallery");
    wire(&ui);
    ui.show().expect("show");
    let tokens = ui.global::<Tokens>();

    for (name, rtl, dark) in [
        ("arabic-dark", true, true),
        ("arabic-light", true, false),
        ("english-dark", false, true),
        ("english-light", false, false),
    ] {
        tokens.set_rtl(rtl);
        tokens.set_dark(dark);
        ui.set_document(
            if rtl {
                "تقرير_المبيعات_الربع_الثالث.docx"
            } else {
                "Q3_sales_report.docx"
            }
            .into(),
        );
        save(&window, width, height, &folder.join(format!("{name}.png")));
    }

    for (name, rtl) in [("arabic", true), ("english", false)] {
        tokens.set_rtl(rtl);
        tokens.set_dark(true);
        ui.set_document(
            if rtl {
                "تقرير_المبيعات_الربع_الثالث.docx"
            } else {
                "Q3_sales_report.docx"
            }
            .into(),
        );
        ui.invoke_open_palette();
        save(
            &window,
            width,
            height,
            &folder.join(format!("palette-{name}-dark.png")),
        );
        slint::platform::update_timers_and_animations();
        maktab_kit::window::close_popups(ui.window());
        ui.invoke_open_switcher();
        save(
            &window,
            width,
            height,
            &folder.join(format!("switcher-{name}-dark.png")),
        );
        maktab_kit::window::close_popups(ui.window());
    }

    // A narrow window, to check the zones do not overlap.
    tokens.set_rtl(true);
    window.set_size(slint::PhysicalSize::new(1000, 640));
    save(&window, 1000, 640, &folder.join("arabic-dark-1000.png"));
    tokens.set_rtl(false);
    save(&window, 1000, 640, &folder.join("english-dark-1000.png"));
}
