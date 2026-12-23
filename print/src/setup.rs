// SPDX-License-Identifier: MPL-2.0
//! What the user chooses about the pages of a job. The printer, the copies and
//! the like are in [`crate::system::JobOptions`].
use crate::{Error, Result};
use std::collections::BTreeMap;

/// A paper size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Paper {
    /// The size the document itself has.
    #[default]
    Document,
    A3,
    A4,
    A5,
    B5,
    Letter,
    Legal,
    Tabloid,
}

impl Paper {
    /// Every choice, in the order of the print window.
    pub const ALL: [Self; 8] = [
        Self::Document,
        Self::A4,
        Self::A3,
        Self::A5,
        Self::B5,
        Self::Letter,
        Self::Legal,
        Self::Tabloid,
    ];

    /// Width and height in points, upright. `None` for the document's own.
    pub fn size(self) -> Option<(f32, f32)> {
        const MM: f32 = 72. / 25.4;
        Some(match self {
            Self::Document => return None,
            Self::A3 => (297. * MM, 420. * MM),
            Self::A4 => (210. * MM, 297. * MM),
            Self::A5 => (148. * MM, 210. * MM),
            Self::B5 => (176. * MM, 250. * MM),
            Self::Letter => (612., 792.),
            Self::Legal => (612., 1008.),
            Self::Tabloid => (792., 1224.),
        })
    }

    /// The named paper of these measures in either direction, within 1 mm.
    pub fn matching(width: f32, height: f32) -> Option<Self> {
        let (short, long) = (width.min(height), width.max(height));
        Self::ALL.into_iter().find(|paper| {
            paper
                .size()
                .is_some_and(|(w, h)| (w - short).abs() < 3. && (h - long).abs() < 3.)
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Orientation {
    /// As each page of the document is.
    #[default]
    Document,
    Portrait,
    Landscape,
}

impl Orientation {
    /// Turns a paper of these measures, if a direction was chosen.
    pub fn apply(self, (w, h): (f32, f32)) -> (f32, f32) {
        match self {
            Self::Document => (w, h),
            Self::Portrait => (w.min(h), w.max(h)),
            Self::Landscape => (w.max(h), w.min(h)),
        }
    }
}

/// Which sides of the sheets are printed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sides {
    #[default]
    One,
    /// Both, turned like a book.
    LongEdge,
    /// Both, turned like a calendar.
    ShortEdge,
}

/// The empty edge of the paper.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Margins {
    /// Those of the document.
    #[default]
    Document,
    None,
    Narrow,
    Normal,
    Wide,
}

impl Margins {
    pub const ALL: [Self; 5] = [
        Self::Document,
        Self::Normal,
        Self::Narrow,
        Self::Wide,
        Self::None,
    ];

    /// Top, right, bottom and left in points. `None` for the document's own.
    pub fn points(self) -> Option<[f32; 4]> {
        Some(match self {
            Self::Document => return None,
            Self::None => [0.; 4],
            Self::Narrow => [36.; 4],
            Self::Normal => [72.; 4],
            Self::Wide => [72., 144., 72., 144.],
        })
    }
}

/// How large a page is on the paper.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Scale {
    /// As large as the paper allows.
    #[default]
    Fit,
    /// As wide as the paper; the height goes on over more pages. For an app
    /// that lays its pages out for it, such as a sheet.
    Width,
    /// 100%.
    Actual,
    /// This many percent.
    Percent(u16),
}

impl Scale {
    /// The percentages a user can ask for.
    pub const RANGE: std::ops::RangeInclusive<u16> = 10..=400;
}

/// What the user chose about the pages.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Setup {
    /// Such as `1-3, 7`; empty for every page.
    pub pages: String,
    pub paper: Paper,
    pub orientation: Orientation,
    pub margins: Margins,
    pub scale: Scale,
    /// The app's own choices, by id: the index picked, or 0 and 1 for a switch.
    pub options: BTreeMap<&'static str, usize>,
}

impl Setup {
    /// The app's own choice `id`, or its first when it was never set.
    pub fn option(&self, id: &str) -> usize {
        self.options.get(id).copied().unwrap_or(0)
    }

    /// The pages to print, counted from 0, in the order they were asked for.
    pub fn selected(&self, count: usize) -> Result<Vec<usize>> {
        page_range(&self.pages, count).ok_or(Error::NoPages)
    }

