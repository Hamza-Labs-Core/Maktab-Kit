// SPDX-License-Identifier: MPL-2.0
//! An app's user guide: a small part of Markdown, read into blocks, and a
//! search over all pages that finds Arabic however it is typed.
//!
//! The guide is `docs/guide/{en,ar}/NN-slug.md` in the app's repository, the
//! same pages in both languages. [`embed`] checks and embeds it when the app
//! is built; [`Guide`] reads it in the app; the websites are made from the
//! same files. The part of Markdown it takes:
//!
//! - `# Title` first, then `##` and `###` headings, paragraphs, `-` and `1.`
//!   lists, simple tables, and `![alt](images/name.png)` on a line of its own;
//! - in a line of text `**bold**`, `` `code` `` for what is typed,
//!   `[text](NN-slug.md#heading)` and `<kbd>Ctrl+F</kbd>`.
//!
//! Everything else is a mistake that stops the build, so a page never shows
//! differently in the app and on the website. No dependencies, no Slint.
use std::borrow::Cow;

mod embed;
mod search;
pub use embed::{Checked, check, embed};
pub use search::{Hit, fold};

/// A language the guide is written in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lang {
    En,
    Ar,
}

impl Lang {
    pub const ALL: [Self; 2] = [Self::En, Self::Ar];

    /// Its folder and the part of a picture's name: `en` or `ar`.
    pub fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Ar => "ar",
        }
    }
}

/// One picture file, as embedded.
#[derive(Clone, Copy, Debug)]
pub struct Picture {
    /// `name` of `images/name.png`.
    pub name: &'static str,
    pub lang: Lang,
    pub dark: bool,
    /// The PNG file, drawn at twice its size on screen.
    pub png: &'static [u8],
}

/// The guide as [`embed`] put it into the app.
#[derive(Clone, Copy, Debug)]
pub struct Source {
    /// `(file name without .md, text)`, in order, for each language.
    pub en: &'static [(&'static str, &'static str)],
    pub ar: &'static [(&'static str, &'static str)],
    pub pictures: &'static [Picture],
}

/// A piece of a line of text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Span {
    Text(String),
    Bold(String),
    /// Something the user types or a file shows.
    Code(String),
    /// Keys to press, as written: `Ctrl+Shift+S`.
    Keys(String),
    Link {
        text: String,
        /// The page's file name without `.md`.
        page: String,
        /// The heading's anchor; empty for the top of the page.
        anchor: String,
    },
}

/// A part of a page, from top to bottom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    Heading {
        /// 2 or 3.
        level: u8,
        spans: Vec<Span>,
        anchor: String,
    },
    Paragraph(Vec<Span>),
    /// A line of a list; `number` in a numbered one.
    Item {
        number: Option<u32>,
        spans: Vec<Span>,
    },
    Table {
        head: Vec<Vec<Span>>,
        rows: Vec<Vec<Vec<Span>>>,
    },
    Picture {
        alt: String,
        name: String,
    },
}

/// One page of the guide.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    /// The file name without `.md`, e.g. `02-open-and-save`.
    pub file: String,
    pub title: String,
    pub blocks: Vec<Block>,
}

impl Page {
    /// The page's name in a web address: the file name without its number.
    pub fn slug(&self) -> &str {
        slug(&self.file)
    }
}

/// `open-and-save` of `02-open-and-save`.
pub fn slug(file: &str) -> &str {
    let rest = file.trim_start_matches(|c: char| c.is_ascii_digit());
    match rest.strip_prefix('-') {
        Some(slug) if rest.len() < file.len() => slug,
        _ => file,
    }
}

