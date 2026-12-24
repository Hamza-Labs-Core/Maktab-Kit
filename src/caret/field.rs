// SPDX-License-Identifier: MPL-2.0
//! The keys in a text field, of which only the text is known. Slint steps back
//! and on in the text, so in an Arabic word each arrow goes to the other side;
//! and its Home and End go to the left and the right end of the line, which in
//! an Arabic one are the wrong ways round. On a Mac Slint does nothing with the
//! two keys, and what is typed next takes the place of the selected text.
//!
//! Slint does not tell where it breaks a long line, so in a field of more than
//! one row Home and End go to the start and the end of the whole paragraph
//! when it has Arabic letters.
use super::rows::{Words, is_number};
use std::cell::RefCell;
use std::ops::Range;
use unicode_bidi::{BidiClass, BidiInfo, Direction, Level, get_base_direction};
use unicode_segmentation::UnicodeSegmentation;

/// The keys, as `caret.slint` numbers them.
const HOME: i32 = 0;
const LEFT: i32 = 2;
const RIGHT: i32 = 3;

/// The arrows in the fields of a window. It remembers where the last arrow left
/// the caret of which text, and whether the left arrow goes down from there.
#[derive(Default)]
pub struct Way(RefCell<Option<(String, usize, bool)>>);

impl Way {
    /// Where the left or the right arrow brings the caret from `at`; `anchor`
    /// is the other end of the selection, `word` a step by a word, and `keep`
    /// the Shift key. None where Slint goes the right way by itself.
    pub fn step(
        &self,
        text: &str,
        at: usize,
        anchor: usize,
        right: bool,
        word: bool,
        keep: bool,
    ) -> Option<usize> {
        let before = self.0.take().filter(|way| way.0 == text && way.1 == at);
        let word = word.then_some(Words::HERE);
        let key = Step { right, word, keep };
        let (to, left_down) = step(text, at, anchor, key, before.map(|way| way.2))?;
        self.0
            .replace(left_down.map(|down| (text.to_owned(), to, down)));
        Some(to)
    }
}

/// How far Ctrl with Backspace, or with Delete when it is `on`, deletes from
/// `at`: to where a word starts, as Ctrl with an arrow goes, but in the order of
/// the text. None at the end of the text, and on a Mac, where Slint does it.
pub fn word_beside(text: &str, at: usize, on: bool) -> Option<usize> {
    if Words::HERE == Words::Start {
        start_beside(text, at, on)
    } else {
        None
    }
}

fn start_beside(text: &str, at: usize, on: bool) -> Option<usize> {
    let (start, end) = line_at(text, at);
    let from = at.clamp(start, end);
    // The break between two lines goes by itself.
    if on && from == end {
        return (end < text.len()).then_some(end + 1);
    }
    if !on && from == start {
        return start.checked_sub(1);
    }
    let words = Words::Start.of(&text[start..end], runs_left(text, (start, end)));
    let mut starts = words.into_iter().map(|word| start + word.start);
    Some(if on {
        starts.find(|word| *word > from).unwrap_or(end)
    } else {
        starts.rfind(|word| *word < from).unwrap_or(start)
    })
}

/// True for a letter that is written from right to left.
fn from_right(c: char) -> bool {
    c.is_alphabetic()
        && matches!(c, '\u{590}'..='\u{8ff}' | '\u{fb1d}'..='\u{fdff}' | '\u{fe70}'..='\u{fefc}')
}

/// Where Home (0), End (1), or Cmd with the left (2) or the right (3) arrow
/// brings the caret from `at`: the start or the end of its line as it is read. None where Slint is right: in a line without such letters,
/// but for Home and End on a Mac.
pub fn line_edge(text: &str, at: usize, key: i32) -> Option<usize> {
    let (start, end) = line_at(text, at);
    let line = &text[start..end];
    let unknown = cfg!(target_os = "macos") && key < LEFT;
    if !unknown && !line.chars().any(from_right) {
        return None;
    }
    // The first letter tells which way a line goes.
    let rtl = line
        .chars()
        .find(|c| c.is_alphabetic())
        .is_some_and(from_right);
    let to_start = match key {
        LEFT => !rtl,
        RIGHT => rtl,
        key => key == HOME,
    };
    Some(if to_start { start } else { end })
}