    /// The sheet a page of this size goes on.
    pub fn sheet(&self, page: (f32, f32)) -> (f32, f32) {
        let paper = match self.paper.size() {
            None => page,
            // Without a chosen direction the paper lies as the page does.
            Some((w, h)) if page.0 > page.1 => (h, w),
            Some(size) => size,
        };
        self.orientation.apply(paper)
    }
}

/// Reads `1-3, 7`. Empty is every page; `5-` is from 5 to the end and `-3` up
/// to 3. Arabic digits and separators count as well. Pages past the end are
/// left out. `None` when it cannot be read, or names no page.
pub fn page_range(text: &str, count: usize) -> Option<Vec<usize>> {
    let text: String = text
        .chars()
        .filter(|c| !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .map(|c| match c {
            '٠'..='٩' => char::from(b'0' + (c as u32 - '٠' as u32) as u8),
            '۰'..='۹' => char::from(b'0' + (c as u32 - '۰' as u32) as u8),
            '،' | ';' | '؛' => ',',
            '–' | '—' | '−' => '-',
            c => c,
        })
        .collect();
    if text.trim().is_empty() {
        return (count > 0).then(|| (0..count).collect());
    }
    let number = |s: &str| -> Option<usize> {
        let s = s.trim();
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            // More digits than any page number has: past the end.
            .then(|| s.parse().unwrap_or(usize::MAX))
            .filter(|&n| n > 0)
    };
    let mut pages = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (from, to) = match part.split_once('-') {
            None => {
                let n = number(part)?;
                (n, n)
            }
            Some((from, to)) => {
                if from.trim().is_empty() && to.trim().is_empty() {
                    return None;
                }
                let from = if from.trim().is_empty() {
                    1
                } else {
                    number(from)?
                };
                let to = if to.trim().is_empty() {
                    count
                } else {
                    number(to)?
                };
                (from, to)
            }
        };
        if from <= to {
            pages.extend((from..=to.min(count)).map(|n| n - 1));
        } else {
            // 5-2 prints backwards.
            pages.extend((to..=from.min(count)).rev().map(|n| n - 1));
        }
        // A repeated part must not grow the job without end.
        if pages.len() > count.saturating_mul(4).max(10_000) {
            return None;
        }
    }
    (!pages.is_empty()).then_some(pages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_page_ranges() {
        let range = |text| page_range(text, 10);
        assert_eq!(range(""), Some((0..10).collect()));
        assert_eq!(range(" 1-3, 7 "), Some(vec![0, 1, 2, 6]));
        assert_eq!(range("٢-٤، ٩"), Some(vec![1, 2, 3, 8]));
        assert_eq!(range("8-"), Some(vec![7, 8, 9]));
        assert_eq!(range("-2"), Some(vec![0, 1]));
        assert_eq!(range("3-1"), Some(vec![2, 1, 0]));
        assert_eq!(range("9-99"), Some(vec![8, 9]));
        assert_eq!(range("2,2"), Some(vec![1, 1]));
        assert_eq!(range("99999999999999999999999"), None);
        for bad in ["0", "11", "a", "-", "1-2-3", "1..3", ","] {
            assert_eq!(range(bad), None, "{bad}");
        }
        assert_eq!(page_range("", 0), None);
    }

    #[test]
    fn a_repeated_range_stays_bounded() {
        assert_eq!(page_range(&"1-9999,".repeat(1000), 9999), None);
    }

    #[test]
    fn paper_lies_as_the_page_does() {
        let mut setup = Setup {
            paper: Paper::Letter,
            ..Setup::default()
        };
        assert_eq!(setup.sheet((960., 540.)), (792., 612.));
        assert_eq!(setup.sheet((540., 960.)), (612., 792.));
        setup.orientation = Orientation::Portrait;
        assert_eq!(setup.sheet((960., 540.)), (612., 792.));
        setup.paper = Paper::Document;
        setup.orientation = Orientation::Document;
        assert_eq!(setup.sheet((960., 540.)), (960., 540.));
    }

    #[test]
    fn finds_the_name_of_a_paper() {
        assert_eq!(Paper::matching(595.3, 841.9), Some(Paper::A4));
        assert_eq!(Paper::matching(792., 612.), Some(Paper::Letter));
        assert_eq!(Paper::matching(960., 540.), None);
    }
}
