// SPDX-License-Identifier: MPL-2.0
//! The PDF writer: pages drawn on a [`Canvas`], with text kept as text.
//!
//! Text comes in as the glyphs the app shaped, each with the place of its
//! letters in the source text. Every glyph is written with those letters
//! (ToUnicode, with another copy of the font where one glyph stands for several
//! letters), so search and copy give the source text, not the shapes. Dots and
//! marks the font draws apart from their letter are written as shapes.
//! Right-to-left runs are written in the order PDF asks for, from left to right
//! and marked as reversed; readers put them back in reading order.
use crate::{Error, Info, Result};
use krilla::color::rgb;
use krilla::geom::{Path as KPath, PathBuilder as KPathBuilder, Point, Rect, Size, Transform};
use krilla::num::NormalizedF32;
use krilla::paint::{self as kp, SpreadMethod};
use krilla::text::{Font, GlyphId, KrillaGlyph, Tag};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use tiny_skia_path::{Path, PathSegment};
use ttf_parser::Face;

pub use tiny_skia_path::{LineCap, LineJoin};

/// Red, green, blue and opacity.
pub type Color = [u8; 4];

/// A heading in the outline of the PDF.
#[derive(Clone, Debug, PartialEq)]
pub struct Bookmark {
    pub title: String,
    /// 1 for the top level.
    pub level: u8,
    /// Counted from 0.
    pub page: usize,
    /// How far down the page, in points.
    pub top: f32,
}

/// What a shape is filled with.
#[derive(Clone, Debug, PartialEq)]
pub enum Paint {
    Solid(Color),
    /// Colours at 0 to 1 along a line.
    Linear {
        start: (f32, f32),
        end: (f32, f32),
        stops: Vec<(f32, Color)>,
    },
    /// Colours at 0 to 1 from a centre outwards.
    Radial {
        center: (f32, f32),
        radius: f32,
        stops: Vec<(f32, Color)>,
    },
}

impl From<[u8; 3]> for Paint {
    fn from([r, g, b]: [u8; 3]) -> Self {
        Self::Solid([r, g, b, 255])
    }
}
impl From<Color> for Paint {
    fn from(color: Color) -> Self {
        Self::Solid(color)
    }
}

/// How a line is drawn.
#[derive(Clone, Debug, PartialEq)]
pub struct Stroke {
    pub width: f32,
    pub cap: LineCap,
    pub join: LineJoin,
    pub miter: f32,
    pub dash: Vec<f32>,
    pub dash_offset: f32,
}

impl Stroke {
    pub fn new(width: f32) -> Self {
        Self {
            width,
            cap: LineCap::Butt,
            join: LineJoin::Miter,
            miter: 4.,
            dash: Vec::new(),
            dash_offset: 0.,
        }
    }
}

/// A shaped glyph.
#[derive(Clone, Copy)]
pub struct Glyph {
    pub face: &'static Face<'static>,
    pub id: u16,
    pub size: f32,
    /// Where its origin lies on the page.
    pub x: f32,
    pub y: f32,
    pub advance: f32,
    /// Where its cluster starts in the text of the line.
    pub start: usize,
}

/// Which letters each cluster of a line covers.
#[derive(Clone, Debug, Default)]
pub struct Clusters(Vec<usize>);

impl Clusters {
    /// From the starts of all the clusters of a line, in any order and
    /// repeated or not, and the end of the line.
    pub fn new(starts: impl IntoIterator<Item = usize>, end: usize) -> Self {
        let mut all: Vec<usize> = starts.into_iter().filter(|&s| s < end).collect();
        all.push(end);
        all.sort_unstable();
        all.dedup();
        Self(all)
    }

    /// The letters of the cluster that starts here.
    pub fn range(&self, start: usize) -> Range<usize> {
        let next = self.0.partition_point(|&s| s <= start);
        start..self.0.get(next).copied().unwrap_or(start).max(start)
    }
}