/// Where the line around `at` starts and ends.
fn line_at(text: &str, at: usize) -> (usize, usize) {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    (
        text[..at].rfind('\n').map_or(0, |i| i + 1),
        text[at..].find('\n').map_or(text.len(), |i| at + i),
    )
}

/// Whether the line from `start` to `end` is read from right to left. One
/// without letters, as a blank one or a number, goes on in the way of the
/// nearest line before it that has some, or else of the nearest one after it.
fn runs_left(text: &str, (start, end): (usize, usize)) -> bool {
    let way = |line: &str| match get_base_direction(line) {
        Direction::Ltr => Some(false),
        Direction::Rtl => Some(true),
        Direction::Mixed => None,
    };
    way(&text[start..end])
        .or_else(|| text[..start].rsplit('\n').find_map(way))
        .or_else(|| text[end..].split('\n').find_map(way))
        .unwrap_or(false)
}

/// An arrow key.
#[derive(Clone, Copy)]
struct Step {
    /// To the right, else to the left.
    right: bool,
    /// By a word.
    word: Option<Words>,
    /// The selection grows; without it, it ends.
    keep: bool,
}

/// A line as it is on the screen.
struct Line {
    /// It is read from right to left.
    rtl: bool,
    classes: Vec<BidiClass>,
    levels: Vec<Level>,
    /// The places of the caret in the text, in order, and how many letters are
    /// to the left of it there. Slint draws the caret before the letter that
    /// follows in the text, and at the end after the last one.
    stops: Vec<(usize, usize)>,
}

impl Line {
    fn new(line: &str) -> Self {
        let bidi = BidiInfo::new(line, None);
        let letters: Vec<(usize, Level)> = line
            .grapheme_indices(true)
            .map(|(i, _)| (i, bidi.levels[i]))
            .collect();
        let levels: Vec<Level> = letters.iter().map(|(_, level)| *level).collect();
        let mut stops: Vec<(usize, usize)> = letters.iter().map(|(i, _)| (*i, 0)).collect();
        for (left, letter) in BidiInfo::reorder_visual(&levels).into_iter().enumerate() {
            stops[letter].1 = left + usize::from(levels[letter].is_rtl());
        }
        let end = match (stops.last(), levels.last()) {
            (Some((_, left)), Some(level)) if level.is_rtl() => left - 1,
            (Some((_, left)), _) => left + 1,
            _ => 0,
        };
        stops.push((line.len(), end));
        let rtl = bidi.paragraphs.first().is_some_and(|p| p.level.is_rtl());
        Self {
            rtl,
            classes: bidi.original_classes,
            levels: bidi.levels,
            stops,
        }
    }

    /// How many letters are to the left of the caret at `at`.
    fn left_of(&self, at: usize) -> usize {
        let after = self.stops.partition_point(|(stop, _)| *stop <= at);
        self.stops[after.saturating_sub(1)].1
    }

    /// Whether a word is a number in a line from right to left that stands by
    /// itself. One after Latin letters goes with them, but not one in Arabic
    /// digits.
    fn number(&self, line: &str, word: &Range<usize>) -> bool {
        use BidiClass::{AL, AN, L, R};
        let mut before = self.classes[..word.start].iter().rev();
        self.rtl
            && is_number(&line[word.clone()])
            && (self.classes[word.clone()].contains(&AN)
                || before.find(|class| matches!(class, L | R | AL)) != Some(&L))
    }

