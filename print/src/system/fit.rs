// SPDX-License-Identifier: MPL-2.0
//! Sheets that are larger than the paper in the printer. CUPS either cuts
//! them off or scales the whole job with them, so they are made smaller here,
//! each one alone.
use crate::{Error, Printout, Result};
use hayro_write::hayro_syntax;
use hayro_write::pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref};
use hayro_write::{ChunkSettings, ExtractionQuery, extract};
use std::sync::Arc;

/// Paper that differs by less is the same: CUPS counts so too.
pub(super) const SLACK: f32 = 5.;

/// Whether a sheet is larger than this paper, whichever way it is turned.
fn larger((w, h): (f32, f32), (short, long): (f32, f32)) -> bool {
    w.min(h) > short + SLACK || w.max(h) > long + SLACK
}

/// The PDF of the job with every sheet that is larger than `paper` made
/// smaller, in the middle of the paper, and all others as they are. `None`:
/// every sheet fits already.
pub(super) fn fitted(job: &Printout, paper: (f32, f32)) -> Result<Option<Vec<u8>>> {
    let paper = (paper.0.min(paper.1), paper.0.max(paper.1));
    if !job.sheets.iter().any(|&sheet| larger(sheet, paper)) {
        return Ok(None);
    }
    let source = hayro_syntax::Pdf::new(Arc::new(job.pdf.clone()))
        .map_err(|e| Error::Document(format!("{e:?}")))?;
    let queries: Vec<ExtractionQuery> = job
        .sheets
        .iter()
        .enumerate()
        .map(|(index, &sheet)| {
            if larger(sheet, paper) {
                ExtractionQuery::new_xobject(index)
            } else {
                ExtractionQuery::new_page(index)
            }
        })
        .collect();
    let mut next = Ref::new(1);
    let catalog = next.bump();
    let taken = extract(
        &source,
        Box::new(|| next.bump()),
        ChunkSettings::default(),
        &queries,
    )
    .map_err(|e| Error::Document(format!("{e:?}")))?;
    let mut out = Pdf::new();
    out.catalog(catalog).pages(taken.page_tree_parent_ref);
    let mut kids = Vec::with_capacity(job.sheets.len());
    for (&(w, h), root) in job.sheets.iter().zip(&taken.root_refs) {
        let root = (*root).map_err(|e| Error::Document(format!("{e:?}")))?;
        if !larger((w, h), paper) {
            kids.push(root);
            continue;
        }
        let (width, height) = if w > h { (paper.1, paper.0) } else { paper };
        let scale = (width / w).min(height / h);
        let left = (width - w * scale) / 2.;
        let bottom = (height - h * scale) / 2.;
        let mut content = Content::new();
        content.transform([scale, 0., 0., scale, left, bottom]);
        content.x_object(Name(b"Sheet"));
        let (page_ref, content_ref) = (next.bump(), next.bump());
        out.stream(content_ref, content.finish().as_slice());
        let mut page = out.page(page_ref);
        page.media_box(Rect::new(0., 0., width, height))
            .parent(taken.page_tree_parent_ref)
            .contents(content_ref);
        page.resources().x_objects().pair(Name(b"Sheet"), root);
        page.finish();
        kids.push(page_ref);
    }
    let count = i32::try_from(kids.len()).unwrap_or(i32::MAX);
    out.pages(taken.page_tree_parent_ref)
        .kids(kids)
        .count(count);
    out.extend(&taken.chunk);
    Ok(Some(out.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf::{Paint, Writer};
    use crate::preview::Preview;
    use crate::{Cancel, Info};

    const A4: (f32, f32) = (595.3, 841.9);

    /// A frame 30 points from the edge of each sheet.
    fn job(sheets: &[(f32, f32)]) -> Printout {
        let mut writer = Writer::new(&Info::default());
        let ink = Paint::Solid([0, 0, 0, 255]);
        for &(w, h) in sheets {
            writer
                .page((w, h), |canvas| {
                    for (x, y, w, h) in [
                        (30., 30., w - 60., 6.),
                        (30., h - 36., w - 60., 6.),
                        (30., 30., 6., h - 60.),
                        (w - 36., 30., 6., h - 60.),
                    ] {
                        canvas.fill_rect(x, y, w, h, &ink);
                    }
                    Ok(())
                })
                .unwrap();
        }
        Printout {
            pdf: writer.finish().unwrap(),
            sheets: sheets.to_vec(),
            ..Printout::default()
        }
    }

    /// How far the ink is from the left, top, right and bottom edge.
    fn edges(pdf: &Preview, page: usize) -> [u32; 4] {
        let p = pdf.page(page, 1., &Cancel::default()).unwrap();
        let mut out = [p.width, p.height, p.width, p.height];
        for (i, pixel) in p.rgba.as_chunks::<4>().0.iter().enumerate() {
            if pixel[0] < 128 {
                let (x, y) = (i as u32 % p.width, i as u32 / p.width);
                let here = [x, y, p.width - 1 - x, p.height - 1 - y];
                for (edge, at) in out.iter_mut().zip(here) {
                    *edge = (*edge).min(at);
                }
            }
        }
        out
    }

    #[test]
    fn only_a_sheet_that_is_too_large_shrinks() {
        let a3 = (841.9, 1190.6);
        let job = job(&[A4, a3, (A4.1, A4.0), (960., 540.)]);
        let pdf = fitted(&job, A4).unwrap().expect("A3 is larger than A4");
        let pdf = Preview::open(Arc::new(pdf)).unwrap();
        assert_eq!(pdf.count(), 4);
        let near = |a: f32, b: f32| (a - b).abs() < 0.5;
        for (page, (w, h)) in [A4, A4, (A4.1, A4.0), (A4.1, A4.0)].into_iter().enumerate() {
            let size = pdf.size(page).unwrap();
            assert!(near(size.0, w) && near(size.1, h), "{page}: {size:?}");
        }
        let around = |page: usize, wanted: [u32; 4]| {
            let found = edges(&pdf, page);
            let close = found.iter().zip(wanted).all(|(a, b)| a.abs_diff(b) <= 2);
            assert!(close, "sheet {page}: {found:?}, not {wanted:?}");
        };
        around(0, [30; 4]);
        around(1, [21; 4]);
        around(2, [30; 4]);
        // 960 x 540 becomes 842 x 474, with 61 points free above and below.
        around(3, [26, 87, 26, 87]);
    }

    #[test]
    fn a_job_that_fits_is_left_alone() {
        // Rounding is not a larger sheet.
        let job = job(&[A4, (842., 596.), (300., 200.)]);
        assert_eq!(fitted(&job, A4), Ok(None));
    }
}
