// SPDX-License-Identifier: MPL-2.0
//! The arrows along rows that an app has drawn.
use std::borrow::Cow;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

/// The rows of a text as they are drawn. An app lends the ones it has: only
/// the rows that a key passes are asked for, and nothing is laid out again.
///
/// Places are bytes in the paragraph of the row. Letters are counted from the
/// left of the row, whatever way they run.
pub trait Rows {
    /// Names a row. Rows further down are greater.
    type Row: Copy + Ord;

    /// The row below, also in the next paragraph. None in the last one.
    fn below(&self, row: Self::Row) -> Option<Self::Row>;
    /// The row above.
    fn above(&self, row: Self::Row) -> Option<Self::Row>;
    /// Whether two rows belong to the same paragraph.
    fn same_paragraph(&self, a: Self::Row, b: Self::Row) -> bool;
    /// Whether the row is read from right to left.
    fn starts_right(&self, row: Self::Row) -> bool;
    /// The first and the last place for the caret in the row. The space where
    /// a line is broken is after the last one, and the mark of a list before
    /// the first.
    fn range(&self, row: Self::Row) -> Range<usize>;
    /// How many letters are drawn in the row.
    fn letters(&self, row: Self::Row) -> usize;
    /// The places at the left and at the right side of a letter. None for one
    /// that the caret passes without a stop, such as those outside
    /// [`Self::range`].
    fn letter(&self, row: Self::Row, letter: usize) -> Option<(usize, usize)>;
    /// How many letters are to the left of the caret in a row where
    /// [`Self::letter`] has none, such as an item of a list without text. An app
    /// that has the mark of a list among the letters of its row tells here
    /// where the mark ends. The others need not: it is where the row starts.
    fn blank(&self, row: Self::Row) -> usize {
        if self.starts_right(row) {
            self.letters(row)
        } else {
            0
        }
    }
    /// The text of the paragraph. Asked for once for a step by a word, and for
    /// a place that no letter has at a side.
    fn paragraph(&self, row: Self::Row) -> Cow<'_, str>;

    /// While Shift is held, the place where the selection starts, as seen from
    /// the paragraph of the row: 0 when it is in a paragraph before it, and
    /// `usize::MAX` when it is in one after it.
    fn anchor(&self, _row: Self::Row) -> Option<usize> {
        None
    }
}

/// The caret as it is drawn. Where letters of two directions meet, one place
/// in the text has two on the screen: beside the letter before it, and beside
/// the one after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spot<Row> {
    pub row: Row,
    /// The place in the text.
    pub at: usize,
    /// How many letters of the row are to the left of the caret.
    pub left: usize,
}

/// Where the caret is drawn at a place, when no arrow brought it there: beside
/// the letter before it, where what is typed goes on. No letter has a side at a
/// place right after something that is not drawn in the row, such as a picture
/// that floats: the caret is where that is. Inside a letter it goes after it.
pub fn spot<R: Rows + ?Sized>(rows: &R, row: R::Row, at: usize) -> Spot<R::Row> {
    let after = at > rows.range(row).start;
    let count = rows.letters(row);
    // The sides of the letters from the left: the caret's place at each, how
    // many letters are to the left there, and whether the letter ends there.
    let sides = || {
        (0..count).flat_map(|i| {
            let (a, b) = rows.letter(row, i).unwrap_or((usize::MAX, usize::MAX));
            [(a, i, a > b), (b, i + 1, b > a)]
                .into_iter()
                .filter(|(at, ..)| *at != usize::MAX)
        })
    };
    let places = || sides().map(|(place, ..)| place);
    let near = if places().any(|place| place == at) {
        Some(at)
    } else {
        let before = places().filter(|place| *place < at).max();
        let next = places().filter(|place| *place > at).min();
        let text = rows.paragraph(row);
        let inside = at < text.len() && text.grapheme_indices(true).all(|(i, _)| i != at);
        if inside {
            next.or(before)
        } else {
            before.or(next)
        }
    };
    let beside = |side: &(usize, usize, bool)| Some(side.0) == near;
    let left = sides()
        .find(|side| after && side.2 && beside(side))
        .or_else(|| sides().find(beside))
        .map_or_else(|| rows.blank(row), |side| side.1);
    Spot { row, at, left }
}

/// Where Home and End bring the caret: to the start or the end of the row for
/// who reads it.
pub fn row_edge<R: Rows + ?Sized>(rows: &R, row: R::Row, end: bool) -> Spot<R::Row> {
    let range = rows.range(row);
    spot(rows, row, if end { range.end } else { range.start })
}

