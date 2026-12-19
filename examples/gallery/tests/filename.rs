// SPDX-License-Identifier: MPL-2.0
//! The document title reads as it was typed, with the extension last, in
//! both UI languages and for Arabic, Latin and mixed names.
//!
//! Bidi reordering happens only when text is shaped, so this test renders
//! the real title bar with the software renderer (no window opens) and checks
//! the pixels: the name without its extension must be drawn exactly where the
//! full name starts, so the extension can only come after it. Shown with the
//! wrong isolate, "تقرير.docx" draws as "docx.تقرير" and the start differs.
use i_slint_backend_testing::ElementHandle;
use maktab_kit_gallery::{Gallery, KitText, Tokens, wire};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter};
use slint::{ComponentHandle, Rgb8Pixel};
use std::rc::Rc;

const WIDTH: u32 = 1440;
const HEIGHT: u32 = 900;

struct Headless(Rc<MinimalSoftwareWindow>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

/// The drawn title: the rows and columns of the title box, as luminance.
struct Title {
    width: usize,
    height: usize,
    luma: Vec<i32>,
}

impl Title {
    fn at(&self, x: usize, y: usize) -> i32 {
        self.luma[y * self.width + x]
    }

    /// The first and last columns with any text ink in them.
    fn ink(&self) -> (usize, usize) {
        let background = self.at(0, 0);
        let inked: Vec<usize> = (0..self.width)
            .filter(|&x| (0..self.height).any(|y| (self.at(x, y) - background).abs() > 40))
            .collect();
        assert!(!inked.is_empty(), "the title draws some text");
        (inked[0], inked[inked.len() - 1])
    }
}

fn draw(window: &MinimalSoftwareWindow, ui: &Gallery, name: &str) -> Title {
    ui.set_document(name.into());
    slint::platform::update_timers_and_animations();
    let mut pixels = vec![Rgb8Pixel::default(); (WIDTH * HEIGHT) as usize];
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render(&mut pixels, WIDTH as usize);
    });
    let label = format!("{}: {name}", ui.global::<KitText>().get_document_title());
    let title = ElementHandle::find_by_accessible_label(ui, &label)
        .next()
        .unwrap_or_else(|| panic!("the title box labelled {label:?}"));
    let (p, s) = (title.absolute_position(), title.size());
    // Stay inside the box's 1px border.
    let (x0, y0) = (p.x as usize + 2, p.y as usize + 2);
    let (width, height) = (s.width as usize - 4, s.height as usize - 4);
    let mut luma = Vec::with_capacity(width * height);
    for y in y0..y0 + height {
        for x in x0..x0 + width {
            let px = pixels[y * WIDTH as usize + x];
            luma.push((px.r as i32 * 3 + px.g as i32 * 6 + px.b as i32) / 10);
        }
    }
    Title {
        width,
        height,
        luma,
    }
}

/// How far, on average in pixels, the ink of `a` from column `ax` sits from
/// the ink of `b` from column `bx`, over `span` columns (the distance between
/// the two drawings' ink spread along the line). The same drawing on another
/// subpixel offset, as right-aligned text lands, is well under a pixel away;
/// a reordered name is many pixels away.
fn displacement(a: &Title, ax: usize, b: &Title, bx: usize, span: usize) -> f64 {
    let column = |t: &Title, x: usize| -> f64 {
        let background = t.at(0, 0);
        (0..t.height)
            .map(|y| (t.at(x, y) - background).abs() as f64)
            .sum()
    };
    let (mut ca, mut cb, mut apart, mut total) = (0., 0., 0., 0.);
    for x in 0..span {
        ca += column(a, ax + x);
        cb += column(b, bx + x);
        apart += (ca - cb).abs();
        total = cb;
    }
    apart / total
}

#[test]
fn file_names_read_as_typed_with_the_extension_last() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone()))).expect("platform");
    window.set_size(slint::PhysicalSize::new(WIDTH, HEIGHT));
    let ui = Gallery::new().unwrap();
    wire(&ui);
    ui.show().unwrap();
    let tokens = ui.global::<Tokens>();

    let names = [
        ("تقرير_المبيعات_الربع_الثالث", ".docx"),
        ("Q3_sales_report", ".docx"),
        ("تقرير Q3 النهائي", ".pdf"),
        ("Budget ميزانية 2025", ".xlsx"),
        ("عقد", ".pdf"),
    ];
    for rtl in [true, false] {
        tokens.set_rtl(rtl);
        for (stem, extension) in names {
            let full = draw(&window, &ui, &format!("{stem}{extension}"));
            let alone = draw(&window, &ui, stem);
            let (full_start, full_end) = full.ink();
            let (stem_start, stem_end) = alone.ink();
            let stem_width = stem_end - stem_start;
            let ui_language = if rtl { "Arabic" } else { "English" };
            // The extension adds ink after the name, never before it.
            assert!(
                full_end - full_start > stem_width + 8,
                "{ui_language} UI, {stem}{extension}: the extension is drawn"
            );
            // Skip the name's last two columns, which touch the extension.
            let off = displacement(&full, full_start, &alone, stem_start, stem_width - 2);
            assert!(
                off < 1.5,
                "{ui_language} UI, {stem}{extension}: the name must start the title \
                 and the extension come last (its ink is {off:.1}px away)"
            );
        }
    }
}
