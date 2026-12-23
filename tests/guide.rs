// SPDX-License-Identifier: MPL-2.0
//! The guide's reader, its search and the build script's check.
use maktab_kit::guide::{
    Block, Guide, Lang, Picture, Source, Span, check, fold, keys, online, parse, slug,
};
use std::fs;
use std::path::Path;

/// The mistakes of a page, `line: what`.
fn mistakes(text: &str) -> Vec<String> {
    parse("01-page", text)
        .err()
        .unwrap_or_default()
        .into_iter()
        .map(|m| format!("{}: {}", m.line, m.what))
        .collect()
}

#[test]
fn a_page_reads_into_blocks() {
    let page = parse(
        "02-open-and-save",
        "# Open and save\n\nPress <kbd>Ctrl+O</kbd>, or\nchoose **Open**.\n\n## Save a file\n\n\
         1. Name it `a_b*.txt`.\n2. See [Print](03-print.md#on-paper).\n- One\n  more\n\n\
         ![A window](images/window.png)\n\n| Key | Does |\n|---|---|\n| <kbd>F1</kbd> | a \\| b |\n",
    )
    .unwrap();
    assert_eq!(
        (page.title.as_str(), page.slug()),
        ("Open and save", "open-and-save")
    );
    let text = |t: &str| Span::Text(t.into());
    assert_eq!(
        page.blocks,
        [
            Block::Paragraph(vec![
                text("Press "),
                Span::Keys("Ctrl+O".into()),
                text(", or choose "),
                Span::Bold("Open".into()),
                text("."),
            ]),
            Block::Heading {
                level: 2,
                spans: vec![text("Save a file")],
                anchor: "save-a-file".into(),
            },
            Block::Item {
                number: Some(1),
                spans: vec![text("Name it "), Span::Code("a_b*.txt".into()), text(".")],
            },
            Block::Item {
                number: Some(2),
                spans: vec![
                    text("See "),
                    Span::Link {
                        text: "Print".into(),
                        page: "03-print".into(),
                        anchor: "on-paper".into(),
                    },
                    text("."),
                ],
            },
            Block::Item {
                number: None,
                spans: vec![text("One more")],
            },
            Block::Picture {
                alt: "A window".into(),
                name: "window".into(),
            },
            Block::Table {
                head: vec![vec![text("Key")], vec![text("Does")]],
                rows: vec![vec![vec![Span::Keys("F1".into())], vec![text("a | b")]]],
            },
        ]
    );
}

#[test]
fn everything_else_is_a_mistake_with_its_line() {
    for (text, line, words) in [
        ("Words first", 1, "# Title"),
        ("# A\n\n# B", 3, "second"),
        ("# A\n\n#### Deep", 3, "below"),
        ("# A\n\n> Said", 3, "quotation"),
        ("# A\n\n```\ncode\n```", 3, "code block"),
        ("# A\n\n---", 3, "rule"),
        ("# A\n\n* One", 3, "use `-`"),
        ("# A\n\n- One\n  - Two", 4, "one level"),
        ("# A\n\nA *word*", 3, "single `*`"),
        ("# A\n\nA _word_", 3, "`_`"),
        ("# A\n\nA **word", 3, "without its end"),
        ("# A\n\nA <b>word</b>", 3, "tag"),
        ("# A\n\nA &amp; b", 3, "&name;"),
        ("# A\n\n[Web](https://example.com)", 3, "link to a page"),
        ("# A\n\nSee ![x](images/x.png)", 3, "line of its own"),
        ("# A\n\n![](images/x.png)", 3, "description"),
        ("# A\n\n![x](x.png)", 3, "images/name.png"),
        ("# A\n\n| a |\n|---|", 3, "at least one row"),
        ("# A\n\n| a | b |\n|---|---|\n| 1 |", 5, "1 cells"),
    ] {
        let found = mistakes(text);
        assert!(
            found
                .iter()
                .any(|m| m.starts_with(&format!("{line}: ")) && m.contains(words)),
            "{text:?}: {found:?}"
        );
    }
    assert!(!mistakes("").is_empty(), "an empty page");
    assert!(mistakes("# A\n\nsnake_case, 2 < 3, AT&T").is_empty());
}

#[test]
fn headings_get_the_anchors_websites_give_them() {
    let page = parse(
        "01-a",
        "# A\n\n## Save & close\n\n## حفظ الملف\n\n## حفظ الملف",
    )
    .unwrap();
    let anchors: Vec<_> = page
        .blocks
        .iter()
        .map(|b| match b {
            Block::Heading { anchor, .. } => anchor.as_str(),
            _ => "",
        })
        .collect();
    assert_eq!(anchors, ["save--close", "حفظ-الملف", "حفظ-الملف-1"]);
}

#[test]
fn keys_are_those_of_the_computer() {
    assert_eq!(keys("Ctrl+Shift+S", false), "Ctrl+Shift+S");
    assert_eq!(keys("Ctrl+Shift+S", true), "⌘⇧S");
    assert_eq!(keys("Alt+Enter", true), "⌥Return");
    assert_eq!(keys("Ctrl++", true), "⌘+");
    assert_eq!(keys("F1", true), "F1");
}

