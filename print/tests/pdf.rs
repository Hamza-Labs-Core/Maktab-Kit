// SPDX-License-Identifier: MPL-2.0
//! The sample document as PDF. With `MAKTAB_PRINT_OUT` set to a folder the
//! files are left there for `check_pdf.py`, which reads them with programs
//! that share no code with this crate.
mod sample;

use maktab_print::preview::Preview;
use maktab_print::setup::{Orientation, Paper, Scale};
use maktab_print::{Cancel, Error, Printout, Setup, Source};
use sample::Report;
use std::sync::Arc;

fn build(setup: &Setup) -> Printout {
    Report { rtl: true }
        .build(setup, &Cancel::default())
        .unwrap()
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
    let report = Report { rtl: true };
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
