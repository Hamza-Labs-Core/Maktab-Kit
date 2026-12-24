// SPDX-License-Identifier: MPL-2.0
//! Puts the pages an app draws on the sheets the user asked for.
use crate::pdf::{Bookmark, Canvas, Writer};
use crate::setup::{Scale, Setup, Sides};
use crate::{Cancel, Info, Result};

/// The pages of a document, laid out for a [`Setup`].
pub trait Pages {
    fn count(&self) -> usize;
    /// Width and height of a page in points.
    fn size(&self, page: usize) -> (f32, f32);
    /// Draws a page in points, from its top left corner.
    fn draw(&self, page: usize, canvas: &mut Canvas<'_>, cancel: &Cancel) -> Result<()>;
    /// The headings, in reading order. `page` counts the pages here.
    fn bookmarks(&self) -> Vec<Bookmark> {
        Vec::new()
    }
}

/// A finished job.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Printout {
    pub pdf: Vec<u8>,
    /// The size of each sheet in points.
    pub sheets: Vec<(f32, f32)>,
    /// Something could not be drawn, such as a damaged picture.
    pub partial: bool,
    /// The only sides this job makes sense with, such as those of a booklet.
    pub sides: Option<Sides>,
    /// What the user should know before printing or saving, a sentence each,
    /// in English and Arabic, such as what is not part of these pages. The
    /// window shows it next to its buttons.
    pub notes: Vec<(String, String)>,
    /// Why these pages may go on paper but not into a PDF, in the same way,
    /// such as a file whose protection the PDF would not have.
    pub paper_only: Option<(String, String)>,
}

/// Draws the chosen pages on the chosen paper.
///
/// A page keeps its proportions and lies in the middle of its sheet. What
/// `Margins` do is up to the layout of the app, before this.
pub fn compose(info: &Info, pages: &dyn Pages, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
    let selected = setup.selected(pages.count())?;
    let mut writer = Writer::new(info);
    let mut sheets = Vec::with_capacity(selected.len());
    let bookmarks = pages.bookmarks();
    let mut outline = Vec::new();
    for (index, &page) in selected.iter().enumerate() {
        cancel.check()?;
        let (w, h) = pages.size(page);
        let (w, h) = (w.max(1.), h.max(1.));
        let sheet = setup.sheet((w, h));
        let scale = match setup.scale {
            Scale::Fit => (sheet.0 / w).min(sheet.1 / h),
            Scale::Width => sheet.0 / w,
            Scale::Actual => 1.,
            Scale::Percent(p) => {
                f32::from(p.clamp(*Scale::RANGE.start(), *Scale::RANGE.end())) / 100.
            }
        };
        let left = (sheet.0 - w * scale) / 2.;
        // A page smaller than the paper starts at the top, as on screen, when
        // its size was asked for; one that is fitted lies in the middle.
        let top = match setup.scale {
            Scale::Fit => (sheet.1 - h * scale) / 2.,
            _ => ((sheet.1 - h * scale) / 2.).min(0.),
        };
        writer.page(sheet, |canvas| {
            canvas.push_transform([scale, 0., 0., scale, left, top]);
            canvas.push_clip_rect(0., 0., w, h);
            let drawn = pages.draw(page, canvas, cancel);
            canvas.pop();
            canvas.pop();
            drawn
        })?;
        // A page that is printed twice is in the outline once.
        if !selected[..index].contains(&page) {
            outline.extend(
                bookmarks
                    .iter()
                    .filter(|b| b.page == page)
                    .map(|b| Bookmark {
                        page: index,
                        top: (top + b.top * scale).clamp(0., sheet.1),
                        ..b.clone()
                    }),
            );
        }
        sheets.push(sheet);
    }
    cancel.check()?;
    writer.outline(&outline);
    let partial = writer.partial();
    Ok(Printout {
        pdf: writer.finish()?,
        sheets,
        partial,
        sides: None,
        notes: Vec::new(),
        paper_only: None,
    })
}