#[test]
fn a_page_has_its_address_on_the_website() {
    let site = "https://nosos.hamzalabs.dev/";
    assert_eq!(
        online(site, Lang::En, "02-find", "replace-words"),
        "https://nosos.hamzalabs.dev/guide/find#replace-words"
    );
    assert_eq!(
        online(site, Lang::Ar, "02-find", ""),
        "https://nosos.hamzalabs.dev/ar/guide/find"
    );
    assert!(online(site, Lang::Ar, "02-find", "حفظ").ends_with("#%D8%AD%D9%81%D8%B8"));
    assert_eq!((slug("12-print"), slug("print")), ("print", "print"));
}

static SAMPLE: Source = Source {
    en: &[
        ("01-start", "# Start\n\nOpen a file to print it."),
        (
            "02-print",
            "# Print\n\nOn paper.\n\n## Print two sides\n\nChoose the printer.",
        ),
    ],
    ar: &[
        ("01-start", "# البداية\n\nافتح المُسْتَنَد ثم اطبعه."),
        (
            "02-print",
            "# الطباعة\n\nأوراق كبيرة إلى المكتبة.\n\n## الوجهان\n\nاختر الطابعة رقم ٣.",
        ),
    ],
    pictures: &[Picture {
        name: "window",
        lang: Lang::En,
        dark: true,
        png: b"",
    }],
};

#[test]
fn search_puts_titles_first_then_headings_then_text() {
    let guide = Guide::new(&SAMPLE, Lang::En);
    let hits = guide.search("PRINT");
    let found: Vec<_> = hits.iter().map(|h| (h.page, h.heading.as_str())).collect();
    assert_eq!(found, [(1, "Print"), (1, "Print two sides"), (0, "Start")]);
    assert_eq!(hits[1].anchor, "print-two-sides");
    assert!(hits[2].text.contains("print it"));
    // Every word, in any order; nothing for nothing.
    assert_eq!(guide.search("printer sides").len(), 1);
    assert!(guide.search("printer nowhere").is_empty());
    assert!(guide.search("  ").is_empty());
}

#[test]
fn arabic_is_found_however_it_is_typed() {
    let guide = Guide::new(&SAMPLE, Lang::Ar);
    for (query, page) in [
        ("مستند", 0),
        ("مُستند", 0),
        ("اوراق", 1),
        ("أوراق", 1),
        ("كبيره", 1),
        ("الي", 1),
        ("الي المكتبه", 1),
        ("رقم 3", 1),
        ("الطـــباعة", 1),
    ] {
        let hits = guide.search(query);
        assert_eq!(
            hits.first().map(|h| h.page),
            Some(page),
            "{query}: {hits:?}"
        );
    }
    // What is shown keeps its marks.
    assert!(guide.search("مستند")[0].text.contains("المُسْتَنَد"));
    assert_eq!(fold("إلى الآن"), fold("الي الان"));
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

fn write(folder: &Path, name: &str, text: impl AsRef<[u8]>) {
    let file = folder.join(name);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
}

fn sound() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for lang in ["en", "ar"] {
        let to = if lang == "en" {
            "second-part"
        } else {
            "قسم"
        };
        let head = if lang == "en" {
            "Second part"
        } else {
            "قسم"
        };
        write(
            dir.path(),
            &format!("{lang}/01-a.md"),
            format!("# A\n\n[B](02-b.md#{to})\n\n![W](images/w.png)"),
        );
        write(
            dir.path(),
            &format!("{lang}/02-b.md"),
            format!("# B\n\n## {head}\n\nWords."),
        );
        for theme in ["dark", "light"] {
            write(dir.path(), &format!("images/w-{lang}-{theme}@2x.png"), PNG);
        }
    }
    dir
}

#[test]
fn the_build_takes_a_sound_guide_and_stops_at_each_kind_of_mistake() {
    let guide = check(sound().path()).unwrap();
    assert_eq!(guide.pages, ["01-a", "02-b"]);
    assert!(guide.pictures.contains("w"));

    let wrong = |change: &dyn Fn(&Path), expected: &str| {
        let dir = sound();
        change(dir.path());
        let found = check(dir.path()).unwrap_err();
        assert!(
            found.iter().any(|m| m.contains(expected)),
            "{expected:?} in {found:?}"
        );
    };
    wrong(
        &|dir| fs::remove_file(dir.join("ar/02-b.md")).unwrap(),
        "en/02-b.md: the page is missing in ar/",
    );
    wrong(
        &|dir| write(dir, "en/02-b.md", "# B\n\n## Renamed\n\nWords."),
        "en/01-a.md:3: no heading `02-b.md#second-part`",
    );
    wrong(
        &|dir| write(dir, "en/01-a.md", "# A\n\n[C](03-c.md)"),
        "en/01-a.md:3: no page `03-c.md`",
    );
    wrong(
        &|dir| fs::remove_file(dir.join("images/w-ar-dark@2x.png")).unwrap(),
        "no picture `images/w-ar-dark@2x.png`",
    );
    wrong(
        &|dir| write(dir, "ar/02-b.md", "# B\n\n## قسم\n\n> Words."),
        "ar/02-b.md:5: a quotation",
    );
    wrong(&|dir| write(dir, "en/Notes.md", "# N"), "NN-name.md");
    wrong(
        &|dir| {
            fs::remove_dir_all(dir.join("en")).unwrap();
            fs::remove_dir_all(dir.join("ar")).unwrap();
        },
        "no pages",
    );
}
