// SPDX-License-Identifier: MPL-2.0
//! Where each key brings the caret in Arabic, English and mixed rows.
//!
//! Microsoft documents two ways of the arrows in Word. The rules here are
//! `wdCursorMovementVisual`, "the next visually adjacent character", and not
//! `wdCursorMovementLogical`:
//! <https://learn.microsoft.com/office/vba/api/word.wdcursormovement>.
//! Ctrl and an arrow go "one word to the left" or "to the right", and Home and
//! End to the beginning and the end of the current line:
//! <https://support.microsoft.com/office/95ef89dd-7142-4b50-afb2-f762f663ceb2>.
//!
//! These pages give no places for mixed rows. The places below follow from the
//! rules and from the order in which the Unicode Bidirectional Algorithm draws
//! the letters (<https://www.unicode.org/reports/tr9/>). Ctrl and an arrow stop
//! before the next word or the next punctuation mark, whichever comes first
//! (<https://wordribbon.tips.net/T008336_Jumping_to_the_End_of_a_Word>); on a
//! Mac, Option and an arrow stop at the far side of the word.
use super::*;
use unicode_bidi::{BidiInfo, Level};

struct Row {
    paragraph: usize,
    range: Range<usize>,
    letters: Vec<(usize, usize)>,
}

/// Paragraphs with letters of the same width. Places in the tables are bytes of
/// all the paragraphs, with a line break between them.
struct Text {
    paragraphs: Vec<(&'static str, bool)>,
    rows: Vec<Row>,
    anchor: Option<usize>,
}

/// Paragraphs, from where, to the right, and each place on the way.
type Walk<'a> = (&'a [(&'static str, bool)], usize, bool, &'a [usize]);

const RTL: bool = true;
const LTR: bool = false;

/// Each paragraph with its direction, broken into rows at each `|`.
fn text(paragraphs: &[(&'static str, bool)]) -> Text {
    let mut out = Text {
        paragraphs: vec![],
        rows: vec![],
        anchor: None,
    };
    for (index, (broken, rtl)) in paragraphs.iter().enumerate() {
        let whole: &'static str = broken.replace('|', "").leak();
        let level = if *rtl { Level::rtl() } else { Level::ltr() };
        let bidi = BidiInfo::new(whole, Some(level));
        let mut start = 0;
        for part in broken.split('|') {
            let end = start + part.len();
            let letters: Vec<_> = part.grapheme_indices(true).collect();
            let levels: Vec<Level> = match bidi.paragraphs.first() {
                Some(paragraph) => {
                    let levels = bidi.reordered_levels(paragraph, start..end);
                    letters.iter().map(|(i, _)| levels[start + i]).collect()
                }
                None => vec![],
            };
            let drawn = BidiInfo::reorder_visual(&levels);
            let sides = drawn.into_iter().map(|i| {
                let (a, b) = (
                    start + letters[i].0,
                    start + letters[i].0 + letters[i].1.len(),
                );
                if levels[i].is_rtl() { (b, a) } else { (a, b) }
            });
            let shown = if end < whole.len() {
                part.trim_end_matches(' ')
            } else {
                part
            };
            out.rows.push(Row {
                paragraph: index,
                range: start..start + shown.len(),
                letters: sides.collect(),
            });
            start = end;
        }
        out.paragraphs.push((whole, *rtl));
    }
    out
}

impl Text {
    fn start(&self, paragraph: usize) -> usize {
        let before = self.paragraphs[..paragraph].iter();
        before.map(|(text, _)| text.len() + 1).sum()
    }

    fn at(&self, spot: Spot<usize>) -> usize {
        self.start(self.rows[spot.row].paragraph) + spot.at
    }

    /// The spot of a place, in the last row that has it.
    fn spot(&self, at: usize) -> Spot<usize> {
        let row = self
            .rows
            .iter()
            .rposition(|row| self.start(row.paragraph) + row.range.start <= at)
            .unwrap();
        spot(self, row, at - self.start(self.rows[row].paragraph))
    }

    /// All the steps of an arrow, to where it does not go on.
    fn walk_on(
        &self,
        from: Spot<usize>,
        right: bool,
        word: Option<Words>,
        left_down: &mut Option<bool>,
    ) -> Vec<Spot<usize>> {
        let mut way = vec![from];
        loop {
            let now = way[way.len() - 1];
            let (next, down) = match word {
                Some(stop) => by_word(self, now, right, *left_down, stop),
                None => step(self, now, right, *left_down),
            };
            *left_down = down;
            if next == now {
                return way;
            }
            way.push(next);
            assert!(way.len() < 500, "{:?}", self.paragraphs);
        }
    }

    fn walk(&self, from: usize, right: bool, word: Option<Words>) -> Vec<usize> {
        let way = self.walk_on(self.spot(from), right, word, &mut None);
        way[1..].iter().map(|spot| self.at(*spot)).collect()
    }
}

impl Rows for Text {
    type Row = usize;

    fn below(&self, row: usize) -> Option<usize> {
        Some(row + 1).filter(|row| *row < self.rows.len())
    }
    fn above(&self, row: usize) -> Option<usize> {
        row.checked_sub(1)
    }
    fn same_paragraph(&self, a: usize, b: usize) -> bool {
        self.rows[a].paragraph == self.rows[b].paragraph
    }
    fn starts_right(&self, row: usize) -> bool {
        self.paragraphs[self.rows[row].paragraph].1
    }
    fn range(&self, row: usize) -> Range<usize> {
        self.rows[row].range.clone()
    }
    fn letters(&self, row: usize) -> usize {
        self.rows[row].letters.len()
    }
    fn letter(&self, row: usize, letter: usize) -> Option<(usize, usize)> {
        let (a, b) = self.rows[row].letters[letter];
        let range = &self.rows[row].range;
        (a.min(b) >= range.start && a.max(b) <= range.end).then_some((a, b))
    }
    fn blank(&self, row: usize) -> usize {
        let Row { range, letters, .. } = &self.rows[row];
        let marks = letters.iter().filter(|(a, b)| *a.max(b) <= range.start);
        if self.starts_right(row) {
            letters.len() - marks.count()
        } else {
            marks.count()
        }
    }
    fn paragraph(&self, row: usize) -> Cow<'_, str> {
        self.paragraphs[self.rows[row].paragraph].0.into()
    }
    fn anchor(&self, row: usize) -> Option<usize> {
        let start = self.start(self.rows[row].paragraph);
        let len = self.paragraph(row).len();
        self.anchor.map(|at| {
            if at > start + len {
                usize::MAX
            } else {
                at.saturating_sub(start)
            }
        })
    }
}

/// An Arabic letter is two bytes long.
#[test]
fn an_arrow_goes_to_its_side() {
    let left = false;
    let right = true;
    #[rustfmt::skip]
    let table: &[Walk] = &[
        // English and Arabic.
        (&[("Port", LTR)], 0, right, &[1, 2, 3, 4]),
        (&[("Port", LTR)], 4, left, &[3, 2, 1, 0]),
        (&[("ميناء", RTL)], 0, left, &[2, 4, 6, 8, 10]),
        (&[("ميناء", RTL)], 10, right, &[8, 6, 4, 2, 0]),
        // Mixed: over each word from one side to the other. At its outer side
        // the row ends for who reads it.
        (&[("Port ميناء", LTR)], 0, right, &[1, 2, 3, 4, 5, 13, 11, 9, 7, 15]),
        (&[("ميناء 12", RTL)], 0, left, &[2, 4, 6, 8, 10, 11, 12, 13]),
        (&[("ميناء ١٢", RTL)], 0, left, &[2, 4, 6, 8, 10, 11, 13, 15]),
        // On to the next row. The space at the break is not a step of its own.
        (&[("ميناء |بحر", RTL)], 0, left, &[2, 4, 6, 8, 10, 11, 13, 15, 17]),
        (&[("ميناء |بحر", RTL)], 17, right, &[15, 13, 11, 10, 8, 6, 4, 2, 0]),
        (&[("abc |de", LTR)], 0, right, &[1, 2, 3, 4, 5, 6]),
        // A space at the end is a letter to pass, and so is a blank line.
        (&[("I ", LTR), ("", LTR), ("I", LTR)], 0, right, &[1, 2, 3, 4, 5]),
        // Through rows of both directions.
        (&[("مرفأ", RTL), ("III", LTR), ("بحر", RTL)], 0, left,
            &[2, 4, 6, 8, 12, 11, 10, 9, 13, 15, 17, 19]),
    ];
    for (paragraphs, from, right, way) in table {
        let text = text(paragraphs);
        assert_eq!(text.walk(*from, *right, None), *way, "{paragraphs:?}");
    }
}

/// What is typed in an item without text goes after its mark.
#[test]
fn the_caret_of_an_empty_item_is_after_its_mark() {
    for (rtl, after) in [(LTR, 2), (RTL, 0)] {
        let mut text = text(&[("- ", rtl), ("I", rtl)]);
        text.rows[0].range.start = 2;
        let item = Spot {
            row: 0,
            at: 2,
            left: after,
        };
        assert_eq!(text.spot(2), item);
        assert_eq!(row_edge(&text, 0, false), item);
        // An arrow that comes back to it, too.
        let mut down = None;
        let way = text.walk_on(item, !rtl, None, &mut down);
        let back = text.walk_on(way[way.len() - 1], rtl, None, &mut down);
        assert_eq!(back[back.len() - 1], item);
    }
}

/// The picture has three bytes between `b` and `c`, and is not drawn in the row.
#[test]
fn the_caret_after_a_picture_that_floats_is_at_its_place() {
    let mut text = text(&[("ab\u{fffc}cd", LTR)]);
    text.rows[0].letters = vec![(0, 1), (1, 2), (2, 6), (6, 7)];
    let left = [0, 1, 2, 5, 6, 7].map(|at| spot(&text, 0, at).left);
    assert_eq!(left, [0, 1, 2, 2, 3, 4]);
}

#[test]
fn the_other_arrow_goes_all_the_way_back() {
    let text = text(&[("مرفأ", RTL), ("III", LTR), ("بحر", RTL)]);
    let mut down = None;
    let on = text.walk_on(text.spot(0), false, None, &mut down);
    let back = text.walk_on(on[on.len() - 1], true, None, &mut down);
    let back: Vec<_> = back.into_iter().map(|spot| text.at(spot)).collect();
    assert_eq!(back, [19, 17, 15, 13, 9, 10, 11, 12, 8, 6, 4, 2, 0]);
}

/// One key gets from the first row to the last one, whatever way the rows are
/// read, and the other key back. In a row each step passes one letter.
#[test]
fn an_arrow_gets_through_all_rows() {
    let rows = [
        "ميناء",
        "",
        "12",
        "ميناء 12",
        "12 بحر",
        "بحر Port",
        "...",
        "Port",
        "Port ميناء 12",
        "Port ميناء |ميناء 12 |Port",
    ];
    let rows = || rows.iter().flat_map(|row| [(*row, RTL), (*row, LTR)]);
    for a in rows() {
        for b in rows() {
            for c in rows() {
                let text = text(&[a, b, c]);
                let mut down = None;
                let begin = text.walk_on(text.spot(0), a.1, None, &mut down);
                // The way there starts at the side of the first row.
                let begin = begin[begin.len() - 1];
                assert_eq!(begin.row, 0, "{a:?} {b:?} {c:?}");
                let on = text.walk_on(begin, !a.1, None, &mut down);
                let back = text.walk_on(on[on.len() - 1], a.1, None, &mut down);
                let stops: usize = (0..text.rows.len())
                    .map(|row| {
                        let shown = |letter: &usize| text.letter(row, *letter).is_some();
                        (0..text.letters(row)).filter(shown).count() + 1
                    })
                    .sum();
                assert_eq!(on.len(), stops, "{a:?} {b:?} {c:?}");
                let left = |way: &[Spot<usize>]| -> Vec<_> {
                    way.iter().map(|spot| (spot.row, spot.left)).collect()
                };
                let mut there = left(&on);
                there.reverse();
                assert_eq!(left(&back), there, "{a:?} {b:?} {c:?}");
            }
        }
    }
}

#[test]
fn on_a_mac_an_arrow_goes_to_the_far_side_of_a_word() {
    let left = false;
    let right = true;
    #[rustfmt::skip]
    let table: &[Walk] = &[
        (&[("one two", LTR)], 0, right, &[3, 7]),
        (&[("one two", LTR)], 7, left, &[4, 0]),
        (&[("ميناء بحر", RTL)], 0, left, &[10, 17]),
        (&[("ميناء بحر", RTL)], 17, right, &[11, 0]),
        // A number too, in both kinds of digits.
        (&[("ميناء 12", RTL)], 0, left, &[10, 13]),
        (&[("ميناء ١٢", RTL)], 0, left, &[10, 15]),
        // Latin letters and the number beside them are drawn from the left.
        (&[("ميناء Port 12 بحر", RTL)], 0, left, &[10, 16, 11, 25]),
        (&[("ميناء Port 12 بحر", RTL)], 25, right, &[19, 15, 18, 0]),
        // On to the next row, also in the middle of a word.
        (&[("ميناء |بحر", RTL)], 0, left, &[10, 17]),
        (&[("abc|def gh", LTR)], 0, right, &[6, 9]),
        // Another paragraph is a step of its own.
        (&[("ميناء", RTL), ("Port", LTR)], 0, left, &[10, 15, 11]),
    ];
    for (paragraphs, from, right, way) in table {
        let text = text(paragraphs);
        assert_eq!(
            text.walk(*from, *right, Some(Words::Far)),
            *way,
            "{paragraphs:?}"
        );
    }
}

/// Both arrows stop at the side of a word where the row starts.
#[test]
fn on_windows_an_arrow_stops_where_a_word_starts() {
    let left = false;
    let right = true;
    #[rustfmt::skip]
    let table: &[Walk] = &[
        (&[("one two", LTR)], 0, right, &[4, 7]),
        (&[("one two", LTR)], 7, left, &[4, 0]),
        (&[("one two", LTR)], 1, right, &[4, 7]),
        (&[("one two", LTR)], 3, right, &[4, 7]),
        (&[("ميناء بحر", RTL)], 0, left, &[11, 17]),
        (&[("ميناء بحر", RTL)], 17, right, &[11, 0]),
        // A punctuation mark is a stop of its own, and three dots are one.
        (&[("one, two...", LTR)], 0, right, &[3, 5, 8, 11]),
        (&[("one, two...", LTR)], 11, left, &[8, 5, 3, 0]),
        (&[("ميناء، بحر", RTL)], 0, left, &[10, 13, 19]),
        (&[("ميناء، بحر", RTL)], 19, right, &[13, 10, 0]),
        // A number too, in both kinds of digits.
        (&[("ميناء 12", RTL)], 0, left, &[11, 13]),
        (&[("ميناء ١٢", RTL)], 0, left, &[11, 15]),
        // A date is one word in an Arabic row.
        (&[("موعد 12/05/2026 غدا", RTL)], 0, left, &[9, 20, 26]),
        (&[("موعد 12/05/2026 غدا", RTL)], 26, right, &[20, 19, 0]),
        // The marks for the direction are no words.
        (&[("one \u{200f} two", LTR)], 0, right, &[8, 11]),
        // In a word that runs the other way: at the same side.
        (&[("ميناء Port 12 بحر", RTL)], 0, left, &[11, 15, 19, 25]),
        (&[("ميناء Port 12 بحر", RTL)], 25, right, &[19, 15, 18, 0]),
        (&[("abc ميناء xyz", LTR)], 0, right, &[4, 15, 18]),
        (&[("abc ميناء xyz", LTR)], 18, left, &[15, 14, 0]),
        // On to the next row, also in the middle of a word.
        (&[("ميناء |بحر", RTL)], 0, left, &[11, 17]),
        (&[("ميناء |بحر", RTL)], 17, right, &[11, 0]),
        (&[("abc |de", LTR)], 3, right, &[4, 6]),
        (&[("abc|def gh", LTR)], 0, right, &[7, 9]),
        // Another paragraph is a step of its own.
        (&[("ميناء", RTL), ("Port", LTR)], 0, left, &[10, 15, 11]),
        (&[("one ", LTR), ("two", LTR)], 0, right, &[4, 5, 8]),
    ];
    for (paragraphs, from, right, way) in table {
        let text = text(paragraphs);
        let steps = text.walk(*from, *right, Some(Words::Start));
        assert_eq!(steps, *way, "{paragraphs:?} {from}");
    }
}

/// Home and End follow the reading: Home is at the right of an Arabic row.
#[test]
fn home_and_end_go_to_the_edges_of_the_row() {
    #[rustfmt::skip]
    let table = [
        // Row, start and end, and how many letters are to the left of each.
        ("Port", LTR, 0, (0, 0), (4, 4)),
        ("ميناء", RTL, 0, (0, 5), (10, 0)),
        ("ميناء |بحر", RTL, 0, (0, 6), (10, 1)),
        ("ميناء |بحر", RTL, 1, (11, 3), (17, 0)),
        ("one |two", LTR, 0, (0, 0), (3, 3)),
        ("one |two", LTR, 1, (4, 0), (7, 3)),
        ("", RTL, 0, (0, 0), (0, 0)),
    ];
    for (paragraph, rtl, row, start, end) in table {
        let text = text(&[(paragraph, rtl)]);
        for (to_end, (at, left)) in [(false, start), (true, end)] {
            let expected = Spot { row, at, left };
            assert_eq!(row_edge(&text, row, to_end), expected, "{paragraph}");
        }
    }
}

/// What an arrow comes to at the left and at the right side of a row.
#[test]
fn the_outer_sides_of_a_row_are_its_start_and_end() {
    for (source, rtl, left, right) in [
        ("ميناء 12", RTL, 13, 0),
        ("ميناء Port", RTL, 15, 0),
        ("Port ميناء", RTL, 15, 0),
        ("Port ميناء", LTR, 0, 15),
        ("ميناء Port", LTR, 0, 15),
        // One word runs its own way.
        ("ميناء", LTR, 10, 0),
        ("Port", RTL, 0, 4),
    ] {
        let text = text(&[(source, rtl)]);
        // There and back, so that the caret comes to each side with a step.
        let mut now = text.spot(0);
        for right in [true, false, true] {
            let way = text.walk_on(now, right, None, &mut None);
            now = way[way.len() - 1];
        }
        assert_eq!(now.at, right, "{source} {rtl}");
        let way = text.walk_on(now, false, None, &mut None);
        assert_eq!(way[way.len() - 1].at, left, "{source} {rtl}");
    }
}

/// With Shift all that the caret passed is chosen, from both ends.
#[test]
fn a_selection_has_the_letters_that_were_passed() {
    let mut text = text(&[("ميناء 12", RTL)]);
    for (anchor, steps, at) in [(0, 8, 13), (13, 2, 11), (0, 3, 6)] {
        text.anchor = Some(anchor);
        let mut now = text.spot(anchor);
        for _ in 0..steps {
            now = step(&text, now, false, None).0;
        }
        assert_eq!(now.at, at, "from {anchor}");
    }
}

#[test]
fn an_arrow_ends_a_selection_on_its_side() {
    let arabic = text(&[("ميناء", RTL), ("بحر", RTL)]);
    let latin = text(&[("Port", LTR), ("Port", LTR)]);
    for (text, a, b, left, right) in [
        (&arabic, 2, 8, 8, 2),
        (&arabic, 2, 13, 13, 2),
        (&latin, 1, 3, 1, 3),
        (&latin, 1, 7, 1, 7),
    ] {
        for (one, other) in [(a, b), (b, a)] {
            let [one, other] = [one, other].map(|at| text.spot(at));
            let to = |right| text.at(toward(text, one, other, right));
            assert_eq!((to(false), to(true)), (left, right), "{a} {b}");
        }
    }
}

/// The caret stands beside the letter before it.
#[test]
fn one_place_with_two_sides() {
    for (source, rtl, at, left) in [
        ("Port ميناء", LTR, 4, 4),
        ("Port ميناء", LTR, 5, 5),
        ("Port ميناء", LTR, 15, 5),
        ("ميناء 12", RTL, 0, 8),
        ("ميناء 12", RTL, 11, 2),
        ("ميناء 12", RTL, 13, 2),
        // Between the two halves of a letter: after it.
        ("ميناء", RTL, 3, 3),
    ] {
        let text = text(&[(source, rtl)]);
        assert_eq!(text.spot(at).left, left, "{source} {at}");
    }
}

/// The mark of a list is drawn in the row, but the caret does not go there.
#[test]
fn the_mark_of_a_list_is_passed_over() {
    let mut text = text(&[("1. ab", LTR), ("cd", LTR)]);
    text.rows[0].range.start = 3;
    assert_eq!(text.walk(5, false, None), [4, 3]);
    for stop in [Words::Far, Words::Start] {
        assert_eq!(text.walk(5, false, Some(stop)), [3]);
    }
    assert_eq!(text.walk(8, false, None), [7, 6, 5, 4, 3]);
    assert_eq!(row_edge(&text, 0, false).at, 3);
}