    /// Where an arrow by words stops, each with the letters to the left of it.
    ///
    /// Slint draws the caret beside the letter that follows. So before a part
    /// that runs against the line, as a number in an Arabic one, it is already
    /// at the far side of it. On the near side is the end of the word before.
    fn sides(&self, line: &str, stop: Words, right: bool) -> Vec<(usize, usize)> {
        let words = stop.of(line, self.rtl);
        // Whether one place is nearer to where the line starts than another.
        let nearer = |a: usize, b: usize| {
            let (a, b) = (self.left_of(a), self.left_of(b));
            if self.rtl { a > b } else { a < b }
        };
        let near = stop == Words::Start || right == self.rtl;
        let mut sides = vec![];
        for (i, word) in words.iter().enumerate() {
            let number = self.number(line, word);
            let against = number || self.levels[word.start].is_rtl() != self.rtl;
            sides.push(if !near {
                if against && !number {
                    word.start
                } else {
                    word.end
                }
            } else if !against {
                word.start
            } else if !number && nearer(word.end, word.start) {
                word.end
            } else {
                let mut ends = words[..i].iter().rev().map(|word| word.end);
                ends.find(|end| nearer(*end, word.start)).unwrap_or(0)
            });
            // What is typed after a number at the end of the line goes on there.
            if number && word.end == line.len() {
                sides.push(word.end);
            }
        }
        sides.into_iter().map(|at| (at, self.left_of(at))).collect()
    }

    /// The places of the caret but for those in a number, unless it is in that
    /// one already.
    fn open(&self, line: &str, stop: Words, from: Option<usize>) -> Vec<(usize, usize)> {
        let mut numbers = stop.of(line, self.rtl);
        numbers.retain(|word| {
            let inside = from.is_some_and(|from| word.start < from && from < word.end);
            !inside && self.number(line, word)
        });
        let hidden = |at: usize| at > 0 && numbers.iter().any(|word| word.contains(&at));
        let stops = self.stops.iter().copied();
        stops.filter(|(at, _)| !hidden(*at)).collect()
    }
}

/// Where an arrow brings the caret from `at`: to the side it points to. None
/// where Slint is right, among lines without Arabic letters; by words it is so
/// only on a Mac.
///
/// Where the two directions meet, one place in the text has two on the screen,
/// and Slint draws the caret in one of them. A step goes to the next place
/// where it can be, so in a line each one goes the right way.
///
/// Between a line from right to left and one from left to right the way on
/// turns around, and a key would go back and forth. So `left_down` goes from
/// step to step: whether the left arrow goes to the line below, once an arrow
/// came to another line. One key gets through all lines, and the other one
/// goes back the same way.
fn step(
    text: &str,
    at: usize,
    anchor: usize,
    key: Step,
    left_down: Option<bool>,
) -> Option<(usize, Option<bool>)> {
    let (start, end) = line_at(text, at);
    let line = &text[start..end];
    let ends = !key.keep && key.word.is_none() && anchor != at;
    let (first, last) = line_at(text, if ends { anchor } else { at });
    // From the edge of a line a step can come to the one before or after.
    let near = |yes: bool, to: usize| line_at(text, if yes { to } else { at });
    let before = near(at == start && start > 0, start.saturating_sub(1));
    let after = near(at == end && end < text.len(), end + 1);
    if left_down.is_none()
        && key.word != Some(Words::Start)
        && ![(start, end), (first, last), before, after]
            .into_iter()
            .any(|line| text[line.0..line.1].contains(from_right) || runs_left(text, line))
    {
        return None;
    }
    let rtl = runs_left(text, (start, end));
    let seen = Line::new(line);
    let from = at.clamp(start, end) - start;
    let now = seen.left_of(from);
    if ends {
        let to_anchor = if first == start {
            let other = seen.left_of(anchor.clamp(start, end) - start);
            (other > now) == key.right
        } else {
            (anchor > at) == (key.right != rtl)
        };
        return Some((if to_anchor { anchor } else { at }, None));
    }
    // The letters on the way to a place, and none when it is the other way.
    let way = |left: usize| {
        if key.right {
            left.checked_sub(now)
        } else {
            now.checked_sub(left)
        }
    };
    let next = |stops: &[(usize, usize)]| {
        stops
            .iter()
            .filter_map(|(stop, left)| Some((way(*left).filter(|n| *n > 0)?, *stop)))
            .min_by_key(|(way, stop)| (*way, stop.abs_diff(from)))
    };
    let found = if let Some(stop) = key.word {
        next(&seen.sides(line, stop, key.right)).or_else(|| {
            // After the last word there can be a dot.
            seen.open(line, stop, Some(from))
                .iter()
                .filter_map(|(stop, left)| Some((way(*left).filter(|n| *n > 0)?, *stop)))
                .max_by_key(|(way, stop)| (*way, std::cmp::Reverse(stop.abs_diff(from))))
        })
    } else {
        next(&seen.stops)
    };
    if let Some((_, stop)) = found {
        return Some((start + stop, left_down));
    }
    // On in the text, or back. The next line starts after the break, and the
    // one before ends there.
    let left_down = left_down.unwrap_or(rtl);
    let edge = match key.right != left_down {
        true if end < text.len() => end + 1,
        false if start > 0 => start - 1,
        _ => return Some((at.min(text.len()), Some(left_down))),
    };
    let (start, end) = line_at(text, edge);
    let line = &text[start..end];
    let other = Line::new(line);
    let stops = match key.word {
        Some(stop) => other.open(line, stop, None),
        None => other.stops,
    };
    // From the side where the key comes in, so that a part which runs the
    // other way is not passed over.
    let first = stops.iter().min_by_key(|(stop, left)| {
        let way = if key.right { *left } else { line.len() - left };
        (way, stop.abs_diff(edge - start))
    });
    first.map(|(stop, _)| (start + stop, Some(left_down)))
}

