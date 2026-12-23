// SPDX-License-Identifier: MPL-2.0
//! The finished PDF as pixels, on white paper: for the preview, and for the
//! printers of Windows, which take pictures and not PDF files.
use crate::{Cancel, Error, Result};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_interpret::util::TransformExt;
use hayro::hayro_syntax::Pdf;
use hayro::kurbo::Affine;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
use hayro::{RenderCache, RenderSettings, render_into};
use std::sync::Arc;

/// Rows of red, green, blue and opacity. The paper is white, so nothing is
/// see-through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Pixels {
    /// Drops the colours, as a black and white printer does.
    pub fn to_gray(&mut self) {
        for p in self.rgba.as_chunks_mut::<4>().0 {
            let y =
                (u32::from(p[0]) * 2126 + u32::from(p[1]) * 7152 + u32::from(p[2]) * 722 + 5000)
                    / 10_000;
            p[..3].fill(y.min(255) as u8);
        }
    }

    /// Nothing but white paper.
    pub fn is_blank(&self) -> bool {
        self.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p[..3] == [255; 3])
    }
}

/// An open PDF.
pub struct Preview(Pdf);

impl Preview {
    pub fn open(pdf: Arc<Vec<u8>>) -> Result<Self> {
        Pdf::new(pdf)
            .map(Self)
            .map_err(|e| Error::Document(format!("{e:?}")))
    }

    pub fn count(&self) -> usize {
        self.0.pages().len()
    }

    /// Width and height of a page in points.
    pub fn size(&self, page: usize) -> Option<(f32, f32)> {
        self.0.pages().get(page).map(|p| p.render_dimensions())
    }

    /// A whole page, `scale` pixels to the point.
    pub fn page(&self, page: usize, scale: f32, cancel: &Cancel) -> Result<Pixels> {
        let (w, h) = self.size(page).ok_or(Error::NoPages)?;
        let side = |v: f32| (v * scale).round().clamp(1., 8192.) as u16;
        self.region(page, (scale, scale), (0, 0), (side(w), side(h)), cancel)
    }

    /// The part of a page `offset` pixels from its corner. A page at printer
    /// resolution is too large to draw in one piece.
    pub fn region(
        &self,
        page: usize,
        (sx, sy): (f32, f32),
        (left, top): (u32, u32),
        (width, height): (u16, u16),
        cancel: &Cancel,
    ) -> Result<Pixels> {
        let page = self.0.pages().get(page).ok_or(Error::NoPages)?;
        cancel.check()?;
        let mut context = RenderContext::new(width, height);
        let transform = Affine::translate((-f64::from(left), -f64::from(top)))
            * Affine::scale_non_uniform(sx.into(), sy.into())
            * page.initial_transform(true).to_kurbo();
        render_into(
            page,
            &RenderCache::new(),
            &InterpreterSettings::default(),
            &RenderSettings::default(),
            &mut context,
            transform,
        );
        cancel.check()?;
        context.flush();
        let mut pixmap = Pixmap::new(width, height);
        context.render_with(
            &mut pixmap,
            &mut Resources::default(),
            RasterizerSettings {
                target_init: TargetInit::Clear(WHITE),
                ..Default::default()
            },
        );
        cancel.check()?;
        Ok(Pixels {
            width: width.into(),
            height: height.into(),
            rgba: pixmap.data_as_u8_slice().to_vec(),
        })
    }
}