/// Marks that only steer the direction, and have no place in copied text.
fn steers(c: char) -> bool {
    matches!(c, '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

/// The text with every control character a space, at the same offsets.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_ascii_control() { ' ' } else { c })
        .collect()
}

/// The most copies of one font, and the bytes they may take together.
const COPIES: usize = 16;
const COPIED: usize = 64 << 20;

struct Typeface {
    data: &'static [u8],
    index: u32,
    axes: Vec<(Tag, f32)>,
    /// Copies of the font, each with the letters its glyphs stand for. Many
    /// fonts draw ب, ت and ن with one body and separate dots, and a font in a
    /// PDF gives a glyph only one text. Readers follow `ActualText`, the other
    /// way out, badly: they reverse and break Arabic words around it.
    copies: Vec<(Font, HashMap<u16, String>)>,
    /// The licence bits of the font allow a subset in a document. Without
    /// them its text is drawn as shapes.
    embed: bool,
}

/// The place of `face` in the collection its data holds.
fn collection_index(face: &Face<'static>) -> u32 {
    let raw = face.raw_face();
    let Some(count) = ttf_parser::fonts_in_collection(raw.data) else {
        return 0;
    };
    let tables = |raw: &ttf_parser::RawFace<'static>| {
        raw.table_records
            .into_iter()
            .map(|t| (t.tag, t.offset, t.length))
            .collect::<Vec<_>>()
    };
    let wanted = tables(raw);
    (0..count.min(256))
        .find(|&i| ttf_parser::RawFace::parse(raw.data, i).is_ok_and(|r| tables(&r) == wanted))
        .unwrap_or(0)
}

/// The weight a variable face is set to. The face only tells its normalized
/// place on the axis, so ask it back for each weight there is.
fn weight(face: &Face<'static>) -> Option<f32> {
    let axis = ttf_parser::Tag::from_bytes(b"wght");
    face.variation_axes().into_iter().find(|a| a.tag == axis)?;
    let now = face.variation_coordinates();
    (1..=9).map(|w| w as f32 * 100.).find(|&w| {
        let mut probe = face.clone();
        probe.set_variation(axis, w).is_some() && probe.variation_coordinates() == now
    })
}

impl Typeface {
    fn new(face: &Face<'static>) -> Option<Self> {
        let axes: Vec<(Tag, f32)> = weight(face)
            .map(|w| (Tag::new(b"wght"), w))
            .into_iter()
            .collect();
        let data = face.raw_face().data;
        let index = collection_index(face);
        let font = Font::new_variable(data.into(), index, &axes)?;
        // A font without the table that holds these bits sets no limit.
        let restricted = face.permissions() == Some(ttf_parser::Permissions::Restricted);
        let stated = face.tables().os2.is_some();
        Some(Self {
            data,
            index,
            axes,
            copies: vec![(font, HashMap::new())],
            embed: !restricted
                && (!stated || face.is_subsetting_allowed() && face.is_outline_embedding_allowed()),
        })
    }

    /// The copy of the font in which this glyph stands for these letters.
    fn copy(&mut self, id: u16, letters: &str) -> usize {
        if !self.embed {
            return 0;
        }
        for (i, (_, known)) in self.copies.iter_mut().enumerate() {
            match known.get(&id) {
                Some(l) if l == letters => return i,
                Some(_) => {}
                None => {
                    known.insert(id, letters.into());
                    return i;
                }
            }
        }
        // Each copy holds the font once more until the file is written. The
        // letters beyond the last one are told by `ActualText`.
        let next = self.copies.len();
        if next == COPIES || next * self.data.len() > COPIED {
            return 0;
        }
        // Zeros after the last table change nothing but tell the copies apart.
        let mut data = Vec::with_capacity(self.data.len() + next);
        data.extend_from_slice(self.data);
        data.resize(self.data.len() + next, 0);
        let Some(font) = Font::new_variable(data.into(), self.index, &self.axes) else {
            return 0;
        };
        self.copies
            .push((font, HashMap::from([(id, letters.into())])));
        next
    }
}

/// What the pages of one document share.
#[derive(Default)]
struct Shared {
    faces: HashMap<usize, Option<Typeface>>,
    /// By the address of the bytes, which are kept so that it stays theirs.
    images: HashMap<usize, (Arc<[u8]>, Option<Picture>)>,
    /// Pixels decoded so far.
    decoded: u64,
    partial: bool,
}

impl Shared {
    fn typeface(&mut self, face: &'static Face<'static>) -> Option<&mut Typeface> {
        self.faces
            .entry(std::ptr::from_ref(face) as usize)
            .or_insert_with(|| Typeface::new(face))
            .as_mut()
    }
}

/// Writes a document page by page.
pub struct Writer {
    document: krilla::Document,
    shared: Shared,
}

impl Writer {
    pub fn new(info: &Info) -> Self {
        let mut document = krilla::Document::new_with(krilla::SerializeSettings {
            enable_tagging: false,
            ..Default::default()
        });
        let mut metadata = krilla::metadata::Metadata::new()
            .title(info.title.clone())
            .creator(info.app.clone())
            .producer("Maktab".into());
        // No reading direction for the whole file: PDFium, the reader in
        // Chrome and Edge, would then copy the English lines backwards.
        if let Some(language) = &info.language {
            metadata = metadata.language(language.clone());
        }
        document.set_metadata(metadata);
        Self {
            document,
            shared: Shared::default(),
        }
    }