/// Microsoft documents this way of the arrows as Word's `wdCursorMovementVisual`,
/// "the next visually adjacent character":
/// <https://learn.microsoft.com/office/vba/api/word.wdcursormovement>. Home is
/// "the beginning of the current line":
/// <https://support.microsoft.com/office/95ef89dd-7142-4b50-afb2-f762f663ceb2>.
/// It gives no places for mixed lines: those below follow from the order in
/// which the Unicode Bidirectional Algorithm draws the letters.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_ends_where_it_is_read_to_the_end() {
        const END: i32 = 1;
        let mixed = "Port ميناء";
        let arabic = "ميناء 12";
        for (text, at) in [(mixed, 0), (mixed, 7), (arabic, 0), (arabic, arabic.len())] {
            assert_eq!(line_edge(text, at, HOME), Some(0), "{text} {at}");
            assert_eq!(line_edge(text, at, END), Some(text.len()), "{text} {at}");
        }
        // Cmd and an arrow on a Mac: to the side the arrow points to.
        assert_eq!(line_edge(mixed, 0, RIGHT), Some(mixed.len()));
        assert_eq!(line_edge(arabic, 0, LEFT), Some(arabic.len()));
        assert_eq!(line_edge(arabic, 9, RIGHT), Some(0));
        // Each line by itself, and none without Arabic letters but on a Mac.
        let mac = |at| cfg!(target_os = "macos").then_some(at);
        let lines = "Port\nميناء\n";
        assert_eq!(line_edge(lines, 2, END), mac(4));
        assert_eq!(line_edge(lines, 2, RIGHT), None);
        assert_eq!(line_edge(lines, 5, END), Some(lines.len() - 1));
        assert_eq!(line_edge(lines, lines.len(), HOME), mac(lines.len()));
        assert_eq!(line_edge("", 0, END), mac(0));
    }

    fn walk(text: &str, from: usize, right: bool, word: bool) -> Vec<usize> {
        let word = word.then_some(Words::Far);
        walk_on(text, from, right, word, &mut None)
    }

    fn walk_on(
        text: &str,
        from: usize,
        right: bool,
        word: Option<Words>,
        left_down: &mut Option<bool>,
    ) -> Vec<usize> {
        let mut at = from;
        let mut way = Vec::new();
        let keep = false;
        // It ends: each step is on the way to one side.
        while let Some((next, down)) = step(text, at, at, Step { right, word, keep }, *left_down) {
            *left_down = down;
            if next == at {
                break;
            }
            way.push(next);
            at = next;
            assert!(way.len() <= 2 * text.len(), "{text}: {way:?}");
        }
        way
    }

    #[test]
    fn an_arrow_goes_to_its_side() {
        // A letter is two bytes long.
        assert_eq!(walk("ميناء", 0, false, false), [2, 4, 6, 8, 10]);
        assert_eq!(walk("ميناء", 10, true, false), [8, 6, 4, 2, 0]);
        // A mark goes with its letter.
        assert_eq!(walk("مُنى", 0, false, false), [4, 6, 8]);
        // In a mixed line, over the word from one side to the other.
        let mixed = "Port ميناء";
        assert_eq!(
            walk(mixed, 0, true, false),
            [1, 2, 3, 4, 15, 13, 11, 9, 7, 5]
        );
        assert_eq!(
            walk(mixed, 5, false, false),
            [7, 9, 11, 13, 15, 4, 3, 2, 1, 0]
        );
        // A number is read from left to right.
        let number = "ميناء 12";
        assert_eq!(walk(number, 0, false, false), [2, 4, 6, 8, 10, 13, 12, 11]);
        assert_eq!(walk(number, 11, true, false), [12, 13, 10, 8, 6, 4, 2, 0]);
        // On to the next line, and back.
        let lines = "ميناء\nبحر";
        assert_eq!(walk(lines, 8, false, false), [10, 11, 13, 15, 17]);
        assert_eq!(walk(lines, 13, true, false), [11, 10, 8, 6, 4, 2, 0]);
        // And through a part at the end of the line that runs the other way.
        assert_eq!(
            walk("ميناء 12\nبحر", 14, true, false),
            [11, 12, 13, 10, 8, 6, 4, 2, 0]
        );
        let back = [5, 7, 9, 11, 13, 15, 4, 3, 2, 1, 0];
        assert_eq!(walk("Port ميناء\nPort بحر", 16, false, false), back);
        // From a line without Arabic letters too.
        assert_eq!(walk("Port ميناء\nPort", 16, false, false), back);
        // And at the start of the next line.
        assert_eq!(
            walk("بحر\n12 ميناء", 6, false, false),
            [8, 7, 10, 12, 14, 16, 18, 20]
        );
        // Through a blank line, more than one, and a line with only a number.
        assert_eq!(
            walk("ميناء\n\nبحر", 0, false, false),
            [2, 4, 6, 8, 10, 11, 12, 14, 16, 18]
        );
        assert_eq!(
            walk("ميناء\n\nبحر", 18, true, false),
            [16, 14, 12, 11, 10, 8, 6, 4, 2, 0]
        );
        assert_eq!(
            walk("بحر\n\n\nبر", 0, false, false),
            [2, 4, 6, 7, 8, 9, 11, 13]
        );
        assert_eq!(
            walk("بحر\n12\nبر", 0, false, false),
            [2, 4, 6, 9, 8, 7, 10, 12, 14]
        );
        assert_eq!(
            walk("بحر\n12\nبر", 14, true, false),
            [12, 10, 7, 8, 9, 6, 4, 2, 0]
        );
        // With Shift as well.
        let key = Step {
            right: true,
            word: None,
            keep: true,
        };
        let to = step("ميناء 12\nبحر", 14, 16, key, None);
        assert_eq!(to, Some((11, Some(true))));
    }

    /// One key gets from the first line to the last one, whatever way the lines
    /// run, and the other key gets back.
    #[test]
    fn an_arrow_gets_through_all_lines() {
        let lines = [
            "ميناء",
            "",
            "12",
            "ميناء 12",
            "12 بحر",
            "بحر Port",
            "...",
            "Port",
            "Port ميناء",
            "Port ميناء 12",
        ];
        let lines = || lines.iter();
        for (a, b, c) in
            lines().flat_map(|a| lines().flat_map(move |b| lines().map(move |c| (a, b, c))))
        {
            let text = format!("{a}\n{b}\n\n{c}");
            // Slint takes the steps where there is nothing to do here.
            if !text.contains(from_right) {
                continue;
            }
            let mut at = 0;
            let mut left_down = None;
            let left = runs_left(&text, (0, a.len()));
            let last = text.len() - c.len()..=text.len();
            for (right, goal) in [(!left, last), (left, 0..=a.len())] {
                let key = Step {
                    right,
                    word: None,
                    keep: true,
                };
                for _ in 0..=2 * text.len() {
                    if goal.contains(&at) {
                        break;
                    }
                    let to = step(&text, at, at, key, left_down);
                    (at, left_down) = to.unwrap_or_else(|| {
                        assert!(right, "{text}");
                        (at + 1, None)
                    });
                }
                assert!(goal.contains(&at), "{text} {right}");
            }
        }
    }

    /// From a line to one that is read the other way: over its letters and on to
    /// the next one, and all the way back with the other key.
    #[test]
    fn an_arrow_does_not_go_back_and_forth() {
        let text = "ميناء 12\nPort";
        let mut left_down = None;
        assert_eq!(
            walk_on(text, 0, false, None, &mut left_down),
            [2, 4, 6, 8, 10, 13, 12, 11, 18, 17, 16, 15, 14]
        );
        assert_eq!(
            walk_on(text, 14, true, None, &mut left_down),
            [15, 16, 17, 18, 11, 12, 13, 10, 8, 6, 4, 2, 0]
        );
        let text = "ميناء\nPort\nبحر";
        for stop in [Words::Far, Words::Start] {
            let mut left_down = None;
            assert_eq!(
                walk_on(text, 0, false, Some(stop), &mut left_down),
                [10, 15, 11, 16, 22]
            );
            assert_eq!(
                walk_on(text, 22, true, Some(stop), &mut left_down),
                [16, 11, 15, 10, 0]
            );
            // A number at the end of a line is not entered from below.
            let text = "ميناء 12\nبحر";
            let mut left_down = None;
            assert_eq!(
                walk_on(text, 0, false, Some(stop), &mut left_down),
                [10, 13, 14, 20]
            );
            assert_eq!(
                walk_on(text, 20, true, Some(stop), &mut left_down),
                [14, 13, 10, 0]
            );
        }
    }

    #[test]
    fn an_arrow_goes_over_words() {
        let number = "ميناء 12.";
        assert_eq!(walk(number, 0, false, true)[..1], [10]);
        // A number in an Arabic line is passed like a word.
        assert_eq!(walk("ميناء 12", 0, false, true), [10, 13]);
        assert_eq!(walk("ميناء 12", 13, true, true), [10, 0]);
        // From the middle of it, too.
        assert_eq!(walk("ميناء 12", 12, false, true), [11]);
        assert_eq!(walk("ميناء 12", 12, true, true), [13, 10, 0]);
        assert_eq!(walk("ميناء 1.5 بحر", 0, false, true), [10, 14, 21]);
        // The caret at the start is on the left of the number already.
        assert_eq!(walk("12 بحر", 0, false, true), [9]);
        assert_eq!(walk("بحر\n12\nبر", 0, false, true), [6, 9, 7, 10, 14]);
        assert_eq!(walk("بحر\n12\nبر", 14, true, true), [10, 7, 9, 6, 0]);
        // One beside Latin letters goes with them.
        let latin = "ميناء Port 12";
        assert_eq!(walk(latin, 0, false, true)[0], 10);
        assert_eq!(walk(latin, 11, true, true), [15, 18, 0]);
        assert_eq!(walk("abc ميناء xyz", 0, true, true), [3, 4, 18]);
        // But for one in Arabic digits.
        assert_eq!(walk("ميناء ١٢", 0, false, true), [10, 15]);
        assert_eq!(walk("ميناء Port ١٢", 0, false, true), [10, 11, 20]);
        assert_eq!(walk("ميناء بحر.", 0, false, true), [10, 17, 18]);
    }

    /// "The beginning of the next word or to just before the next punctuation
    /// mark, whichever comes first":
    /// <https://wordribbon.tips.net/T008336_Jumping_to_the_End_of_a_Word>.
    #[test]
    fn on_windows_an_arrow_stops_where_a_word_starts() {
        let (left, right) = (false, true);
        #[rustfmt::skip]
        let table: &[(&str, usize, bool, &[usize])] = &[
            // Without Arabic letters too: Slint stops at the end of a word.
            ("one two", 0, right, &[4, 7]),
            ("one two", 7, left, &[4, 0]),
            ("one two", 1, right, &[4, 7]),
            ("one, two...", 0, right, &[3, 5, 8, 11]),
            ("one, two...", 11, left, &[8, 5, 3, 0]),
            ("one\ntwo", 0, right, &[3, 4, 7]),
            ("", 0, right, &[]),
            ("ميناء بحر", 0, left, &[11, 17]),
            ("ميناء بحر", 17, right, &[11, 0]),
            ("ميناء بحر.", 0, left, &[11, 17, 18]),
            // Before a number: at the end of the word before it, as Slint
            // draws the caret at the first digit on the left of the number.
            ("ميناء 12", 0, left, &[10, 13]),
            ("ميناء 12", 13, right, &[10, 0]),
            ("ميناء ١٢", 0, left, &[10, 15]),
            ("ميناء 1.5 بحر", 0, left, &[10, 15, 21]),
            ("ميناء 1.5 بحر", 21, right, &[15, 10, 0]),
            ("تقرير 2026.", 0, left, &[10, 15, 16]),
            ("تقرير 2026.", 16, right, &[15, 10, 0]),
            ("12 بحر", 0, left, &[3, 9]),
            ("12 بحر", 9, right, &[3, 0]),
            ("بحر\n12\nبر", 0, left, &[6, 9, 7, 10, 14]),
            // A date, a time, an amount and a phone number are one word.
            ("موعد 12/05/2026 صباحا", 0, left, &[8, 20, 30]),
            ("موعد 12/05/2026 صباحا", 30, right, &[20, 8, 0]),
            ("الساعة 10:30", 0, left, &[12, 18]),
            ("المبلغ 1,250.50 ر.س", 0, left, &[12, 22, 27]),
            ("نسبة 50% فقط", 0, left, &[8, 13, 19]),
            ("هاتف 050-123-4567", 0, left, &[8, 21]),
            ("هاتف +966 50", 0, left, &[8, 13, 16]),
            // A word that runs the other way: beside it, as the line is read.
            ("Port ميناء", 0, right, &[15, 5]),
            ("Port ميناء", 5, left, &[15, 0]),
            ("ميناء Port 12", 0, left, &[18, 15, 11]),
            ("ميناء Port 12", 11, right, &[15, 18, 0]),
            ("ميناء one two بحر", 0, left, &[10, 14, 19, 25]),
            ("ميناء one two بحر", 25, right, &[19, 14, 10, 0]),
        ];
        for (text, from, right, way) in table {
            let steps = walk_on(text, *from, *right, Some(Words::Start), &mut None);
            assert_eq!(steps, *way, "{text} {from}");
        }
        // Slint goes by words itself on a Mac.
        let word = |stop| {
            let word = Some(stop);
            let key = Step {
                right,
                word,
                keep: true,
            };
            step("one two", 0, 0, key, None).map(|(at, _)| at)
        };
        assert_eq!((word(Words::Start), word(Words::Far)), (Some(4), None));
    }

    /// Each press, to where the text ends or the line has nothing further on
    /// that side.
    #[test]
    fn by_words_the_caret_is_drawn_on_the_side_of_the_arrow() {
        for text in [
            "تقرير 2026",
            "تقرير 2026.",
            "تقرير (2026)",
            "ميناء ١٢",
            "الساعة 10:30",
            "موعد 12/05/2026 صباحا",
            "موعد 12-05-2026",
            "المبلغ 1,250.50 ر.س",
            "نسبة 50%",
            "نسبة 50% فقط",
            "50% خصم",
            "$50 سعر",
            "هاتف +966 50 123 4567",
            "هاتف 050-123-4567 مكتب",
            "2026 تقرير",
            "رقم 12 و 13",
            "رقم:12",
            "ميناء Port",
            "ميناء Port 12",
            "ميناء Port ١٢",
            "ميناء one two بحر",
            "Port ميناء 12",
        ] {
            let drawn = Line::new(text);
            for stop in [Words::Start, Words::Far] {
                for (from, right) in [(0, !drawn.rtl), (text.len(), drawn.rtl)] {
                    let way = walk_on(text, from, right, Some(stop), &mut None);
                    assert!(!way.is_empty(), "{text}");
                    let mut at = from;
                    for to in way {
                        let (was, now) = (drawn.left_of(at), drawn.left_of(to));
                        let moved = if right { now > was } else { now < was };
                        assert!(moved, "{text}: {at} to {to}, {stop:?}");
                        at = to;
                    }
                }
            }
        }
    }

    #[test]
    fn a_word_is_deleted_to_where_the_arrows_stop() {
        let all = |text: &str, on: bool| {
            let mut at = if on { 0 } else { text.len() };
            let mut way = vec![];
            while let Some(to) = start_beside(text, at, on) {
                way.push(to);
                at = to;
            }
            way
        };
        for (text, on, back) in [
            ("one, two", vec![3, 5, 8], vec![5, 3, 0]),
            ("one\ntwo", vec![3, 4, 7], vec![4, 3, 0]),
            ("ميناء بحر", vec![11, 17], vec![11, 0]),
            ("موعد 12/05/2026", vec![9, 19], vec![9, 0]),
            ("", vec![], vec![]),
        ] {
            assert_eq!((all(text, true), all(text, false)), (on, back), "{text}");
        }
        let here = cfg!(not(target_vendor = "apple")).then_some(4);
        assert_eq!(word_beside("one two", 0, true), here);
    }

    #[test]
    fn an_arrow_ends_a_selection_on_its_side() {
        let end = |text, at, anchor, right| {
            let key = Step {
                right,
                word: None,
                keep: false,
            };
            step(text, at, anchor, key, None).map(|(at, _)| at)
        };
        for (at, anchor) in [(4, 8), (8, 4)] {
            assert_eq!(end("ميناء", at, anchor, false), Some(8));
            assert_eq!(end("ميناء", at, anchor, true), Some(4));
        }
        let lines = "Port\nميناء";
        assert_eq!(end(lines, 2, 7, true), Some(7));
        assert_eq!(end(lines, 2, 7, false), Some(2));
        // With Shift it grows.
        let key = Step {
            right: false,
            word: None,
            keep: true,
        };
        assert_eq!(step("ميناء", 4, 0, key, None), Some((6, None)));
        // Slint does the rest.
        assert_eq!(end(lines, 2, 2, true), None);
        assert_eq!(end("", 0, 0, true), None);
        // Not in the text, or not between two letters.
        assert_eq!(end("ميناء", 99, 99, true), Some(8));
        assert_eq!(end("ميناء", 3, 3, false), Some(4));
    }
}
