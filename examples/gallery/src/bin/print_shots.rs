// SPDX-License-Identifier: MPL-2.0
//! Render the print window with the sample document, at twice the pixels and
//! without opening a window:
//! `cargo run -p maktab-kit-gallery --bin print_shots -- <folder>`.
//!
//! The printers are made up; nothing is printed.
#[path = "../../../../print/tests/sample/mod.rs"]
mod sample;

use maktab_kit::print::session::{Config, Extra, Printers};
use maktab_kit::print::system::{JobOptions, Printer};
use maktab_kit::print::{Cancel, Printout, Result};
use maktab_kit_gallery::{PrintSample, PrintState, print_window};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, Rgb8Pixel};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

const WIDTH: u32 = 2360;
const HEIGHT: u32 = 1560;

struct Headless(Rc<MinimalSoftwareWindow>);
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

struct Office;
impl Printers for Office {
    fn list(&self) -> Result<Vec<Printer>> {
        let printer = |name: &str, color, default| Printer {
            name: name.into(),
            title: name.into(),
            default,
            duplex: true,
            color,
        };
        Ok(vec![
            printer("Office colour printer", true, true),
            printer("Laser, 2nd floor", false, false),
        ])
    }
    fn print(&self, _: &Printout, _: &JobOptions, _: &Cancel) -> Result<()> {
        Ok(())
    }
}

fn draw(window: &MinimalSoftwareWindow) -> Vec<Rgb8Pixel> {
    slint::platform::update_timers_and_animations();
    let mut pixels = vec![Rgb8Pixel::default(); (WIDTH * HEIGHT) as usize];
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render(&mut pixels, WIDTH as usize);
    });
    pixels
}

fn save(window: &MinimalSoftwareWindow, path: &Path) {
    let pixels = draw(window);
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

/// There is no event loop here to bring the news, so the window is asked.
fn settle(ui: &PrintSample, window: &MinimalSoftwareWindow) {
    let state = ui.global::<PrintState>();
    let end = Instant::now() + Duration::from_secs(60);
    draw(window);
    loop {
        state.invoke_refresh();
        if !state.get_busy() && state.get_preview().size().width > 0 {
            // The picture for the last choice may still be on its way.
            std::thread::sleep(Duration::from_millis(400));
            state.invoke_refresh();
            return;
        }
        assert!(Instant::now() < end, "the preview never came");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn main() {
    let folder = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| ".".into()));
    std::fs::create_dir_all(&folder).expect("screenshot folder");
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone()))).expect("platform");
    window.set_size(slint::PhysicalSize::new(WIDTH, HEIGHT));
    let ui = PrintSample::new().expect("the print sample");
    ui.window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 2. });
    ui.show().expect("show");
    let state = ui.global::<PrintState>();
    ui.set_accent(slint::Color::from_rgb_u8(0x25, 0x63, 0xeb));

    for (name, rtl, dark) in [
        ("ar-dark", true, true),
        ("ar-light", true, false),
        ("en-dark", false, true),
        ("en-light", false, false),
    ] {
        ui.set_rtl(rtl);
        ui.set_dark(dark);
        let mut config = Config::new(rtl, "Report");
        config.extras.push(Extra {
            id: "comments",
            label: ("Comments", "التعليقات"),
            choices: Vec::new(),
        });
        print_window::open(
            &ui,
            config,
            Arc::new(sample::Report),
            print_window::Hooks {
                printers: Arc::new(Office),
                ..Default::default()
            },
        );
        settle(&ui, &window);
        save(&window, &folder.join(format!("print-{name}@2x.png")));
        // The question before a running job is stopped.
        state.set_asking(true);
        draw(&window);
        save(&window, &folder.join(format!("print-stop-{name}@2x.png")));
        state.set_saving(true);
        draw(&window);
        save(
            &window,
            &folder.join(format!("print-unsaved-{name}@2x.png")),
        );
        state.set_saving(false);
        state.set_asking(false);

        // On other paper, in black and white, with a mistake in the pages.
        state.invoke_choose("printer".into(), 1);
        state.invoke_choose("paper".into(), 5);
        state.invoke_choose("orientation".into(), 2);
        state.invoke_choose("scale".into(), 2);
        settle(&ui, &window);
        state.invoke_go_to(1);
        settle(&ui, &window);
        state.invoke_write("pages".into(), "2-3, 40-".into());
        state.invoke_write("copies".into(), "0".into());
        settle(&ui, &window);
        save(
            &window,
            &folder.join(format!("print-choices-{name}@2x.png")),
        );

        // A low window with more notes than it has room for.
        ui.set_tall(420.);
        let why = [
            "This file is protected by a password. A PDF would not be.",
            "الملف محمي بكلمة مرور، ولن يكون ملف PDF كذلك.",
        ][usize::from(rtl)];
        let notes = [
            "2 comments are not printed. 3 pages could not be prepared and are blank. The printer uses one paper size for all pages. Larger pages become smaller.",
            "لا يُطبع تعليقان. تعذّر تجهيز 3 صفحات وتُطبع بيضاء. تستخدم الطابعة مقاس ورق واحدًا لكل الصفحات. تُصغَّر الصفحات الأكبر.",
        ][usize::from(rtl)];
        state.set_notes(format!("{why} {notes} {notes}").into());
        state.set_why_not_saved(why.into());
        state.set_can_save(false);
        state.set_failed(true);
        state.set_message(
            [
                "Some parts of this document could not be drawn.",
                "تعذّر رسم بعض أجزاء هذا المستند.",
            ][usize::from(rtl)]
            .into(),
        );
        draw(&window);
        save(&window, &folder.join(format!("print-notes-{name}@2x.png")));
        ui.set_tall(780.);
        state.invoke_close();
        slint::platform::update_timers_and_animations();
    }
}