    /// Adds a page of this size.
    pub fn page(
        &mut self,
        (width, height): (f32, f32),
        draw: impl FnOnce(&mut Canvas<'_>) -> Result<()>,
    ) -> Result<()> {
        let settings = krilla::page::PageSettings::from_wh(width, height)
            .ok_or_else(|| Error::Document("invalid page size".into()))?;
        let mut page = self.document.start_page_with(settings);
        let mut canvas = Canvas {
            surface: page.surface(),
            shared: &mut self.shared,
            stack: vec![tiny_skia_path::Transform::identity()],
            links: Vec::new(),
            size: (width, height),
        };
        let drawn = draw(&mut canvas);
        // Also after an error, or the surface complains about what is open.
        while canvas.stack.len() > 1 {
            canvas.pop();
        }
        let links = std::mem::take(&mut canvas.links);
        drop(canvas);
        for (rect, url) in links {
            page.add_annotation(krilla::annotation::Annotation::new_link(
                krilla::annotation::LinkAnnotation::new(
                    rect,
                    krilla::annotation::Target::Action(krilla::action::Action::Link(
                        krilla::action::LinkAction::new(url),
                    )),
                ),
                None,
            ));
        }
        page.finish();
        drawn
    }

    /// Headings of the pages written, in reading order.
    pub fn outline(&mut self, bookmarks: &[Bookmark]) {
        fn nodes(items: &mut &[Bookmark], above: u8) -> Vec<krilla::outline::OutlineNode> {
            let mut out = Vec::new();
            while let Some((first, rest)) = items.split_first() {
                if first.level <= above {
                    break;
                }
                *items = rest;
                let mut node = krilla::outline::OutlineNode::new(
                    first.title.clone(),
                    krilla::destination::XyzDestination::new(
                        first.page,
                        Point::from_xy(0., first.top),
                    ),
                );
                for child in nodes(items, first.level) {
                    node.push_child(child);
                }
                out.push(node);
            }
            out
        }
        if bookmarks.is_empty() {
            return;
        }
        // Level 0 would never be taken.
        let levels: Vec<Bookmark> = bookmarks
            .iter()
            .map(|b| Bookmark {
                level: b.level.max(1),
                ..b.clone()
            })
            .collect();
        let mut outline = krilla::outline::Outline::new();
        for node in nodes(&mut levels.as_slice(), 0) {
            outline.push_child(node);
        }
        self.document.set_outline(outline);
    }

    /// Something was left out, such as a damaged picture.
    pub fn partial(&self) -> bool {
        self.shared.partial
    }

    pub fn finish(self) -> Result<Vec<u8>> {
        self.document
            .finish()
            .map_err(|e| Error::Document(e.to_string()))
    }
}

/// The page being drawn.
pub struct Canvas<'a> {
    surface: krilla::surface::Surface<'a>,
    shared: &'a mut Shared,
    /// Where each open `push` takes a point, for the links.
    stack: Vec<tiny_skia_path::Transform>,
    links: Vec<(Rect, String)>,
    size: (f32, f32),
}