/// The address of a page on the app's website:
/// `https://<app>.hamzalabs.dev/guide/<slug>`, `/ar/guide/<slug>` in Arabic.
pub fn online(site: &str, lang: Lang, file: &str, anchor: &str) -> String {
    let site = site.trim_end_matches('/');
    let lang = if lang == Lang::Ar { "/ar" } else { "" };
    let mut address = format!("{site}{lang}/guide/{}", slug(file));
    if !anchor.is_empty() {
        address.push('#');
        for byte in anchor.bytes() {
            if byte.is_ascii_alphanumeric() || b"-_".contains(&byte) {
                address.push(byte.into());
            } else {
                address.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    address
}

/// The keys as the user's keyboard names them: on a Mac `Ctrl+Shift+S` is
/// `⌘⇧S`. Elsewhere they stay as written.
pub fn keys(written: &str, mac: bool) -> Cow<'_, str> {
    if !mac {
        return Cow::Borrowed(written);
    }
    // `Ctrl++` presses the plus key itself.
    let (parts, last) = match written.strip_suffix("++") {
        Some(before) => (before, Some("+")),
        None => (written, None),
    };
    parts
        .split('+')
        .chain(last)
        .map(|key| match key.trim() {
            "Ctrl" => "⌘",
            "Shift" => "⇧",
            "Alt" => "⌥",
            "Enter" => "Return",
            key => key,
        })
        .collect::<String>()
        .into()
}

/// The words of `spans` without their looks.
pub fn plain(spans: &[Span]) -> String {
    spans
        .iter()
        .map(|span| match span {
            Span::Text(text)
            | Span::Bold(text)
            | Span::Code(text)
            | Span::Keys(text)
            | Span::Link { text, .. } => text.as_str(),
        })
        .collect()
}

/// A guide that can be shown: every page read, in one language.
#[derive(Clone, Debug)]
pub struct Guide {
    pub lang: Lang,
    pub pages: Vec<Page>,
    pictures: &'static [Picture],
    index: Vec<search::Entry>,
}

impl Guide {
    /// Read the embedded guide. The build has checked every page, so one that
    /// does not read here is left out rather than stopping the app.
    pub fn new(source: &Source, lang: Lang) -> Self {
        let texts = match lang {
            Lang::En => source.en,
            Lang::Ar => source.ar,
        };
        let pages: Vec<Page> = texts
            .iter()
            .filter_map(|(file, text)| parse(file, text).ok())
            .collect();
        Self {
            lang,
            index: search::index(&pages),
            pages,
            pictures: source.pictures,
        }
    }

    pub fn page(&self, file: &str) -> Option<usize> {
        self.pages.iter().position(|page| page.file == file)
    }

    /// The picture for this language and theme.
    pub fn picture(&self, name: &str, dark: bool) -> Option<&'static Picture> {
        self.pictures
            .iter()
            .find(|p| p.name == name && p.lang == self.lang && p.dark == dark)
    }

    /// The places that have every word of `query`, best first.
    pub fn search(&self, query: &str) -> Vec<Hit> {
        search::search(&self.index, query)
    }
}

/// A mistake in a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mistake {
    pub line: usize,
    pub what: String,
}

