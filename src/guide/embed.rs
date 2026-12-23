// SPDX-License-Identifier: MPL-2.0
//! The build script's half: check the guide and put it into the app.
//!
//! ```no_run
//! // build.rs, with maktab-kit (default-features = false) in
//! // [build-dependencies]
//! maktab_kit::guide::embed("docs/guide");
//! ```
//!
//! and in the app:
//!
//! ```ignore
//! static GUIDE: maktab_kit::guide::Source =
//!     include!(concat!(env!("OUT_DIR"), "/guide.rs"));
//! ```
use super::{Block, Lang, Page, Span, is_name, parse, slug};
use std::collections::BTreeSet;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

/// A guide without mistakes: the files to embed.
#[derive(Clone, Debug, Default)]
pub struct Checked {
    /// The pages' names without `.md`, in order.
    pub pages: Vec<String>,
    /// The pictures' names, as in `images/name.png`.
    pub pictures: BTreeSet<String>,
}

/// For the app's build script: check the guide in `folder` (from the crate's
/// own folder) and write `$OUT_DIR/guide.rs`. Any mistake stops the build
/// and names its file and line.
pub fn embed(folder: impl AsRef<Path>) {
    let var = |name| PathBuf::from(std::env::var_os(name).expect("run by a build script"));
    let folder = var("CARGO_MANIFEST_DIR").join(folder);
    println!("cargo::rerun-if-changed={}", folder.display());
    match check(&folder) {
        Ok(guide) => {
            let file = var("OUT_DIR").join("guide.rs");
            fs::write(file, code(&folder, &guide)).expect("write the guide for the app");
        }
        Err(mistakes) => {
            for mistake in &mistakes {
                println!("cargo::error={mistake}");
            }
            panic!("the user guide has mistakes:\n{}", mistakes.join("\n"));
        }
    }
}

/// Check the guide in `folder`. Each mistake reads `en/02-find.md:12: …`.
///
/// Besides what [`parse`] refuses: a page in one language only, a link to a
/// page or heading that is not there, and a picture without its four files
/// (`images/name-{en,ar}-{dark,light}@2x.png`).
pub fn check(folder: &Path) -> Result<Checked, Vec<String>> {
    let mut mistakes = Vec::new();
    let [en, ar] = Lang::ALL.map(|lang| files(&folder.join(lang.code()), lang, &mut mistakes));
    for (lang, other, missing) in [
        (Lang::En, Lang::Ar, en.difference(&ar)),
        (Lang::Ar, Lang::En, ar.difference(&en)),
    ] {
        for page in missing {
            mistakes.push(format!(
                "{}/{page}.md: the page is missing in {}/",
                lang.code(),
                other.code()
            ));
        }
    }
    if en.is_empty() && ar.is_empty() {
        mistakes.push(format!("{}: no pages", folder.display()));
    }
    let mut slugs = BTreeSet::new();
    for page in &en {
        if !slugs.insert(slug(page)) {
            mistakes.push(format!("en/{page}.md: two pages have this name"));
        }
    }
    let mut pictures = BTreeSet::new();
    for (lang, files) in [(Lang::En, &en), (Lang::Ar, &ar)] {
        let mut pages: Vec<(Page, String)> = Vec::new();
        for file in files {
            let name = format!("{}/{file}.md", lang.code());
            let text = match fs::read_to_string(folder.join(&name)) {
                Ok(text) => text,
                Err(e) => {
                    mistakes.push(format!("{name}: {e}"));
                    continue;
                }
            };
            match parse(file, &text) {
                Ok(page) => pages.push((page, text)),
                Err(found) => mistakes.extend(
                    found
                        .into_iter()
                        .map(|m| format!("{name}:{}: {}", m.line, m.what)),
                ),
            }
        }
        for (page, text) in &pages {
            let at = |words: &str| {
                let line = text.lines().position(|line| line.contains(words));
                format!(
                    "{}/{}.md:{}",
                    lang.code(),
                    page.file,
                    line.map_or(1, |l| l + 1)
                )
            };
            for (to, anchor) in links(page) {
                let target = pages.iter().find(|(page, _)| page.file == to);
                if !files.contains(to) {
                    mistakes.push(format!("{}: no page `{to}.md`", at(to)));
                } else if let Some((target, _)) = target
                    && !anchor.is_empty()
                    && !has(target, anchor)
                {
                    let link = format!("{to}.md#{anchor}");
                    mistakes.push(format!("{}: no heading `{link}`", at(&link)));
                }
            }
            for block in &page.blocks {
                let Block::Picture { name, .. } = block else {
                    continue;
                };
                for dark in [true, false] {
                    let file = picture(name, lang, dark);
                    let png = fs::read(folder.join(&file)).unwrap_or_default();
                    if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
                        let place = at(&format!("images/{name}.png"));
                        mistakes.push(format!("{place}: no picture `{file}`"));
                    }
                }
                pictures.insert(name.clone());
            }
        }
    }
    if mistakes.is_empty() {
        Ok(Checked {
            pages: en.into_iter().collect(),
            pictures,
        })
    } else {
        Err(mistakes)
    }
}