impl Canvas<'_> {
    fn top(&self) -> tiny_skia_path::Transform {
        self.stack.last().copied().unwrap_or_default()
    }

    /// Moves, scales or turns what is drawn until [`Canvas::pop`]: `[sx, ky,
    /// kx, sy, tx, ty]`, so that `x' = sx x + kx y + tx`.
    pub fn push_transform(&mut self, t: [f32; 6]) {
        let t = if t.iter().all(|v| v.is_finite()) {
            t
        } else {
            self.shared.partial = true;
            [1., 0., 0., 1., 0., 0.]
        };
        let [sx, ky, kx, sy, tx, ty] = t;
        self.surface
            .push_transform(&Transform::from_row(sx, ky, kx, sy, tx, ty));
        self.stack.push(
            self.top()
                .pre_concat(tiny_skia_path::Transform::from_row(sx, ky, kx, sy, tx, ty)),
        );
    }

    /// Shows only what lies inside `path` until [`Canvas::pop`].
    pub fn push_clip(&mut self, path: &Path, even_odd: bool) {
        match convert(path) {
            Some(path) => self.surface.push_clip_path(&path, &rule(even_odd)),
            None => self
                .surface
                .push_transform(&Transform::from_translate(0., 0.)),
        }
        self.stack.push(self.top());
    }

    pub fn push_clip_rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        // Nothing shows in an empty clip.
        let path = tiny_skia_path::Rect::from_xywh(x, y, w.max(0.001), h.max(0.001))
            .map(tiny_skia_path::PathBuilder::from_rect);
        match path {
            Some(path) => self.push_clip(&path, false),
            None => self.push_transform([1., 0., 0., 1., 0., 0.]),
        }
    }

    /// Draws what follows as one see-through layer until [`Canvas::pop`].
    pub fn push_opacity(&mut self, opacity: f32) {
        self.surface.push_opacity(unit(opacity));
        self.stack.push(self.top());
    }

    /// Ends the last `push`.
    pub fn pop(&mut self) {
        if self.stack.len() > 1 {
            self.stack.pop();
            self.surface.pop();
        }
    }

    pub fn fill(&mut self, path: &Path, paint: &Paint, even_odd: bool) {
        let (Some(path), Some((paint, opacity))) = (convert(path), convert_paint(paint)) else {
            return;
        };
        self.surface.set_stroke(None);
        self.surface.set_fill(Some(kp::Fill {
            paint,
            opacity,
            rule: rule(even_odd),
        }));
        self.surface.draw_path(&path);
    }

    pub fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, paint: &Paint) {
        if let Some(rect) = tiny_skia_path::Rect::from_xywh(x, y, w, h) {
            self.fill(&tiny_skia_path::PathBuilder::from_rect(rect), paint, false);
        }
    }

    pub fn stroke(&mut self, path: &Path, paint: &Paint, stroke: &Stroke) {
        let (Some(path), Some((paint, opacity))) = (convert(path), convert_paint(paint)) else {
            return;
        };
        if !stroke.width.is_finite() || stroke.width <= 0. {
            return;
        }
        let dashed = !stroke.dash.is_empty()
            && stroke.dash.iter().all(|d| d.is_finite() && *d >= 0.)
            && stroke.dash.iter().sum::<f32>() > 0.;
        self.surface.set_fill(None);
        self.surface.set_stroke(Some(kp::Stroke {
            paint,
            width: stroke.width,
            miter_limit: stroke.miter.max(1.),
            line_cap: match stroke.cap {
                LineCap::Butt => kp::LineCap::Butt,
                LineCap::Round => kp::LineCap::Round,
                LineCap::Square => kp::LineCap::Square,
            },
            line_join: match stroke.join {
                LineJoin::Round => kp::LineJoin::Round,
                LineJoin::Bevel => kp::LineJoin::Bevel,
                _ => kp::LineJoin::Miter,
            },
            opacity,
            dash: dashed.then(|| kp::StrokeDash {
                array: stroke.dash.clone(),
                offset: stroke.dash_offset,
            }),
        }));
        self.surface.draw_path(&path);
        self.surface.set_stroke(None);
    }

    pub fn line(&mut self, a: (f32, f32), b: (f32, f32), paint: &Paint, stroke: &Stroke) {
        let mut path = tiny_skia_path::PathBuilder::new();
        path.move_to(a.0, a.1);
        path.line_to(b.0, b.1);
        if let Some(path) = path.finish() {
            self.stroke(&path, paint, stroke);
        }
    }

    /// Writes glyphs of one line, from left to right as they lie on the page.
    /// `text` is the text their clusters point into, and `clusters` knows all
    /// the clusters of the line, also those another call writes.
    pub fn text(&mut self, text: &str, glyphs: &[Glyph], clusters: &Clusters, paint: &Paint) {
        let Some((paint, opacity)) = convert_paint(paint) else {
            return;
        };
        let text = printable(text);
        let range = |g: &Glyph| {
            let r = clusters.range(g.start);
            // A place outside the text, or inside a letter, has no text.
            if text.get(r.clone()).is_some() {
                r
            } else {
                0..0
            }
        };
        let shown: Vec<(Glyph, Range<usize>)> = glyphs
            .iter()
            .filter(|g| {
                g.id < g.face.number_of_glyphs()
                    && g.size.is_finite()
                    && g.size > 0.
                    && g.x.is_finite()
                    && g.y.is_finite()
            })
            .map(|g| (*g, range(g)))
            .filter(|(g, r)| {
                let letters = &text[r.clone()];
                // Spaces that end a wrapped line, and direction marks.
                !(g.advance == 0. && letters.chars().all(char::is_whitespace)
                    || letters.chars().all(steers))
                    || r.is_empty()
            })
            .collect();
        self.surface.set_stroke(None);
        self.surface.set_fill(Some(kp::Fill {
            paint,
            opacity,
            rule: kp::FillRule::NonZero,
        }));
        // The first glyph of a cluster is often a mark or the dots of a letter,
        // away from where the letter starts. Its body carries the text, and
        // what has no width of its own follows as a shape: text that belongs
        // to no letter shows up as rubbish when it is copied.
        let mut letters: Vec<(Glyph, Range<usize>, usize)> = Vec::with_capacity(shown.len());
        let mut marks: Vec<Glyph> = Vec::new();
        for cluster in shown.chunk_by(|(a, ra), (b, rb)| ra == rb && std::ptr::eq(a.face, b.face)) {
            let flat = |g: &Glyph| g.advance.abs() < g.size * 0.001;
            let body = cluster.iter().position(|(g, _)| !flat(g)).unwrap_or(0);
            let empty = cluster[0].1.is_empty();
            let parts = cluster.iter().filter(|(g, _)| !flat(g)).count();
            for (i, (g, range)) in cluster.iter().enumerate() {
                if empty || i != body && flat(g) {
                    marks.push(*g);
                    continue;
                }
                let copy = if parts > 1 {
                    0
                } else {
                    self.shared
                        .typeface(g.face)
                        .map_or(0, |t| t.copy(g.id, &text[range.clone()]))
                };
                letters.push((*g, range.clone(), copy));
            }
        }
        // One run is one font at one size, read in one direction: the letters
        // of neighbours follow each other, forwards or backwards.
        let mut from = 0;
        let mut backwards = None;
        for i in 1..=letters.len() {
            let joined = i < letters.len() && {
                let ((a, ra, ca), (b, rb, cb)) = (&letters[i - 1], &letters[i]);
                let step = if ra == rb {
                    Some(backwards)
                } else if ra.end == rb.start && backwards != Some(true) {
                    Some(Some(false))
                } else if rb.end == ra.start && backwards != Some(false) {
                    Some(Some(true))
                } else {
                    None
                };
                let joined =
                    std::ptr::eq(a.face, b.face) && ca == cb && a.size == b.size && step.is_some();
                if joined {
                    backwards = step.flatten();
                }
                joined
            };
            if !joined {
                self.run(&text, &letters[from..i], false);
                from = i;
                backwards = None;
            }
        }
        for mark in marks {
            self.run(&text, &[(mark, 0..0, 0)], true);
        }
    }

    fn run(&mut self, text: &str, run: &[(Glyph, Range<usize>, usize)], shapes: bool) {
        let Some((first, _, copy)) = run.first() else {
            return;
        };
        let found = self.shared.typeface(first.face);
        let Some((font, embed)) = found.map(|t| (t.copies[*copy].0.clone(), t.embed)) else {
            self.shared.partial = true;
            return;
        };
        let size = first.size;
        let glyphs: Vec<KrillaGlyph> = run
            .iter()
            .enumerate()
            .map(|(i, (g, range, _))| {
                let advance = run
                    .get(i + 1)
                    .map_or(g.advance, |(next, _, _)| next.x - g.x);
                KrillaGlyph::new(
                    GlyphId::new(g.id.into()),
                    advance / size,
                    0.,
                    (first.y - g.y) / size,
                    0.,
                    range.clone(),
                    None,
                )
            })
            .collect();
        self.surface.draw_glyphs(
            Point::from_xy(first.x, first.y),
            &glyphs,
            font,
            text,
            size,
            shapes || !embed,
        );
    }

    /// Draws a picture file (PNG, JPEG, GIF, BMP or WebP) over this rectangle.
    /// False when it cannot be read; the caller shows its placeholder.
    ///
    /// Pictures are drawn smoothly when they are turned or scaled. Enlarged
    /// pixel art, such as a QR code or a small icon, keeps its sharp squares:
    /// at most 256 pixels on each side and 64 colours, with each pixel at least
    /// one point large on the page, or half a point with only two colours. A
    /// JPEG file is always smooth.
    pub fn picture(&mut self, data: &Arc<[u8]>, x: f32, y: f32, w: f32, h: f32) -> bool {
        let key = data.as_ptr() as usize;
        if !self.shared.images.contains_key(&key) {
            let image = decode(data, &mut self.shared.decoded);
            self.shared.images.insert(key, (data.clone(), image));
        }
        let image = self.shared.images.get(&key).and_then(|i| i.1.clone());
        let Some(image) = image else {
            self.shared.partial = true;
            return false;
        };
        self.place(image, x, y, w, h);
        true
    }

    /// Draws pixels over this rectangle: rows of red, green, blue and opacity,
    /// `premultiplied` or not. They are smooth or sharp like a
    /// [`Canvas::picture`].
    #[allow(clippy::too_many_arguments)]
    pub fn pixels(
        &mut self,
        data: &Arc<[u8]>,
        (width, height): (u32, u32),
        premultiplied: bool,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    ) -> bool {
        if width == 0
            || height == 0
            || data.len() as u64 != u64::from(width) * u64::from(height) * 4
        {
            self.shared.partial = true;
            return false;
        }
        let key = data.as_ptr() as usize;
        let image = self
            .shared
            .images
            .entry(key)
            .or_insert_with(|| {
                let mut plain = data.to_vec();
                if premultiplied {
                    for p in plain.as_chunks_mut::<4>().0 {
                        let a = u32::from(p[3]);
                        if a > 0 && a < 255 {
                            for v in &mut p[..3] {
                                *v = ((u32::from(*v) * 255 + a / 2) / a).min(255) as u8;
                            }
                        }
                    }
                }
                (data.clone(), Picture::new(plain, (width, height)))
            })
            .1
            .clone();
        if let Some(image) = image {
            self.place(image, x, y, w, h);
        }
        true
    }

    fn place(&mut self, picture: Picture, x: f32, y: f32, w: f32, h: f32) {
        // A negative width or height is a mirrored picture.
        let (Some(size), true) = (
            Size::from_wh(w.abs(), h.abs()),
            x.is_finite() && y.is_finite(),
        ) else {
            return;
        };
        let top = self.top();
        let image = picture.at((
            w.abs() * top.sx.hypot(top.ky),
            h.abs() * top.kx.hypot(top.sy),
        ));
        self.surface
            .push_transform(&Transform::from_row(w.signum(), 0., 0., h.signum(), x, y));
        self.surface.draw_image(image, size);
        self.surface.pop();
    }

    /// Makes this rectangle open a web or mail address. Other addresses are
    /// not written: a PDF must not open files or run anything.
    pub fn link(&mut self, x: f32, y: f32, w: f32, h: f32, url: &str) {
        let url = url.trim();
        let scheme = url
            .split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !matches!(scheme.as_str(), "http" | "https" | "mailto") {
            return;
        }
        let Some(rect) =
            tiny_skia_path::Rect::from_xywh(x, y, w, h).and_then(|r| r.transform(self.top()))
        else {
            return;
        };
        let (left, top) = (rect.left().max(0.), rect.top().max(0.));
        let (right, bottom) = (
            rect.right().min(self.size.0),
            rect.bottom().min(self.size.1),
        );
        if left >= right || top >= bottom {
            return;
        }
        let mut address = String::with_capacity(url.len());
        for byte in url.bytes() {
            if byte.is_ascii_graphic() {
                address.push(char::from(byte));
            } else if byte >= 0x80 || byte == b' ' {
                address.push_str(&format!("%{byte:02X}"));
            }
        }
        if let Some(rect) = Rect::from_ltrb(left, top, right, bottom) {
            self.links.push((rect, address));
        }
    }
}