/// Read one page. `file` is its name without `.md`.
pub fn parse(file: &str, text: &str) -> Result<Page, Vec<Mistake>> {
    let mut reader = Reader::default();
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let mut title = None;
    let mut at = 0;
    while at < lines.len() {
        let line = lines[at];
        reader.line = at + 1;
        at += 1;
        if line.is_empty() {
            reader.close();
            continue;
        }
        let words = line.trim_start();
        if words.len() < line.len() {
            // Only the rest of a list line may be moved in.
            if reader.in_item && starts_block(words).is_none() {
                reader.open.push(' ');
                reader.open.push_str(words);
            } else {
                reader.mistake("a line that starts with spaces (lists have one level)");
            }
            continue;
        }
        if let Some(hashes) = heading(line) {
            reader.close();
            let words = line[hashes..].trim();
            match hashes {
                1 if title.is_none() && reader.blocks.is_empty() => {
                    title = Some(plain(&reader.spans(words)));
                }
                1 => reader.mistake("a second `# title`"),
                2 | 3 => {
                    let spans = reader.spans(words);
                    if words.is_empty() {
                        reader.mistake("an empty heading");
                    }
                    if spans.iter().any(|s| matches!(s, Span::Link { .. })) {
                        reader.mistake("a link in a heading");
                    }
                    let anchor = reader.anchor(&plain(&spans));
                    reader.blocks.push(Block::Heading {
                        level: hashes as u8,
                        spans,
                        anchor,
                    });
                }
                _ => reader.mistake("a heading below `###`"),
            }
            continue;
        }
        if title.is_none() && reader.blocks.is_empty() && reader.open.is_empty() {
            reader.mistake("the first line must be `# Title`");
            title = Some(String::new());
        }
        if let Some((number, words)) = item(line) {
            reader.close();
            reader.in_item = true;
            reader.number = number;
            reader.open_line = reader.line;
            reader.open.push_str(words);
        } else if line.starts_with('|') {
            reader.close();
            let first = at - 1;
            while at < lines.len() && lines[at].starts_with('|') {
                at += 1;
            }
            reader.table(first, &lines[first..at]);
        } else if line.starts_with("![") {
            reader.close();
            reader.picture(line);
        } else if let Some(what) = starts_block(line) {
            reader.close();
            reader.mistake(what);
        } else {
            if reader.open.is_empty() {
                reader.open_line = reader.line;
            } else {
                reader.open.push(' ');
            }
            reader.open.push_str(line);
        }
    }
    reader.close();
    let title = title.unwrap_or_default();
    if title.is_empty() && reader.mistakes.is_empty() {
        reader.line = 1;
        reader.mistake("the page has no `# Title`");
    }
    if reader.mistakes.is_empty() {
        Ok(Page {
            file: file.to_owned(),
            title,
            blocks: reader.blocks,
        })
    } else {
        Err(reader.mistakes)
    }
}

/// The number of `#` of a heading.
fn heading(line: &str) -> Option<usize> {
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    let rest = &line[hashes..];
    ((1..=6).contains(&hashes) && (rest.is_empty() || rest.starts_with(' '))).then_some(hashes)
}

/// The number and the words of a list line.
fn item(line: &str) -> Option<(Option<u32>, &str)> {
    if let Some(words) = line.strip_prefix("- ") {
        return Some((None, words.trim_start()));
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    let words = line[digits..].strip_prefix(". ")?;
    Some((Some(line[..digits].parse().ok()?), words.trim_start()))
}

/// A line that starts something Markdown has and the guide does not.
fn starts_block(line: &str) -> Option<&'static str> {
    let only = |c: char| {
        line.chars().all(|x| x == c || x == ' ') && line.chars().filter(|x| *x == c).count() >= 3
    };
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if line.starts_with("```") || line.starts_with("~~~") {
        Some("a code block; write `code` in a line")
    } else if line.starts_with('>') {
        Some("a quotation")
    } else if only('-') || only('*') || only('_') || only('=') || line == "--" || line == "-" {
        Some("a rule or an underlined heading")
    } else if line.starts_with("* ") || line.starts_with("+ ") {
        Some("a list with `*` or `+`; use `-`")
    } else if digits > 0 && line[digits..].starts_with(") ") {
        Some("a list with `1)`; use `1.`")
    } else if item(line).is_some() {
        Some("a list in a list")
    } else if line.starts_with('[') && line.contains("]: ") {
        Some("a link definition; write the page in the link")
    } else {
        None
    }
}

#[derive(Default)]
struct Reader {
    blocks: Vec<Block>,
    mistakes: Vec<Mistake>,
    anchors: Vec<String>,
    line: usize,
    /// The paragraph or list line being read, and where it started.
    open: String,
    open_line: usize,
    in_item: bool,
    number: Option<u32>,
}

impl Reader {
    fn mistake(&mut self, what: impl Into<String>) {
        self.mistakes.push(Mistake {
            line: self.line,
            what: what.into(),
        });
    }

    /// End the paragraph or list line.
    fn close(&mut self) {
        let in_item = std::mem::take(&mut self.in_item);
        let number = self.number.take();
        let text = std::mem::take(&mut self.open);
        if text.is_empty() {
            if in_item {
                self.mistake("an empty list line");
            }
            return;
        }
        let line = std::mem::replace(&mut self.line, self.open_line);
        let spans = self.spans(&text);
        self.line = line;
        self.blocks.push(if in_item {
            Block::Item { number, spans }
        } else {
            Block::Paragraph(spans)
        });
    }

