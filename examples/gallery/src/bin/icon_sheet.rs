// SPDX-License-Identifier: MPL-2.0
//! Draw every image icon of the kit at 16, 20 and 24 px, dark and light, at
//! one and two pixels per logical pixel, without opening a window:
//! `cargo run -p maktab-kit-gallery --bin icon_sheet -- <folder>`.
use maktab_kit_gallery::{IconSheet, Tokens};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter, WindowEvent};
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
    let file = std::fs::File::create(path).expect("create the sheet");
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    encoder
        .write_header()
        .and_then(|mut w| w.write_image_data(&bytes))
        .expect("write the sheet");
    println!("{}", path.display());
}

fn main() {
    let folder = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| ".".into()));
    std::fs::create_dir_all(&folder).expect("screenshot folder");

    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone()))).expect("platform");
    let ui = IconSheet::new().expect("the icon sheet");
    let (width, height) = (ui.get_sheet_width() as u32, ui.get_sheet_height() as u32);
    ui.show().expect("show");

    for scale in [1, 2] {
        window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale as f32,
        });
        window.set_size(slint::PhysicalSize::new(width * scale, height * scale));
        for (name, dark) in [("dark", true), ("light", false)] {
            ui.global::<Tokens>().set_dark(dark);
            let path = folder.join(format!("icons-{name}-{scale}x.png"));
            save(&window, width * scale, height * scale, &path);
        }
    }
}