fn unit(v: f32) -> NormalizedF32 {
    NormalizedF32::new(if v.is_finite() { v.clamp(0., 1.) } else { 1. })
        .unwrap_or(NormalizedF32::ONE)
}

fn rule(even_odd: bool) -> kp::FillRule {
    if even_odd {
        kp::FillRule::EvenOdd
    } else {
        kp::FillRule::NonZero
    }
}

fn convert(path: &Path) -> Option<KPath> {
    let mut out = KPathBuilder::new();
    for segment in path.segments() {
        match segment {
            PathSegment::MoveTo(p) => out.move_to(p.x, p.y),
            PathSegment::LineTo(p) => out.line_to(p.x, p.y),
            PathSegment::QuadTo(a, p) => out.quad_to(a.x, a.y, p.x, p.y),
            PathSegment::CubicTo(a, b, p) => out.cubic_to(a.x, a.y, b.x, b.y, p.x, p.y),
            PathSegment::Close => out.close(),
        }
    }
    out.finish()
}

fn convert_paint(paint: &Paint) -> Option<(kp::Paint, NormalizedF32)> {
    let solid = |[r, g, b, a]: Color| {
        (a > 0).then(|| (rgb::Color::new(r, g, b).into(), unit(f32::from(a) / 255.)))
    };
    let convert_stops = |stops: &[(f32, Color)]| {
        let mut stops: Vec<_> = stops.iter().filter(|s| s.0.is_finite()).copied().collect();
        stops.sort_by(|a, b| a.0.total_cmp(&b.0));
        stops
            .into_iter()
            .map(|(offset, [r, g, b, a])| kp::Stop {
                offset: unit(offset),
                color: rgb::Color::new(r, g, b).into(),
                opacity: unit(f32::from(a) / 255.),
            })
            .collect::<Vec<_>>()
    };
    match paint {
        Paint::Solid(color) => solid(*color),
        Paint::Linear { start, end, stops } if stops.len() > 1 && start != end => Some((
            kp::LinearGradient {
                x1: start.0,
                y1: start.1,
                x2: end.0,
                y2: end.1,
                transform: Transform::identity(),
                spread_method: SpreadMethod::Pad,
                stops: convert_stops(stops),
                anti_alias: true,
            }
            .into(),
            NormalizedF32::ONE,
        )),
        Paint::Radial {
            center,
            radius,
            stops,
        } if stops.len() > 1 && *radius > 0. => Some((
            kp::RadialGradient {
                fx: center.0,
                fy: center.1,
                fr: 0.,
                cx: center.0,
                cy: center.1,
                cr: *radius,
                transform: Transform::identity(),
                spread_method: SpreadMethod::Pad,
                stops: convert_stops(stops),
                anti_alias: true,
            }
            .into(),
            NormalizedF32::ONE,
        )),
        Paint::Linear { stops, .. } | Paint::Radial { stops, .. } => {
            stops.last().and_then(|s| solid(s.1))
        }
    }
}

