// SPDX-License-Identifier: MPL-2.0
//! A small designed document in Arabic and English, drawn as an app draws
//! one: shaped glyphs with their letters, shapes, a picture and a link.
#![allow(dead_code)]
use maktab_print::pdf::{Bookmark, Canvas, Clusters, Glyph, Paint, Stroke};
use maktab_print::{Cancel, Info, Pages, Printout, Result, Setup, Source, compose};
use std::sync::{Arc, LazyLock};

static FONT: &[u8] = include_bytes!("../../../ui/fonts/Alexandria-UI.ttf");
static FACE: LazyLock<ttf_parser::Face<'static>> =
    LazyLock::new(|| ttf_parser::Face::parse(FONT, 0).unwrap());
/// Noto Naskh Arabic, cut down to the Arabic letters. It draws the dots of a
/// letter apart from its body, as many fonts do.
static NASKH: &[u8] = include_bytes!("NotoNaskhArabic-subset.ttf");
static NASKH_FACE: LazyLock<ttf_parser::Face<'static>> =
    LazyLock::new(|| ttf_parser::Face::parse(NASKH, 0).unwrap());
const IN_NASKH: &str = "يبقى بيت التجارة في شارع النخيل، ويثبت فيه خمسة وعشرون شخصا";

const INK: Paint = Paint::Solid([31, 41, 55, 255]);
const BLUE: Paint = Paint::Solid([37, 99, 235, 255]);
const SOFT: Paint = Paint::Solid([239, 244, 254, 255]);

/// The lines of every page, in reading order: what a reader must give back.
pub const LINES: [&[&str]; 3] = [
    &[
        "التقرير الربعي لأداء المبيعات",
        "حققت الشركة في الربع الثالث نموًا بنسبة 34 مقارنة بالعام الماضي",
        "افتُتح فرع جدة في 2026 مع منصة Maktab Cloud الجديدة",
        "Sales grew in every branch, and the office in Jeddah opened early.",
        "maktab.hamzalabs.dev",
    ],
    &[
        "Results by branch",
        "الرياض 5800",
        "جدة 3900",
        "الدمام 2700",
        "The first file of the office fits on five pages.",
    ],
    &[
        "خطة الربع الرابع",
        "لا يقل هامش الربح عن 18 في كل فرع",
        IN_NASKH,
        "Next steps are agreed with each branch.",
    ],
];

pub struct Report;

impl Report {
    pub fn info(&self) -> Info {
        Info {
            title: "تقرير المبيعات Q3".into(),
            language: Some("ar".into()),
            app: "Maktab".into(),
        }
    }
}

fn arabic(c: char) -> bool {
    matches!(c, '\u{600}'..='\u{6ff}')
}

/// Splits a line into runs of one direction, in reading order. Digits and
/// Latin letters run left to right; what is between two runs of different
/// directions goes the way of the line.
fn runs(text: &str, base: bool) -> Vec<(std::ops::Range<usize>, bool)> {
    let way = |c: char| (arabic(c) || c.is_alphanumeric()).then(|| arabic(c));
    let mut runs: Vec<(std::ops::Range<usize>, bool)> = Vec::new();
    for (at, c) in text.char_indices() {
        let end = at + c.len_utf8();
        let rtl = way(c).unwrap_or_else(|| {
            let before = text[..at].chars().rev().find_map(way).unwrap_or(base);
            let after = text[end..].chars().find_map(way).unwrap_or(base);
            if before == after { before } else { base }
        });
        match runs.last_mut() {
            Some((range, last)) if *last == rtl => range.end = end,
            _ => runs.push((at..end, rtl)),
        }
    }
    runs
}

