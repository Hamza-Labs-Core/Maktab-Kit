// SPDX-License-Identifier: MPL-2.0
//! The sample document as PDF. With `MAKTAB_PRINT_OUT` set to a folder the
//! files are left there for `check_pdf.py`, which reads them with programs
//! that share no code with this crate.
mod sample;

use maktab_print::pdf::{Canvas, Writer};
use maktab_print::preview::{Pixels, Preview};
use maktab_print::setup::{Orientation, Paper, Scale};
use maktab_print::{Cancel, Error, Info, Printout, Setup, Source};
use sample::Report;
use std::sync::Arc;

fn build(setup: &Setup) -> Printout {
    Report.build(setup, &Cancel::default()).unwrap()
}

fn keep(name: &str, job: &Printout) {
    if let Some(folder) = std::env::var_os("MAKTAB_PRINT_OUT") {
        let folder = std::path::PathBuf::from(folder);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(name), &job.pdf).unwrap();
        let lines: Vec<String> = sample::LINES.iter().map(|page| page.join("\n")).collect();
        std::fs::write(folder.join("expected.txt"), lines.join("\n\u{c}\n")).unwrap();
    }
}

/// The dark pixels of a page, and its picture.
fn ink(job: &Printout, page: usize) -> usize {
    let preview = Preview::open(Arc::new(job.pdf.clone())).unwrap();
    let pixels = preview.page(page, 1., &Cancel::default()).unwrap();
    assert!(pixels.rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
    pixels
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[0] < 128)
        .count()
}

#[test]
fn the_document_as_it_is() {
    let job = build(&Setup::default());
    keep("document.pdf", &job);
    assert_eq!(job.sheets, [(595.276, 841.89); 3]);
    assert!(!job.partial);
    for page in 0..3 {
        assert!(ink(&job, page) > 500, "page {page} is empty");
    }
    // The subset, and not the whole font, is in the file.
    assert!(job.pdf.len() < 200_000, "{} bytes", job.pdf.len());
}

#[test]
fn chosen_pages_on_other_paper() {
    let job = build(&Setup {
        pages: "3, 1".into(),
        paper: Paper::Letter,
        orientation: Orientation::Landscape,
        scale: Scale::Fit,
        ..Setup::default()
    });
    keep("letter-landscape.pdf", &job);
    assert_eq!(job.sheets, [(792., 612.); 2]);
    assert!(ink(&job, 0) > 100 && ink(&job, 1) > 100);
}

#[test]
fn the_same_document_gives_the_same_file() {
    assert_eq!(build(&Setup::default()), build(&Setup::default()));
}

#[test]
fn nothing_to_print_and_nobody_waiting() {
    let report = Report;
    let setup = Setup {
        pages: "9".into(),
        ..Setup::default()
    };
    assert_eq!(
        report.build(&setup, &Cancel::default()),
        Err(Error::NoPages)
    );
    let cancel = Cancel::default();
    cancel.cancel();
    assert_eq!(
        report.build(&Setup::default(), &cancel),
        Err(Error::Cancelled)
    );
}

#[test]
fn a_page_in_bands_is_the_page_in_one_piece() {
    let job = build(&Setup::default());
    let preview = Preview::open(Arc::new(job.pdf)).unwrap();
    let cancel = Cancel::default();
    let whole = preview.page(0, 2., &cancel).unwrap();
    let mut bands = Vec::new();
    let mut top = 0;
    while top < whole.height {
        let rows = 300.min(whole.height - top);
        let band = preview
            .region(
                0,
                (2., 2.),
                (0, top),
                (whole.width as u16, rows as u16),
                &cancel,
            )
            .unwrap();
        bands.extend(band.rgba);
        top += rows;
    }
    // Rounding may differ by a hair at the edge of a glyph.
    let far = whole
        .rgba
        .iter()
        .zip(&bands)
        .filter(|(a, b)| a.abs_diff(**b) > 8)
        .count();
    assert_eq!(whole.rgba.len(), bands.len());
    assert!(far < 100, "{far} values differ");
}