/// Pixel art has at most this many pixels on each side: enough for the largest
/// QR code with its white edge.
const ART_SIDE: u32 = 256;
/// Pixel art has at most this many colours. Photos and shaded drawings have
/// more, however small they are.
const ART_COLOURS: usize = 64;
/// The pixels of pixel art stay sharp when they are at least this many points
/// large. Smaller squares are hardly seen, but their steps are when the picture
/// is turned.
const ART_PIXEL: f32 = 1.;
/// The same with only two colours. A QR code can have one pixel for each of its
/// squares and be small on the page, and scanners need their edges.
const TWO_COLOUR_PIXEL: f32 = 0.5;

/// A picture as it goes into the PDF.
#[derive(Clone)]
struct Picture {
    /// With `/Interpolate`: readers mix the colours of neighbouring pixels.
    smooth: krilla::image::Image,
    /// Pixel art also has this one, for places where its pixels are at least
    /// this many points large.
    sharp: Option<(krilla::image::Image, f32)>,
}

impl Picture {
    /// From rows of red, green, blue and opacity.
    fn new(rgba: Vec<u8>, size: (u32, u32)) -> Option<Self> {
        let sharp = sharp_from(&rgba, size).map(|least| {
            let image = krilla::image::Image::from_rgba8(rgba.clone(), size.0, size.1);
            (image, least)
        });
        let smooth = krilla::image::Image::from_custom(Pixels::new(&rgba, size), true).ok()?;
        Some(Self { smooth, sharp })
    }