    fn picture(&mut self, line: &str) {
        let parts = line
            .strip_prefix("![")
            .and_then(|rest| rest.strip_suffix(')'))
            .and_then(|rest| rest.split_once("]("));
        let name = parts.and_then(|(_, path)| path.strip_prefix("images/")?.strip_suffix(".png"));
        match (parts, name) {
            (Some((alt, _)), Some(name)) if is_name(name) => {
                if alt.trim().is_empty() {
                    self.mistake("a picture without a description");
                }
                self.blocks.push(Block::Picture {
                    alt: alt.to_owned(),
                    name: name.to_owned(),
                });
            }
            _ => self.mistake("a picture must be `![what it shows](images/name.png)` alone"),
        }
    }

    fn table(&mut self, first: usize, lines: &[&str]) {
        let mut rows = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            self.line = first + i + 1;
            let Some(row) = cells(line) else {
                self.mistake("a table line must start and end with `|`");
                return;
            };
            if i == 1 {
                let dashes = |cell: &String| !cell.is_empty() && cell.bytes().all(|b| b == b'-');
                if !row.iter().all(dashes) {
                    self.mistake("the second line of a table must be `|---|---|`");
                    return;
                }
            }
            rows.push(row);
        }
        self.line = first + 1;
        if rows.len() < 3 {
            self.mistake("a table needs a heading, `|---|---|` and at least one row");
            return;
        }
        let width = rows[0].len();
        let mut read = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            self.line = first + i + 1;
            if row.len() != width {
                self.mistake(format!("{} cells in a table with {width}", row.len()));
            }
            if i != 1 {
                read.push(row.iter().map(|cell| self.spans(cell)).collect());
            }
        }
        let head = read.remove(0);
        self.blocks.push(Block::Table { head, rows: read });
    }

    /// The anchor websites give a heading: small letters, `-` for spaces,
    /// nothing else but letters, digits, `-` and `_`. A second one of the
    /// same name gets `-1`.
    fn anchor(&mut self, heading: &str) -> String {
        let name: String = heading
            .to_lowercase()
            .chars()
            .filter_map(|c| match c {
                ' ' => Some('-'),
                c if c.is_alphanumeric() || c == '-' || c == '_' || is_mark(c) => Some(c),
                _ => None,
            })
            .collect();
        let mut anchor = name.clone();
        let mut count = 0;
        while self.anchors.contains(&anchor) {
            count += 1;
            anchor = format!("{name}-{count}");
        }
        self.anchors.push(anchor.clone());
        anchor
    }

    fn spans(&mut self, text: &str) -> Vec<Span> {
        let mut spans = Vec::new();
        let mut words = String::new();
        let mut rest = text;
        let mut before = ' ';
        while let Some(c) = rest.chars().next() {
            let found = self.span(rest, before);
            match found {
                Ok(Some((span, length))) => {
                    if !words.is_empty() {
                        spans.push(Span::Text(std::mem::take(&mut words)));
                    }
                    spans.push(span);
                    rest = &rest[length..];
                    before = 'x';
                }
                other => {
                    if let Err(what) = other {
                        self.mistake(what);
                        // One mistake a line is enough to find it.
                        return spans;
                    }
                    words.push(c);
                    before = c;
                    rest = &rest[c.len_utf8()..];
                }
            }
        }
        if !words.is_empty() {
            spans.push(Span::Text(words));
        }
        spans
    }

    /// The span at the start of `rest` and its length, or nothing for a
    /// character of plain text.
    fn span(&self, rest: &str, before: char) -> Result<Option<(Span, usize)>, String> {
        let next = rest.chars().nth(1).unwrap_or(' ');
        match rest.as_bytes()[0] {
            b'`' => {
                let Some((code, _)) = rest[1..].split_once('`') else {
                    return Err("a ` without its end".into());
                };
                if code.is_empty() || code.trim() != code {
                    return Err("write `code` with one ` on each side, close to it".into());
                }
                Ok(Some((Span::Code(code.to_owned()), code.len() + 2)))
            }
            b'*' if rest.starts_with("**") => {
                let Some((bold, _)) = rest[2..].split_once("**") else {
                    return Err("a ** without its end".into());
                };
                if bold.trim() != bold || bold.is_empty() || bold.starts_with('*') {
                    return Err("write **bold** with the stars close to the words".into());
                }
                if bold.contains(['`', '[', '<', '*', '\\']) {
                    return Err("bold words with something else inside".into());
                }
                Ok(Some((Span::Bold(bold.to_owned()), bold.len() + 4)))
            }
            b'*' => Err("a single `*`; write **bold**, or `*` as code".into()),
            b'_' if !before.is_alphanumeric() && next.is_alphanumeric() => {
                Err("words in `_`; write **bold**, or a name with `_` as code".into())
            }
            b'~' if next == '~' => Err("struck out words".into()),
            b'[' => {
                let Some((text, to)) = rest[1..].split_once(']').and_then(|(text, rest)| {
                    Some((text, rest.strip_prefix('(')?.split_once(')')?.0))
                }) else {
                    return Err("a `[` that is not `[text](NN-page.md#heading)`".into());
                };
                if text.trim() != text || text.is_empty() || text.contains(['`', '*', '[', '<']) {
                    return Err("a link needs plain words".into());
                }
                let (page, anchor) = to.split_once('#').unwrap_or((to, ""));
                let Some(page) = page.strip_suffix(".md").filter(|page| is_name(page)) else {
                    return Err(format!("a link to `{to}`; link to a page as `NN-page.md`"));
                };
                let length = text.len() + to.len() + 4;
                Ok(Some((
                    Span::Link {
                        text: text.to_owned(),
                        page: page.to_owned(),
                        anchor: anchor.to_owned(),
                    },
                    length,
                )))
            }
            b'!' if next == '[' => Err("a picture inside a line; give it a line of its own".into()),
            b'<' if rest.starts_with("<kbd>") => {
                let Some((keys, _)) = rest[5..].split_once("</kbd>") else {
                    return Err("a <kbd> without </kbd>".into());
                };
                if keys.trim() != keys || keys.is_empty() || keys.contains(['<', '`', '*']) {
                    return Err("write keys as <kbd>Ctrl+F</kbd>".into());
                }
                Ok(Some((Span::Keys(keys.to_owned()), keys.len() + 11)))
            }
            b'<' if next.is_ascii_alphabetic() || "/!?".contains(next) => {
                Err("a tag; only <kbd> is known".into())
            }
            b'&' if entity(rest) => Err("a character written as `&name;`; write it itself".into()),
            b'\\' if next.is_ascii_punctuation() => {
                Err("a `\\` before a character; write it as code".into())
            }
            _ => Ok(None),
        }
    }
}

/// `&amp;` or `&#160;`.
fn entity(rest: &str) -> bool {
    rest[1..].split_once(';').is_some_and(|(name, _)| {
        let name = name.strip_prefix('#').unwrap_or(name);
        !name.is_empty() && name.len() < 32 && name.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

/// A page or picture name: small letters, digits and `-`.
fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Arabic vowel marks and the like, which belong to the letter before.
fn is_mark(c: char) -> bool {
    matches!(c, '\u{610}'..='\u{61a}' | '\u{64b}'..='\u{65f}' | '\u{670}' | '\u{6d6}'..='\u{6ed}')
}

/// The cells of `| a | b |`. `\|` is a bar inside one.
fn cells(line: &str) -> Option<Vec<String>> {
    let inside = line.strip_prefix('|')?.strip_suffix('|')?;
    if inside.ends_with('\\') {
        return None;
    }
    let mut row = vec![String::new()];
    let mut chars = inside.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => row.last_mut()?.extend(chars.next()),
            '|' => row.push(String::new()),
            c => row.last_mut()?.push(c),
        }
    }
    for cell in &mut row {
        *cell = cell.trim().to_owned();
    }
    Some(row)
}
