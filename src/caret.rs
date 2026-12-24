// SPDX-License-Identifier: MPL-2.0
//! Where the keys bring the caret in Arabic, English and mixed text, with the
//! same rules in every app. Behind the `caret` feature; no Slint.
//!
//! - The left and the right arrow go to the side they point to, letter by
//!   letter as the text is drawn. At the side of a row they go to the next row
//!   or the one before, and one key gets through all rows, whatever way these
//!   are read; the other key goes all the way back.
//! - With Ctrl they go to where the next word or punctuation mark starts, and
//!   back to where one starts. On a Mac, with Option, they go to the far side of
//!   the word. A number in an Arabic row is passed like a word.
//! - Home and End go to where the row starts and ends for who reads it: Home
//!   to the right in an Arabic row.
//! - In text that an app draws itself, the place at the outer side of a row is
//!   the row's start or end. So what is typed goes on there, and Backspace and
//!   Delete take the letter that a reader expects, also beside a number in an
//!   Arabic row. A text field cannot do this: Slint draws its caret from the
//!   place in the text.
//!
//! There are two ways to use them. Text that an app draws itself knows its
//! rows: the app lends them through [`Rows`]. A text field knows only its text:
//! [`Way`] is behind the kit's `Field` (not in one for a password), and [`install_caret!`](crate::install_caret)
//! connects the two.
mod field;
mod rows;

pub use field::{Way, line_edge, word_beside};
pub use rows::{Rows, Spot, outer, row_edge, spot, step, step_word, toward};

/// Connect the keys of the kit's `Field`s in a window to the rules here.
///
/// `install_settings!` and `install_help!` do it for the window of the app and
/// for their own, so only an app with more windows, or with neither of the two,
/// calls it: once for each window. The app's `.slint` exports `CaretKeys`.
///
/// ```ignore
/// maktab_kit::install_caret! { ui: ui, types: crate }
/// ```
#[macro_export]
macro_rules! install_caret {
    (ui: $ui:expr, types: $types:path $(,)?) => {{
        #[allow(unused_imports)]
        use slint::ComponentHandle as _;
        use $types as caret_types;
        let keys = $ui.global::<caret_types::CaretKeys>();
        keys.on_line_edge(|text, at, key| {
            let to = $crate::caret::line_edge(&text, usize::try_from(at).unwrap_or(0), key);
            to.and_then(|to| i32::try_from(to).ok()).unwrap_or(-1)
        });
        let way = $crate::caret::Way::default();
        keys.on_step(move |text, at, anchor, right, word, keep| {
            let [at, anchor] = [at, anchor].map(|at| usize::try_from(at).unwrap_or(0));
            let to = way.step(&text, at, anchor, right, word, keep);
            to.and_then(|to| i32::try_from(to).ok()).unwrap_or(-1)
        });
        keys.on_word_beside(|text, at, on| {
            let to = $crate::caret::word_beside(&text, usize::try_from(at).unwrap_or(0), on);
            to.and_then(|to| i32::try_from(to).ok()).unwrap_or(-1)
        });
    }};
}