    /// The one for a place that is this many points wide and high.
    fn at(self, (w, h): (f32, f32)) -> krilla::image::Image {
        let (across, down) = self.smooth.size();
        let pixel = (w / across as f32).min(h / down as f32);
        match self.sharp {
            Some((sharp, least)) if pixel >= least => sharp,
            _ => self.smooth,
        }
    }
}

/// How many points large the pixels of pixel art must be to stay sharp. `None`
/// for any other picture.
fn sharp_from(rgba: &[u8], (w, h): (u32, u32)) -> Option<f32> {
    if w.max(h) > ART_SIDE {
        return None;
    }
    let mut colours = HashSet::new();
    for &pixel in rgba.as_chunks::<4>().0 {
        colours.insert(if pixel[3] == 0 { [0; 4] } else { pixel });
        if colours.len() > ART_COLOURS {
            return None;
        }
    }
    Some(if colours.len() <= 2 {
        TWO_COLOUR_PIXEL
    } else {
        ART_PIXEL
    })
}

/// Pixels for krilla, whose own way in for them has no smooth drawing.
#[derive(Clone, Hash)]
struct Pixels {
    colours: Arc<[u8]>,
    opacity: Option<Arc<[u8]>>,
    size: (u32, u32),
}

impl Pixels {
    fn new(rgba: &[u8], size: (u32, u32)) -> Self {
        let pixels = rgba.as_chunks::<4>().0;
        let mut colours = Vec::with_capacity(pixels.len() * 3);
        for [r, g, b, _] in pixels {
            colours.extend([*r, *g, *b]);
        }
        let opacity = pixels
            .iter()
            .any(|p| p[3] < 255)
            .then(|| pixels.iter().map(|p| p[3]).collect());
        Self {
            colours: colours.into(),
            opacity,
            size,
        }
    }
}