/// A page of 100 by 100 points as a file, and `scale` pixels to the point.
fn small_page(scale: f32, draw: impl FnOnce(&mut Canvas<'_>)) -> (Vec<u8>, Pixels) {
    let mut writer = Writer::new(&Info::default());
    let page = writer.page((100., 100.), |canvas| {
        draw(canvas);
        Ok(())
    });
    page.unwrap();
    assert!(!writer.partial());
    let pdf = writer.finish().unwrap();
    let preview = Preview::open(Arc::new(pdf.clone())).unwrap();
    let pixels = preview.page(0, scale, &Cancel::default()).unwrap();
    (pdf, pixels)
}

fn is_smooth(pdf: &[u8]) -> bool {
    let mark = b"/Interpolate true";
    pdf.windows(mark.len()).any(|part| part == mark)
}

/// How bright the pixels of a row are.
fn row(page: &Pixels, y: u32) -> Vec<u8> {
    let width = page.width as usize;
    let row = page.rgba.as_chunks::<4>().0.chunks(width);
    row.skip(y as usize)
        .flatten()
        .map(|p| p[0])
        .take(width)
        .collect()
}

/// Squares of black and white, like those of a QR code.
fn squares() -> Arc<[u8]> {
    let square = |i: u32| {
        if (i % 8 + i / 8).is_multiple_of(2) {
            0
        } else {
            255
        }
    };
    (0..64)
        .flat_map(|i| [square(i), square(i), square(i), 255])
        .collect()
}

#[test]
fn an_enlarged_photo_is_smooth() {
    // A hundred colours, brighter from left to right.
    let photo = image::RgbaImage::from_fn(10, 10, |x, y| {
        image::Rgba([28 * x as u8, 28 * y as u8, 90, 255])
    });
    let mut file = std::io::Cursor::new(Vec::new());
    photo.write_to(&mut file, image::ImageFormat::Png).unwrap();
    let file: Arc<[u8]> = file.into_inner().into();
    let (pdf, page) = small_page(1., |canvas| {
        assert!(canvas.picture(&file, 0., 0., 100., 100.));
    });
    assert!(is_smooth(&pdf));
    let row = row(&page, 50);
    let step = row.windows(2).map(|p| p[0].abs_diff(p[1])).max();
    assert!(step < Some(8), "{row:?}");
}

#[test]
fn a_turned_picture_has_no_steps() {
    // Black on the left and white on the right, much finer than the page.
    let halves: Arc<[u8]> = (0..200 * 200)
        .flat_map(|i| {
            if i % 200 < 100 {
                [0, 0, 0, 255]
            } else {
                [255; 4]
            }
        })
        .collect();
    let (pdf, page) = small_page(2., |canvas| {
        let (sin, cos) = 15_f32.to_radians().sin_cos();
        canvas.push_transform([cos, sin, -sin, cos, 50., 50.]);
        assert!(canvas.pixels(&halves, (200, 200), false, -25., -25., 50., 50.));
        canvas.pop();
    });
    assert!(is_smooth(&pdf));
    // The slanted edge goes through the middle of the page.
    let is_gray = |v: &u8| (20..=235).contains(v);
    let gray = (80..120).filter(|y| row(&page, *y)[75..125].iter().any(is_gray));
    let gray = gray.count();
    assert!(gray > 20, "only {gray} of 40 rows are smooth");
}

#[test]
fn enlarged_pixel_art_stays_sharp() {
    let squares = squares();
    let place = |canvas: &mut Canvas<'_>, side: f32| {
        assert!(canvas.pixels(&squares, (8, 8), false, 0., 0., side, side));
    };
    let (pdf, page) = small_page(1., |canvas| place(canvas, 96.));
    assert!(!is_smooth(&pdf));
    for y in 0..96 {
        let row = row(&page, y);
        for (x, seen) in row[..96].iter().enumerate() {
            let is_black = (x / 12 + y as usize / 12).is_multiple_of(2);
            assert_eq!(*seen, if is_black { 0 } else { 255 }, "{x}, {y}");
        }
    }
    // What counts is the size on the page.
    let (pdf, _) = small_page(1., |canvas| {
        canvas.push_transform([12., 0., 0., 12., 0., 0.]);
        place(canvas, 8.);
        canvas.pop();
    });
    assert!(!is_smooth(&pdf));
    // Two colours, down to half a point for each pixel.
    let (pdf, _) = small_page(1., |canvas| place(canvas, 5.));
    assert!(!is_smooth(&pdf));
    let (pdf, _) = small_page(1., |canvas| place(canvas, 3.));
    assert!(is_smooth(&pdf));
}

/// A QR code with one pixel for each of its squares, an inch wide on the page.
/// Pictures with more colours are smooth at that size.
#[test]
fn a_small_qr_code_stays_sharp() {
    for (third, smooth) in [(false, false), (true, true)] {
        let code: Vec<u8> = (0..81 * 81_u32)
            .flat_map(|i| match i {
                0 if third => [255, 0, 0, 255],
                _ if (i % 81 + i / 81).is_multiple_of(2) => [0, 0, 0, 255],
                _ => [255; 4],
            })
            .collect();
        let code: Arc<[u8]> = code.into();
        let (pdf, _) = small_page(1., |canvas| {
            assert!(canvas.pixels(&code, (81, 81), false, 0., 0., 72., 72.));
        });
        assert_eq!(is_smooth(&pdf), smooth);
    }
}