/// Where the left or the right arrow brings the caret: over one letter, or from
/// the side of a row to the next row or the one before.
///
/// Rows can start at different sides. An arrow that comes to a row from the
/// one before goes over its letters and on to the one after, and the other
/// arrow goes all the way back. So `left_down` goes from step to step: whether
/// the left arrow goes down, once that is known. Any other key and a press of
/// the pointer start again with None.
///
/// The caret stays where it is when there is no further row.
pub fn step<R: Rows + ?Sized>(
    rows: &R,
    from: Spot<R::Row>,
    right: bool,
    left_down: Option<bool>,
) -> (Spot<R::Row>, Option<bool>) {
    let (to, left_down) = next(rows, from, right, left_down);
    (if to == from { from } else { outer(rows, to) }, left_down)
}

/// Where a step by a word ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Words {
    /// At the far side of the word that was passed, as on a Mac.
    Far,
    /// At the side of a word where the row starts for who reads it, as in Word
    /// for Windows. On the way back this is the far side too, so both arrows
    /// stop at the same sides. A mark such as a comma is a word of its own.
    Start,
}

impl Words {
    /// What people expect on this system.
    pub(super) const HERE: Self = if cfg!(target_vendor = "apple") {
        Self::Far
    } else {
        Self::Start
    };

    /// The words of a text, in order. In one that is read from right to left a
    /// date, a time or an amount is one word: its parts run the other way.
    pub(super) fn of(self, text: &str, rtl: bool) -> Vec<Range<usize>> {
        let words = self.parts(text);
        if rtl {
            whole_numbers(text, words)
        } else {
            words
        }
    }

    fn parts(self, text: &str) -> Vec<Range<usize>> {
        let range = |(start, word): (usize, &str)| start..start + word.len();
        if self == Self::Far {
            return text.unicode_word_indices().map(range).collect();
        }
        // Text from other programs has marks that only tell the direction.
        let blank = |c: char| {
            c.is_whitespace()
                || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        };
        let marks = |word: &str| !word.contains(char::is_alphanumeric);
        let mut words: Vec<Range<usize>> = vec![];
        let parts = text.split_word_bound_indices();
        for part in parts.filter(|(_, part)| !part.chars().all(blank)) {
            let part = range(part);
            match words.last_mut() {
                // Three dots are one.
                Some(last)
                    if last.end == part.start
                        && marks(&text[last.clone()])
                        && marks(&text[part.clone()]) =>
                {
                    last.end = part.end;
                }
                _ => words.push(part),
            }
        }
        words
    }
}

/// Whether a word is a number, also with the marks between its digits.
pub(super) fn is_number(word: &str) -> bool {
    word.contains(char::is_numeric) && !word.contains(char::is_alphabetic)
}

/// Joins the parts of each number, such as `12/05/2026`, and its signs, as in
/// `+966` and `50%`.
fn whole_numbers(text: &str, words: Vec<Range<usize>>) -> Vec<Range<usize>> {
    let mut whole: Vec<Range<usize>> = vec![];
    for mut word in words {
        // A sign that a number has taken.
        if whole.last().is_some_and(|last| word.start < last.end) {
            continue;
        }
        if !is_number(&text[word.clone()]) {
            whole.push(word);
            continue;
        }
        let after = &text[word.end..];
        let rest = after.trim_start_matches(['%', '٪', '‰', '$', '€', '£', '¥']);
        word.end += after.len() - rest.len();
        if let Some(last) = whole.iter().rposition(|w| is_number(&text[w.clone()])) {
            let between = &text[whole[last].end..word.start];
            if !between.contains(|c: char| c.is_whitespace() || c.is_alphanumeric()) {
                whole.truncate(last + 1);
                whole[last].end = word.end;
                continue;
            }
        }
        let before = text[..word.start].trim_end_matches(['+', '-', '−', '$', '€', '£', '¥']);
        if before.is_empty() || before.ends_with(char::is_whitespace) {
            word.start = before.len();
            while whole.last().is_some_and(|last| last.start >= word.start) {
                whole.pop();
            }
        }
        whole.push(word);
    }
    whole
}

/// The same by a word: on a Mac to its far side, and elsewhere to where a word
/// starts, as in Word for Windows.
pub fn step_word<R: Rows + ?Sized>(
    rows: &R,
    from: Spot<R::Row>,
    right: bool,
    left_down: Option<bool>,
) -> (Spot<R::Row>, Option<bool>) {
    by_word(rows, from, right, left_down, Words::HERE)
}

fn by_word<R: Rows + ?Sized>(
    rows: &R,
    from: Spot<R::Row>,
    right: bool,
    left_down: Option<bool>,
    stop: Words,
) -> (Spot<R::Row>, Option<bool>) {
    let (to, left_down) = next_word(rows, from, right, left_down, stop);
    (if to == from { from } else { outer(rows, to) }, left_down)
}

/// The one of two spots that is on the side an arrow points to: there an arrow
/// without Shift ends a selection.
pub fn toward<R: Rows + ?Sized>(
    rows: &R,
    a: Spot<R::Row>,
    b: Spot<R::Row>,
    right: bool,
) -> Spot<R::Row> {
    let further = if a.row == b.row {
        (b.left > a.left) == right
    } else {
        (b.row > a.row) == (right != rows.starts_right(a.row))
    };
    if further { b } else { a }
}

