// SPDX-License-Identifier: MPL-2.0
//! The command field's filter. Commands always come from the app; the kit
//! only narrows them down to what the user typed.
use slint::{Model, ModelRc, SharedString, VecModel};

/// Whether `query` matches any of `texts`: case-insensitive, ignoring spaces
/// around the query. Arabic, English and shortcut text all count, so
/// "حفظ", "save" and "ctrl+s" all find Save.
pub fn matches<S: AsRef<str>>(query: &str, texts: &[S]) -> bool {
    let query = query.trim().to_lowercase();
    query.is_empty()
        || texts
            .iter()
            .any(|t| t.as_ref().to_lowercase().contains(&query))
}

/// The items of `items` whose texts match `query`, in their original order.
///
/// `texts` returns an item's Arabic name, English name and shortcut text.
/// Wire it to the title bar's `filter` callback:
///
/// ```ignore
/// ui.on_filter_commands(|items, query| {
///     maktab_kit::commands::filter(&items, &query, |c: &PaletteItem| {
///         [c.ar.clone(), c.en.clone(), c.keys.clone()]
///     })
/// });
/// ```
pub fn filter<T, const N: usize>(
    items: &ModelRc<T>,
    query: &str,
    texts: impl Fn(&T) -> [SharedString; N],
) -> ModelRc<T>
where
    T: Clone + 'static,
{
    let kept: Vec<T> = items
        .iter()
        .filter(|item| matches(query, &texts(item)))
        .collect();
    ModelRc::new(VecModel::from(kept))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_matches_either_language_and_shortcut() {
        assert!(matches("", &["حفظ", "Save"]));
        assert!(matches("   ", &["حفظ", "Save"]));
        assert!(matches("  save ", &["حفظ", "Save as"]));
        assert!(matches("SAVE", &["حفظ", "save"]));
        assert!(matches("حفظ", &["حفظ باسم", "Save"]));
        assert!(matches("ctrl+s", &["", "", "Ctrl+S"]));
        assert!(!matches("cylinder", &["حفظ", "Save", "Ctrl+S"]));
        assert!(!matches("x", &[] as &[&str]));
    }

    #[test]
    fn filter_keeps_order_and_only_matches() {
        let items = ModelRc::new(VecModel::from(vec![
            ("تراجع", "Undo", "Ctrl+Z"),
            ("إضافة صفحة", "Add page", ""),
            ("إعادة", "Redo", "Ctrl+Y"),
        ]));
        let run = |q: &str| {
            let got = filter(&items, q, |(ar, en, keys)| {
                [(*ar).into(), (*en).into(), (*keys).into()]
            });
            got.iter().map(|(_, en, _)| en).collect::<Vec<_>>()
        };
        assert_eq!(run(""), ["Undo", "Add page", "Redo"]);
        assert_eq!(run("صفحة"), ["Add page"]);
        assert_eq!(run("ctrl+"), ["Undo", "Redo"]);
        assert_eq!(run("DO"), ["Undo", "Redo"]);
        assert!(run("zoom").is_empty());
    }
}