/// The page files of one language, without `.md`.
fn files(folder: &Path, lang: Lang, mistakes: &mut Vec<String>) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let numbered =
            |name: &str| is_name(name) && name.len() > 3 && slug(name).len() + 3 == name.len();
        match name.strip_suffix(".md") {
            Some(page) if numbered(page) => {
                names.insert(page.to_owned());
            }
            _ => mistakes.push(format!(
                "{}/{name}: a page is named `NN-name.md`, in small letters",
                lang.code()
            )),
        }
    }
    names
}

fn picture(name: &str, lang: Lang, dark: bool) -> String {
    let theme = if dark { "dark" } else { "light" };
    format!("images/{name}-{}-{theme}@2x.png", lang.code())
}

fn has(page: &Page, wanted: &str) -> bool {
    page.blocks
        .iter()
        .any(|block| matches!(block, Block::Heading { anchor, .. } if anchor == wanted))
}

/// Every link of a page: the page's file name and the heading's anchor.
fn links(page: &Page) -> Vec<(&str, &str)> {
    let mut lines: Vec<&Vec<Span>> = Vec::new();
    for block in &page.blocks {
        match block {
            Block::Paragraph(spans) | Block::Item { spans, .. } => lines.push(spans),
            Block::Table { head, rows } => {
                lines.extend(head.iter().chain(rows.iter().flatten()));
            }
            Block::Heading { .. } | Block::Picture { .. } => {}
        }
    }
    lines
        .into_iter()
        .flatten()
        .filter_map(|span| match span {
            Span::Link { page, anchor, .. } => Some((page.as_str(), anchor.as_str())),
            _ => None,
        })
        .collect()
}

/// A `Source` in Rust, for `include!`.
fn code(folder: &Path, guide: &Checked) -> String {
    let path = |file: String| format!("{:?}", folder.join(file).display().to_string());
    let mut code = String::from("maktab_kit::guide::Source {\n");
    for lang in Lang::ALL {
        let _ = writeln!(code, "    {}: &[", lang.code());
        for page in &guide.pages {
            let file = path(format!("{}/{page}.md", lang.code()));
            let _ = writeln!(code, "        ({page:?}, include_str!({file})),");
        }
        code.push_str("    ],\n");
    }
    code.push_str("    pictures: &[\n");
    for name in &guide.pictures {
        for lang in Lang::ALL {
            for dark in [true, false] {
                let file = path(picture(name, lang, dark));
                // A picture may be on a page of one language only.
                if !folder.join(picture(name, lang, dark)).is_file() {
                    continue;
                }
                let _ = writeln!(
                    code,
                    "        maktab_kit::guide::Picture {{ name: {name:?}, \
                     lang: maktab_kit::guide::Lang::{lang:?}, dark: {dark}, \
                     png: include_bytes!({file}) }},"
                );
            }
        }
    }
    code.push_str("    ],\n}\n");
    code
}