/// The spot over the next letter of the row to one side, and where the letter
/// starts in the text.
fn over<R: Rows + ?Sized>(
    rows: &R,
    from: Spot<R::Row>,
    right: bool,
) -> Option<(Spot<R::Row>, usize)> {
    let count = rows.letters(from.row);
    let mut left = from.left;
    loop {
        let letter = if right {
            Some(left).filter(|left| *left < count)?
        } else {
            left.checked_sub(1)?
        };
        left = if right { left + 1 } else { letter };
        if let Some((a, b)) = rows.letter(from.row, letter) {
            let at = if right { b } else { a };
            return Some((Spot { at, left, ..from }, a.min(b)));
        }
    }
}

/// Where a row is entered that the caret comes to from the left, or else from
/// the right.
fn enter<R: Rows + ?Sized>(rows: &R, row: R::Row, from_left: bool) -> Spot<R::Row> {
    let shown = |left: usize| Some((left, rows.letter(row, left)?));
    let mut letters = 0..rows.letters(row);
    let first = if from_left {
        letters.find_map(shown)
    } else {
        letters.rev().find_map(shown)
    };
    match first {
        Some((left, (at, _))) if from_left => Spot { row, at, left },
        Some((left, (_, at))) => Spot {
            row,
            at,
            left: left + 1,
        },
        None => spot(rows, row, rows.range(row).start),
    }
}

/// The place of a spot at the outer side of a row. A number at the end of an
/// Arabic row is drawn from the left, so its left side is before its first
/// digit; but there the row ends for who reads it, and what is typed goes on
/// after the number. The same at the start of a row.
///
/// A side that is the start or the end of the row anyway stays so, as in an
/// Arabic word in a paragraph from left to right. And who chooses letters gets
/// all that the caret passed.
///
/// The arrows here do this by themselves. An app does it for the spot that a
/// press of the pointer or the up or down arrow finds.
pub fn outer<R: Rows + ?Sized>(rows: &R, spot: Spot<R::Row>) -> Spot<R::Row> {
    let side = |right| over(rows, spot, right).is_none();
    let Range { start, end } = rows.range(spot.row);
    if side(false) == side(true) || spot.at == start || spot.at == end {
        return spot;
    }
    let at = if side(false) == rows.starts_right(spot.row) {
        end
    } else {
        start
    };
    match rows.anchor(spot.row) {
        Some(from) if spot.at.abs_diff(from) >= at.abs_diff(from) => spot,
        _ => Spot { at, ..spot },
    }
}

fn next<R: Rows + ?Sized>(
    rows: &R,
    from: Spot<R::Row>,
    right: bool,
    left_down: Option<bool>,
) -> (Spot<R::Row>, Option<bool>) {
    if let Some((spot, _)) = over(rows, from, right) {
        return (spot, left_down);
    }
    let left_down = left_down.unwrap_or_else(|| rows.starts_right(from.row));
    let row = if right != left_down {
        rows.below(from.row)
    } else {
        rows.above(from.row)
    };
    let to = row.map_or(from, |row| enter(rows, row, right));
    (to, Some(left_down))
}

fn next_word<R: Rows + ?Sized>(
    rows: &R,
    from: Spot<R::Row>,
    right: bool,
    mut left_down: Option<bool>,
    stop: Words,
) -> (Spot<R::Row>, Option<bool>) {
    let paragraph = rows.paragraph(from.row);
    let words = stop.of(&paragraph, rows.starts_right(from.row));
    // On in the row it stops before a word, and on the way back after it.
    let before = stop == Words::Start && right != rows.starts_right(from.row);
    let word_of = |letter: usize| {
        let word = words.partition_point(|word| word.end <= letter);
        words
            .get(word)
            .is_some_and(|word| word.contains(&letter))
            .then_some(word)
    };
    let mut now = from;
    // The word of the letter passed last, once there is one.
    let mut passed: Option<Option<usize>> = None;
    loop {
        if let Some((next, letter)) = over(rows, now, right) {
            let word = word_of(letter);
            let ends = match passed {
                Some(last) if before => word.is_some() && word != last,
                Some(last) => last.is_some() && word != last,
                None => false,
            };
            if ends {
                return (now, left_down);
            }
            passed = Some(word);
            now = next;
            continue;
        }
        let (next, down) = next(rows, now, right, left_down);
        // A word goes on in the next row of its paragraph. Another paragraph
        // is a step of its own.
        if next == now || !rows.same_paragraph(next.row, now.row) {
            return if now == from {
                (next, down)
            } else {
                (now, left_down)
            };
        }
        // The space between the two rows ends a word.
        if now.at != next.at {
            if !before && passed.flatten().is_some() {
                return (now, left_down);
            }
            passed = Some(None);
        }
        (now, left_down) = (next, down);
    }
}

#[cfg(test)]
mod tests;
