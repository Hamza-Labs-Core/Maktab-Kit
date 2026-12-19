// SPDX-License-Identifier: MPL-2.0
//! Render the Bareed model (`BareedModel`: the kit's Bareed-theme title bar,
//! ribbon actions, state marks, menu and tooltip) with the software renderer,
//! without opening a window:
//! `cargo run -p maktab-kit-gallery --bin bareed_shots -- <folder>`.
//!
//! Writes Arabic and English, dark and light: the window, the window with its
//! menu open, and the window with the tooltip of the maximize button, shown
//! by resting the pointer on it. These are apart from `screenshots`, whose
//! pictures of the kit's older parts are compared with v0.3.0.
use maktab_kit_gallery::{BareedModel, BareedTheme};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Rgb8Pixel};
use std::path::{Path, PathBuf};
use std::rc::Rc;

const WIDTH: u32 = 1180;
const HEIGHT: u32 = 740;

struct Headless(Rc<MinimalSoftwareWindow>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn save(window: &MinimalSoftwareWindow, path: &Path) {
    slint::platform::update_timers_and_animations();
    let mut pixels = vec![Rgb8Pixel::default(); (WIDTH * HEIGHT) as usize];
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render(&mut pixels, WIDTH as usize);
    });
    let file = std::fs::File::create(path).expect("create screenshot");
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), WIDTH, HEIGHT);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    encoder
        .write_header()
        .and_then(|mut w| w.write_image_data(&bytes))
        .expect("write screenshot");
    println!("{}", path.display());
}

/// Rest the pointer at (x, y) for longer than the 500ms a tooltip waits.
fn rest(ui: &BareedModel, x: f32, y: f32) {
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(x, y),
    });
    // Let the button's timer see that it should run, then wait it out.
    slint::platform::update_timers_and_animations();
    std::thread::sleep(std::time::Duration::from_millis(650));
    slint::platform::update_timers_and_animations();
}

fn main() {
    let folder = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| ".".into()));
    std::fs::create_dir_all(&folder).expect("screenshot folder");

    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone()))).expect("platform");
    window.set_size(slint::PhysicalSize::new(WIDTH, HEIGHT));
    let ui = BareedModel::new().expect("the Bareed model");
    ui.show().expect("show");
    let theme = ui.global::<BareedTheme>();

    for (name, rtl, dark) in [
        ("arabic-dark", true, true),
        ("arabic-light", true, false),
        ("english-dark", false, true),
        ("english-light", false, false),
    ] {
        theme.set_rtl(rtl);
        theme.set_dark(dark);
        save(&window, &folder.join(format!("bareed-model-{name}.png")));

        ui.set_menu_open(true);
        save(
            &window,
            &folder.join(format!("bareed-model-menu-{name}.png")),
        );
        ui.set_menu_open(false);

        rest(&ui, ui.get_maximize_x() + ui.get_maximize_width() / 2., 19.);
        save(
            &window,
            &folder.join(format!("bareed-model-tooltip-{name}.png")),
        );
        rest(&ui, WIDTH as f32 / 2., HEIGHT as f32 - 60.);
    }
}
