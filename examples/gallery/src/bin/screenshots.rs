// SPDX-License-Identifier: MPL-2.0
//! Render the gallery with the software renderer, without opening a window:
//! `cargo run -p maktab-kit-gallery --bin screenshots -- <folder> [width height]`.
//!
//! Writes Arabic and English, dark and light, plus the open command palette,
//! the open suite switcher, tooltips near each window edge, and the title
//! bar's icon buttons and saved state with their tooltips, and the title bar
//! with Arabic, English and mixed file names, as PNG files.
use i_slint_backend_testing::ElementHandle;
use maktab_kit_gallery::{Gallery, KitText, Tokens, TooltipState, wire};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Rgb8Pixel};
use std::path::{Path, PathBuf};
use std::rc::Rc;

struct Headless(Rc<MinimalSoftwareWindow>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn render(window: &MinimalSoftwareWindow, width: u32, height: u32) -> Vec<Rgb8Pixel> {
    slint::platform::update_timers_and_animations();
    let mut pixels = vec![Rgb8Pixel::default(); (width * height) as usize];
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render(&mut pixels, width as usize);
    });
    pixels
}

fn save(window: &MinimalSoftwareWindow, width: u32, height: u32, path: &Path) {
    let pixels = render(window, width, height);
    write_png(&pixels, width, height, path);
}

fn write_png(pixels: &[Rgb8Pixel], width: u32, height: u32, path: &Path) {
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

/// Rest the pointer at (x, y) for longer than the tooltip delay.
fn hover(ui: &Gallery, x: f32, y: f32) {
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(x, y),
    });
    // Let the tooltip's timer see that it should run, then wait it out.
    slint::platform::update_timers_and_animations();
    let delay = ui.global::<TooltipState>().get_delay();
    std::thread::sleep(std::time::Duration::from_millis(delay.max(0) as u64 + 50));
    slint::platform::update_timers_and_animations();
}

/// Rest the pointer on the middle of the element with this accessible name.
fn hover_label(ui: &Gallery, label: &str) {
    let e = ElementHandle::find_by_accessible_label(ui, label)
        .next()
        .unwrap_or_else(|| panic!("an element labelled {label:?}"));
    let (p, s) = (e.absolute_position(), e.size());
    hover(ui, p.x + s.width / 2., p.y + s.height / 2.);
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

    // Tooltips, shown by resting the pointer on a control: the four corner
    // buttons (the bubble flips above at the bottom and to the end at the
    // far edge), the close button at the top edge, and a long wrapped tip.
    let (w, h) = (width as f32, height as f32);
    for (lang, rtl) in [("arabic", true), ("english", false)] {
        for dark in [true, false] {
            let theme = if dark { "dark" } else { "light" };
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
            // Corner buttons are 28px, 10px in from the body (below the 40px bar).
            let (start, end) = if rtl { (w - 24., 24.) } else { (24., w - 24.) };
            let close = if rtl { 16. } else { w - 16. };
            for (name, x, y) in [
                ("top-start", start, 64.),
                ("top-end", end, 64.),
                ("bottom-start", start, h - 24.),
                ("bottom-end", end, h - 24.),
                ("titlebar-close", close, 20.),
            ] {
                hover(&ui, x, y);
                save(
                    &window,
                    width,
                    height,
                    &folder.join(format!("tooltip-{name}-{lang}-{theme}.png")),
                );
            }
            hover(&ui, w / 2., h / 2.);
            // The title bar: save, theme and language are icon buttons, the
            // saved state an icon; each tooltip is the control's name.
            let t = ui.global::<KitText>();
            ui.set_saved(true);
            for (name, label) in [
                ("save", t.get_save_hint()),
                ("theme", t.get_theme_hint()),
                ("language", t.get_language_hint()),
                ("saved", t.get_saved()),
            ] {
                hover_label(&ui, &label);
                save(
                    &window,
                    width,
                    height,
                    &folder.join(format!("tooltip-titlebar-{name}-{lang}-{theme}.png")),
                );
                hover(&ui, w / 2., h / 2.);
            }
            ui.set_saved(false);
            hover_label(&ui, &t.get_unsaved());
            save(
                &window,
                width,
                height,
                &folder.join(format!("tooltip-titlebar-unsaved-{lang}-{theme}.png")),
            );
            hover(&ui, w / 2., h / 2.);
            ui.set_saved(true);
        }
        // A long tooltip wraps at the bubble's maximum width.
        tokens.set_dark(true);
        let tips = ui.global::<TooltipState>();
        let text = if rtl {
            "تلميح طويل: يلتف النص الطويل على عدة أسطر بعرض أقصى ثابت، ويبقى داخل النافذة دائماً."
        } else {
            "A long tooltip: long text wraps onto several lines at a fixed maximum width and always stays inside the window."
        };
        let id = tips.invoke_claim();
        let x = if rtl { 30. } else { w - 58. };
        tips.invoke_request(id, text.into(), x, h / 2., 28., 28., true);
        save(
            &window,
            width,
            height,
            &folder.join(format!("tooltip-wrapped-{lang}-dark.png")),
        );
        tips.invoke_release(id);
    }

    // Twice the pixels, to check the icon drawings up close.
    for (name, rtl, dark) in [("english-light", false, false), ("arabic-dark", true, true)] {
        tokens.set_rtl(rtl);
        tokens.set_dark(dark);
        window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 2. });
        window.set_size(slint::PhysicalSize::new(width * 2, height * 2));
        save(
            &window,
            width * 2,
            height * 2,
            &folder.join(format!("{name}-2x.png")),
        );
    }
    window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1. });

    // A narrow window, to check the zones do not overlap.
    tokens.set_rtl(true);
    window.set_size(slint::PhysicalSize::new(1000, 640));
    save(&window, 1000, 640, &folder.join("arabic-dark-1000.png"));
    tokens.set_rtl(false);
    save(&window, 1000, 640, &folder.join("english-dark-1000.png"));

    // File names in the title bar: each one reads as typed, extension last.
    window.set_size(slint::PhysicalSize::new(width, height));
    let names = [
        "تقرير_المبيعات_الربع_الثالث.docx",
        "Q3_sales_report.docx",
        "تقرير Q3 النهائي.pdf",
        "Budget ميزانية 2025.xlsx",
        "عقد_الإيجار",
    ];
    let bar = tokens.get_titlebar_height() as u32;
    for (lang, rtl) in [("arabic", true), ("english", false)] {
        for (theme, dark) in [("dark", true), ("light", false)] {
            tokens.set_rtl(rtl);
            tokens.set_dark(dark);
            let mut strips = Vec::new();
            for name in names {
                ui.set_document(name.into());
                let pixels = render(&window, width, height);
                strips.extend_from_slice(&pixels[..(width * bar) as usize]);
            }
            write_png(
                &strips,
                width,
                bar * names.len() as u32,
                &folder.join(format!("filenames-{lang}-{theme}.png")),
            );
        }
    }
}
