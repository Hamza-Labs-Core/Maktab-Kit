// SPDX-License-Identifier: MPL-2.0
//! A file name in a sentence.

/// The most letters of a name that [`short`] leaves.
const MOST: usize = 44;
/// How many of them stand at the end: the ending, and what tells two versions
/// of a file apart.
const END: usize = 16;

/// The name in one line, and a long one shortened in the middle, so that its
/// start and its ending stay. [`install_unsaved!`](crate::install_unsaved)
/// connects it to the kit's sentences about a file.
///
/// Marks that change the direction of the text around them are left out: a
/// name with one could turn the rest of the sentence.
pub fn short(name: &str) -> String {
    let letters: Vec<char> = name
        .chars()
        .filter(|c| !turns(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if letters.len() <= MOST {
        return letters.into_iter().collect();
    }
    // Both cuts move back to the start of a letter with its marks.
    let whole = |mut at: usize| {
        while at > 0 && joins(&letters, at) {
            at -= 1;
        }
        at
    };
    let (first, last) = (whole(MOST - END - 1), whole(letters.len() - END));
    let mut found: String = letters[..first].iter().collect();
    found.push('…');
    found.extend(&letters[last..]);
    found
}

/// Connect the question about unsaved changes (`UnsavedDialog`) of a window:
/// its long file names are shortened in the middle. Call it once for each
/// window that has the question. The app's `.slint` exports `FileNames`.
///
/// ```ignore
/// maktab_kit::install_unsaved! { ui: ui, types: crate }
/// ```
#[macro_export]
macro_rules! install_unsaved {
    (ui: $ui:expr, types: $types:path $(,)?) => {{
        #[allow(unused_imports)]
        use slint::ComponentHandle as _;
        use $types as unsaved_types;
        $ui.global::<unsaved_types::FileNames>()
            .on_short(|name| $crate::names::short(&name).into());
    }};
}

/// Embeddings, overrides, isolates and the marks for one direction.
fn turns(c: char) -> bool {
    matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// What stands here belongs to the letter before it.
fn joins(letters: &[char], at: usize) -> bool {
    letters[at - 1] == '\u{200d}'
        || matches!(letters[at],
            '\u{300}'..='\u{36f}' | '\u{610}'..='\u{61a}' | '\u{64b}'..='\u{65f}' | '\u{670}'
            | '\u{6d6}'..='\u{6dc}' | '\u{6df}'..='\u{6e4}' | '\u{200d}' | '\u{20d0}'..='\u{20ff}'
            | '\u{fe00}'..='\u{fe0f}' | '\u{1f3fb}'..='\u{1f3ff}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_name_keeps_its_start_and_its_ending() {
        assert_eq!(short("تقرير المبيعات.drawio"), "تقرير المبيعات.drawio");
        let long = "Network of the northern offices, second draft after the review, v12.drawio";
        let found = short(long);
        assert_eq!(found, "Network of the northern off…view, v12.drawio");
        assert_eq!(found.chars().count(), MOST);
        let exact = "x".repeat(MOST);
        assert_eq!(short(&exact), exact);
    }

    #[test]
    fn a_letter_keeps_its_marks() {
        // Every letter has a mark, so half of all places are inside one.
        for extra in 0..2 {
            let name = "a".repeat(extra) + &"ب\u{64e}".repeat(60);
            let found = short(&name);
            let (start, end) = found.split_once('…').unwrap();
            assert!(end.starts_with('ب'), "{found:?}");
            assert!(start.ends_with('\u{64e}'), "{found:?}");
        }
        let marks = "\u{301}".repeat(100);
        assert!(short(&marks).ends_with('\u{301}'));
    }

    #[test]
    fn a_name_cannot_turn_the_sentence() {
        assert_eq!(short("a\u{202e}b\u{2069}c\nd"), "abc d");
    }
}