/// Draws a line from its start edge: `x` is the right end of an Arabic line.
/// Returns its width.
pub fn line(canvas: &mut Canvas<'_>, text: &str, x: f32, y: f32, size: f32, paint: &Paint) -> f32 {
    let (data, drawn) = if text == IN_NASKH {
        (NASKH, &*NASKH_FACE)
    } else {
        (FONT, &*FACE)
    };
    let face = rustybuzz::Face::from_slice(data, 0).unwrap();
    let em = size / face.units_per_em() as f32;
    let base = text.chars().any(arabic) && !text.starts_with(|c: char| c.is_ascii());
    let mut shaped: Vec<_> = runs(text, base)
        .into_iter()
        .map(|(range, rtl)| {
            let mut buffer = rustybuzz::UnicodeBuffer::new();
            buffer.push_str(&text[range.clone()]);
            buffer.set_direction(if rtl {
                rustybuzz::Direction::RightToLeft
            } else {
                rustybuzz::Direction::LeftToRight
            });
            (range.start, rustybuzz::shape(&face, &[], buffer))
        })
        .collect();
    let width: f32 = shaped
        .iter()
        .flat_map(|(_, g)| g.glyph_positions())
        .map(|p| p.x_advance as f32 * em)
        .sum();
    // On paper the runs go from left to right.
    if base {
        shaped.reverse();
    }
    let mut pen = if base { x - width } else { x };
    let mut glyphs = Vec::new();
    for (start, run) in &shaped {
        for (info, position) in run.glyph_infos().iter().zip(run.glyph_positions()) {
            glyphs.push(Glyph {
                face: drawn,
                id: info.glyph_id as u16,
                size,
                x: pen + position.x_offset as f32 * em,
                y: y - position.y_offset as f32 * em,
                advance: position.x_advance as f32 * em,
                start: start + info.cluster as usize,
            });
            pen += position.x_advance as f32 * em;
        }
    }
    let clusters = Clusters::new(glyphs.iter().map(|g| g.start), text.len());
    canvas.text(text, &glyphs, &clusters, paint);
    width
}

/// A small PNG: blue fading to white, half of it see-through.
fn picture() -> Arc<[u8]> {
    let image = image::RgbaImage::from_fn(64, 32, |x, y| {
        image::Rgba([
            37 + 3 * x as u8,
            99 + 2 * x as u8,
            235,
            if y < 16 { 255 } else { 128 },
        ])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner().into()
}

impl Pages for Report {
    fn count(&self) -> usize {
        LINES.len()
    }
    fn size(&self, _: usize) -> (f32, f32) {
        (595.276, 841.89)
    }
    fn draw(&self, page: usize, canvas: &mut Canvas<'_>, cancel: &Cancel) -> Result<()> {
        cancel.check()?;
        let mut y = 110.;
        canvas.fill_rect(64., 64., 48., 4., &BLUE);
        for (index, text) in LINES[page].iter().enumerate() {
            let size = if index == 0 { 22. } else { 11.5 };
            let from_right = text.starts_with(arabic);
            let x = if from_right { 531. } else { 64. };
            if page == 1 && (1..4).contains(&index) {
                canvas.fill_rect(64., y - 17., 467., 26., &SOFT);
                canvas.line((64., y + 9.), (531., y + 9.), &BLUE, &Stroke::new(0.5));
            }
            let link = text.starts_with("maktab.");
            let paint = if index == 0 || link { BLUE } else { INK };
            let width = line(canvas, text, x, y, size, &paint);
            if link {
                canvas.link(
                    x,
                    y - size,
                    width,
                    size * 1.3,
                    "https://maktab.hamzalabs.dev/",
                );
            }
            y += if index == 0 { 40. } else { 30. };
        }
        if page == 0 {
            canvas.picture(&picture(), 64., y, 467., 180.);
        }
        Ok(())
    }
    fn bookmarks(&self) -> Vec<Bookmark> {
        LINES
            .iter()
            .enumerate()
            .map(|(page, lines)| Bookmark {
                title: lines[0].into(),
                level: 1,
                page,
                top: 88.,
            })
            .collect()
    }
}

impl Source for Report {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        compose(&self.info(), self, setup, cancel)
    }
}