impl krilla::image::CustomImage for Pixels {
    fn color_channel(&self) -> &[u8] {
        &self.colours
    }
    fn alpha_channel(&self) -> Option<&[u8]> {
        self.opacity.as_deref()
    }
    fn bits_per_component(&self) -> krilla::image::BitsPerComponent {
        krilla::image::BitsPerComponent::Eight
    }
    fn size(&self) -> (u32, u32) {
        self.size
    }
    fn icc_profile(&self) -> Option<&[u8]> {
        None
    }
    fn color_space(&self) -> krilla::image::ImageColorspace {
        krilla::image::ImageColorspace::Rgb
    }
}

/// Pixels one document may decode: about 60 photos of a phone.
const DECODED: u64 = 800_000_000;

fn decode(data: &Arc<[u8]>, decoded: &mut u64) -> Option<Picture> {
    use image::{ColorType, ImageDecoder, ImageFormat, ImageReader};
    let reader = || {
        ImageReader::new(std::io::Cursor::new(&data[..]))
            .with_guessed_format()
            .ok()
    };
    let (w, h) = reader()?.into_dimensions().ok()?;
    let pixels = u64::from(w) * u64::from(h);
    if pixels == 0 || pixels > 120_000_000 || *decoded + pixels > DECODED {
        return None;
    }
    *decoded += pixels;
    let mut reader = reader()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(1 << 30);
    reader.limits(limits);
    let format = reader.format();
    let decoder = reader.into_decoder().ok()?;
    let plain = matches!(decoder.color_type(), ColorType::Rgb8 | ColorType::L8)
        && matches!(
            decoder.original_color_type(),
            image::ExtendedColorType::Rgb8 | image::ExtendedColorType::L8
        );
    // Decoded even when it goes in as it is: one damaged picture would
    // otherwise spoil the whole file at the end.
    let picture = image::DynamicImage::from_decoder(decoder).ok()?;
    if format == Some(ImageFormat::Jpeg)
        && plain
        && let Ok(image) = krilla::image::Image::from_jpeg(data.to_vec().into(), true)
    {
        return Some(Picture {
            smooth: image,
            sharp: None,
        });
    }
    Picture::new(picture.into_rgba8().into_raw(), (w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clusters_cover_the_letters_up_to_the_next() {
        let c = Clusters::new([4, 0, 2, 2], 7);
        assert_eq!(c.range(0), 0..2);
        assert_eq!(c.range(2), 2..4);
        assert_eq!(c.range(4), 4..7);
        assert_eq!(c.range(7), 7..7);
        assert_eq!(Clusters::default().range(3), 3..3);
    }

    #[test]
    fn a_glyph_with_two_meanings_takes_two_copies_of_the_font() {
        let data = include_bytes!("../../ui/fonts/Alexandria-UI.ttf");
        let mut face = Typeface::new(&Face::parse(data, 0).unwrap()).unwrap();
        assert_eq!(face.copy(5, "ب"), 0);
        assert_eq!(face.copy(5, "ت"), 1);
        assert_eq!(face.copy(5, "ب"), 0);
        assert_eq!(face.copy(6, "ت"), 0);
        assert_eq!(face.copy(5, "ن"), 2);
        assert!(face.copies[0].0 != face.copies[1].0 && face.copies[1].0 != face.copies[2].0);
        // Past the last copy the letters are told by `ActualText`.
        let more = (0..COPIES).map(|i| face.copy(5, &format!("x{i}")));
        assert_eq!(more.max(), Some(COPIES - 1));
        assert_eq!(face.copy(5, "y"), 0);
    }

    #[test]
    fn control_characters_keep_their_places() {
        assert_eq!(printable("أ\tب\n"), "أ ب ");
    }

    #[test]
    fn a_failed_page_leaves_a_document_that_can_be_finished() {
        let mut writer = Writer::new(&Info::default());
        let failed = writer.page((100., 100.), |canvas| {
            canvas.push_opacity(0.5);
            canvas.push_clip_rect(0., 0., 10., 10.);
            Err(Error::Cancelled)
        });
        assert_eq!(failed, Err(Error::Cancelled));
        writer.page((100., 100.), |_| Ok(())).unwrap();
        assert!(writer.finish().unwrap().starts_with(b"%PDF-1."));
    }

    #[test]
    fn a_damaged_picture_is_left_out_and_reported() {
        let mut writer = Writer::new(&Info::default());
        writer
            .page((100., 100.), |canvas| {
                let broken: Arc<[u8]> = b"\x89PNG\r\n\x1a\nnothing".as_slice().into();
                assert!(!canvas.picture(&broken, 0., 0., 10., 10.));
                Ok(())
            })
            .unwrap();
        assert!(writer.partial());
        writer.finish().unwrap();
    }
}
