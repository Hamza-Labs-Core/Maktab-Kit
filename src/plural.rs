// SPDX-License-Identifier: MPL-2.0
//! Shared Arabic 6-form plural helper (CLDR Arabic rules).
//!
//! Arabic distinguishes six grammatical count categories:
//! - `Zero`: `n == 0`
//! - `One`: `n == 1`
//! - `Two`: `n == 2`
//! - `Few`: `n % 100` in `3..=10` (3–10, 103–110, 203–210, …)
//! - `Many`: `n % 100` in `11..=99` (11–99, 111–199, …)
//! - `Other`: `n >= 100` and `n % 100` in `0..=2` (100, 101, 102, 200, 1000, …)

/// The six CLDR Arabic plural categories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArabicPlural {
    /// Zero (`0`).
    Zero,
    /// Singular (`1`).
    One,
    /// Dual (`2`).
    Two,
    /// Few (`3..=10`, `103..=110`, …).
    Few,
    /// Many (`11..=99`, `111..=199`, …).
    Many,
    /// Other (`100..=102`, `200..=202`, `1000`, …).
    Other,
}

/// Returns the CLDR Arabic plural category for `n`.
pub const fn category(n: u64) -> ArabicPlural {
    match n {
        0 => ArabicPlural::Zero,
        1 => ArabicPlural::One,
        2 => ArabicPlural::Two,
        _ => match n % 100 {
            3..=10 => ArabicPlural::Few,
            11..=99 => ArabicPlural::Many,
            _ => ArabicPlural::Other,
        },
    }
}

/// Six Arabic templates for a counted phrase: zero, one, two, few (3–10),
/// many (11–99), and other (100+).
///
/// Any `{n}` placeholder in the selected template is replaced with ASCII
/// digits (`0`–`9`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArabicForms<'a> {
    pub zero: &'a str,
    pub one: &'a str,
    pub two: &'a str,
    pub few: &'a str,
    pub many: &'a str,
    pub other: &'a str,
}

impl<'a> ArabicForms<'a> {
    /// Selects the raw template for `n` without allocating.
    pub const fn select(&self, n: u64) -> &'a str {
        match category(n) {
            ArabicPlural::Zero => self.zero,
            ArabicPlural::One => self.one,
            ArabicPlural::Two => self.two,
            ArabicPlural::Few => self.few,
            ArabicPlural::Many => self.many,
            ArabicPlural::Other => self.other,
        }
    }

    /// Formats `n` using the matching Arabic plural template, replacing any
    /// `{n}` placeholder with Western ASCII digits (`0`–`9`).
    pub fn format(&self, n: u64) -> String {
        let template = self.select(n);
        if template.contains("{n}") {
            template.replace("{n}", &n.to_string())
        } else {
            template.to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cldr_arabic_categories_cover_all_six_forms_and_boundaries() {
        let expected = [
            (0, ArabicPlural::Zero),
            (1, ArabicPlural::One),
            (2, ArabicPlural::Two),
            (3, ArabicPlural::Few),
            (10, ArabicPlural::Few),
            (11, ArabicPlural::Many),
            (99, ArabicPlural::Many),
            (100, ArabicPlural::Other),
            (101, ArabicPlural::Other),
            (102, ArabicPlural::Other),
            (103, ArabicPlural::Few),
            (110, ArabicPlural::Few),
            (111, ArabicPlural::Many),
            (199, ArabicPlural::Many),
            (200, ArabicPlural::Other),
            (1000, ArabicPlural::Other),
        ];
        for (n, cat) in expected {
            assert_eq!(category(n), cat, "n={n}");
        }
    }

    #[test]
    fn arabic_forms_format_uses_ascii_digits_and_all_six_forms() {
        let days = ArabicForms {
            zero: "لا توجد أيام",
            one: "يوم واحد",
            two: "يومان",
            few: "{n} أيام",
            many: "{n} يومًا",
            other: "{n} يوم",
        };
        assert_eq!(days.format(0), "لا توجد أيام");
        assert_eq!(days.format(1), "يوم واحد");
        assert_eq!(days.format(2), "يومان");
        assert_eq!(days.format(3), "3 أيام");
        assert_eq!(days.format(11), "11 يومًا");
        assert_eq!(days.format(100), "100 يوم");
        assert_eq!(days.format(101), "101 يوم");
        assert_eq!(days.format(105), "105 أيام");
        assert_eq!(days.format(111), "111 يومًا");
    }
}
