// SPDX-License-Identifier: MPL-2.0
//! Search over all pages of a guide.
use super::{Block, Page, is_mark, plain};

/// The words around a find are about this long.
const AROUND: usize = 90;

/// A place in the guide that has every word asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    /// The page's place in `Guide::pages`.
    pub page: usize,
    /// The heading above it; empty before the first one.
    pub anchor: String,
    /// The words of that heading, or the page's title.
    pub heading: String,
    /// The words around the find.
    pub text: String,
}

/// A page, up to its first heading, or one heading and what is under it.
#[derive(Clone, Debug)]
pub(super) struct Entry {
    page: usize,
    anchor: String,
    heading: String,
    text: String,
    folded_heading: String,
    folded_text: String,
}

impl Entry {
    fn new(page: usize, anchor: &str, heading: &str) -> Self {
        Self {
            page,
            anchor: anchor.to_owned(),
            heading: heading.to_owned(),
            text: String::new(),
            folded_heading: fold(heading),
            folded_text: String::new(),
        }
    }
}

/// Words the way they are compared: small letters, without Arabic vowel marks
/// and tatweel, one form for the alefs, for ya and alef maqsura, and for ta
/// marbuta and ha, and Arabic digits as 0 to 9.
pub fn fold(text: &str) -> String {
    text.chars().filter_map(fold_char).flatten().collect()
}

fn fold_char(c: char) -> Option<std::char::ToLowercase> {
    if is_mark(c) || matches!(c, '\u{640}' | '\u{200c}'..='\u{200f}' | '\u{2066}'..='\u{2069}') {
        return None;
    }
    let c = match c {
        'أ' | 'إ' | 'آ' | 'ٱ' => 'ا',
        'ى' | 'ئ' | 'ی' => 'ي',
        'ؤ' => 'و',
        'ة' => 'ه',
        'ک' => 'ك',
        '\u{660}'..='\u{669}' => char::from(b'0' + (c as u32 - 0x660) as u8),
        '\u{6f0}'..='\u{6f9}' => char::from(b'0' + (c as u32 - 0x6f0) as u8),
        '\u{a0}' => ' ',
        c => c,
    };
    Some(c.to_lowercase())
}

pub(super) fn index(pages: &[Page]) -> Vec<Entry> {
    let mut entries: Vec<Entry> = Vec::new();
    for (number, page) in pages.iter().enumerate() {
        entries.push(Entry::new(number, "", &page.title));
        for block in &page.blocks {
            let words = match block {
                Block::Heading { spans, anchor, .. } => {
                    entries.push(Entry::new(number, anchor, &plain(spans)));
                    continue;
                }
                Block::Paragraph(spans) | Block::Item { spans, .. } => plain(spans),
                Block::Picture { alt, .. } => alt.clone(),
                Block::Table { head, rows } => std::iter::once(head)
                    .chain(rows)
                    .map(|row| row.iter().map(|c| plain(c)).collect::<Vec<_>>().join(" · "))
                    .collect::<Vec<_>>()
                    .join(". "),
            };
            let entry = entries.last_mut().expect("the page's own entry");
            if !entry.text.is_empty() {
                entry.text.push(' ');
            }
            entry.text.push_str(&words);
        }
    }
    for entry in &mut entries {
        entry.folded_text = fold(&entry.text);
    }
    entries
}

pub(super) fn search(index: &[Entry], query: &str) -> Vec<Hit> {
    let folded = fold(query);
    let words: Vec<&str> = folded.split_whitespace().collect();
    if words.is_empty() {
        return Vec::new();
    }
    let mut hits: Vec<(usize, Hit)> = Vec::new();
    for entry in index {
        let in_heading = |word: &&str| entry.folded_heading.contains(*word);
        if !words
            .iter()
            .all(|word| in_heading(word) || entry.folded_text.contains(word))
        {
            continue;
        }
        let headed = words.iter().filter(|word| in_heading(word)).count();
        let title = entry.anchor.is_empty();
        // The words in a title come first, then in a heading, then in the text.
        let rank = (words.len() - headed) * 2 + usize::from(!title);
        hits.push((
            rank,
            Hit {
                page: entry.page,
                anchor: entry.anchor.clone(),
                heading: entry.heading.clone(),
                text: around(&entry.text, &words),
            },
        ));
    }
    // Stable: the same rank stays in the guide's order.
    hits.sort_by_key(|(rank, _)| *rank);
    hits.into_iter().map(|(_, hit)| hit).collect()
}

/// The part of `text` around the first word found, cut between words.
fn around(text: &str, words: &[&str]) -> String {
    // Folding can drop a character or make two, so note where each came from.
    let mut folded = String::new();
    let mut from = Vec::new();
    for (at, c) in text.char_indices() {
        for small in fold_char(c).into_iter().flatten() {
            from.extend(std::iter::repeat_n(at, small.len_utf8()));
            folded.push(small);
        }
    }
    let find = words
        .iter()
        .filter_map(|word| folded.find(word))
        .min()
        .map_or(0, |at| from[at]);
    let back = text[..find]
        .char_indices()
        .rev()
        .take(AROUND / 3)
        .last()
        .map_or(find, |(at, _)| at);
    let start = if back == 0 {
        0
    } else {
        text[back..find]
            .find(' ')
            .map_or(find, |space| back + space + 1)
    };
    let mut end = text.len();
    if let Some((at, _)) = text[start..].char_indices().nth(AROUND) {
        let cut = &text[start..start + at];
        end = start + cut.rfind(' ').unwrap_or(at);
    }
    let mut part = String::new();
    if start > 0 {
        part.push('…');
    }
    part.push_str(&text[start..end]);
    if end < text.len() {
        part.truncate(part.trim_end_matches([' ', '·']).len());
        part.push('…');
    }
    part
}
