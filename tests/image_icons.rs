// SPDX-License-Identifier: MPL-2.0
//! Checks the image icons (`Icons`, `ui/icons/svg/`):
//! - every file is one icon, and the picture sheet of CI shows all of them;
//! - an icon adapted from Tabler (`ui/icons/tabler.txt`) has the kit's grid,
//!   line weight, ends and corners, and no colour or background of its own;
//! - a right-to-left version is the exact mirror image of its icon, except
//!   for a check mark or the like, which moves to the other side upright.
use std::collections::BTreeSet;
use std::path::PathBuf;

const HEAD: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000000" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">"##;
const MIRROR: &str = r#"<g transform="matrix(-1 0 0 1 24 0)">"#;

fn read(path: &str) -> String {
    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(path);
    std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn svg(name: &str) -> String {
    read(&format!("ui/icons/svg/{name}.svg"))
}

fn files() -> BTreeSet<String> {
    let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui/icons/svg");
    std::fs::read_dir(folder)
        .expect("the icon folder")
        .map(|f| {
            f.expect("a file")
                .file_name()
                .into_string()
                .expect("a name")
        })
        .map(|f| f.strip_suffix(".svg").expect("only SVG files").to_string())
        .collect()
}

/// The shapes of an icon, one per line, without the root and the mirror group.
fn shapes(source: &str) -> Vec<&str> {
    source
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && *l != HEAD && *l != MIRROR && *l != "</g>" && *l != "</svg>")
        .collect()
}

/// (kit name, Tabler name) of each adapted icon.
fn adapted() -> Vec<(String, String)> {
    read("ui/icons/tabler.txt")
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            let (kit, tabler) = l.split_once(' ').expect("two names in a line");
            (kit.to_string(), tabler.to_string())
        })
        .collect()
}

#[test]
fn every_file_is_one_icon_and_is_on_the_sheet() {
    let global: Vec<String> = read("ui/image-icons.slint")
        .lines()
        .filter_map(|l| l.trim().strip_prefix("out property <image> "))
        .map(|l| {
            let (name, file) = l.split_once(": ").expect("a name and a file");
            assert_eq!(
                file,
                format!(r#"@image-url("icons/svg/{name}.svg");"#),
                "{name} shows another icon's file"
            );
            name.to_string()
        })
        .collect();
    assert_eq!(global.iter().cloned().collect::<BTreeSet<_>>(), files());

    let sheet: Vec<String> = read("examples/gallery/ui/icon-sheet.slint")
        .lines()
        .filter_map(|l| l.trim().strip_prefix("{ name: \""))
        .map(|l| {
            let (name, icon) = l.split_once("\", icon: Icons.").expect("a sheet row");
            assert_eq!(icon, format!("{name} }},"), "a wrong picture on the sheet");
            name.to_string()
        })
        .collect();
    assert_eq!(sheet, global, "add new icons to icon-sheet.slint too");
}

#[test]
fn adapted_icons_are_drawn_like_the_kit() {
    let icons = adapted();
    assert!(!icons.is_empty());
    let names: BTreeSet<_> = icons.iter().map(|(kit, _)| kit).collect();
    let sources: BTreeSet<_> = icons.iter().map(|(_, tabler)| tabler).collect();
    assert_eq!(names.len(), icons.len(), "a name is listed twice");
    assert_eq!(sources.len(), icons.len(), "one drawing has two names");

    let all = files();
    for (name, _) in &icons {
        // `paragraph-rtl` is an icon of its own: there is no `paragraph`.
        if let Some(icon) = name.strip_suffix("-rtl") {
            assert!(!all.contains(icon), "{name}: list only the icon itself");
        }
        let source = svg(name);
        assert!(source.starts_with(HEAD), "{name}: not the kit's root");
        assert!(!shapes(&source).is_empty(), "{name}: empty");
        let mut versions = vec![source];
        if all.contains(&format!("{name}-rtl")) {
            versions.push(svg(&format!("{name}-rtl")));
        }
        for source in versions {
            for shape in shapes(&source) {
                assert!(shape.ends_with("/>"), "{name}: {shape}");
                for own in ["stroke", "currentColor", "style", "class", "M0 0h24v24"] {
                    assert!(!shape.contains(own), "{name}: has its own {own}: {shape}");
                }
            }
        }
    }
}

#[test]
fn right_to_left_versions_of_adapted_icons_are_mirror_images() {
    let all = files();
    let mut pairs = 0;
    for (name, _) in adapted() {
        let rtl = format!("{name}-rtl");
        if !all.contains(&rtl) {
            continue;
        }
        pairs += 1;
        let (left, right) = (svg(&name), svg(&rtl));
        assert!(!left.contains("<g"), "{name}: already in a group");
        // What comes before the mirrored group is only moved, not mirrored:
        // the same shape from another starting point.
        let (upright, mirrored) = right.split_once(MIRROR).expect("a mirrored group");
        let (upright, mirrored) = (shapes(upright), shapes(mirrored));
        let mut rest = shapes(&left);
        for shape in &mirrored {
            let same = rest.iter().position(|s| s == shape);
            rest.remove(same.unwrap_or_else(|| panic!("{rtl}: another drawing: {shape}")));
        }
        let outline = |s: &str| s.split_once('l').map(|(_, rest)| rest.to_string());
        assert_eq!(
            rest.iter().map(|s| outline(s)).collect::<Vec<_>>(),
            upright.iter().map(|s| outline(s)).collect::<Vec<_>>(),
            "{rtl}: another drawing"
        );
        assert!(rest.iter().all(|s| outline(s).is_some()), "{rtl}: {rest:?}");
    }
    assert!(pairs > 0);
}

#[test]
fn the_licence_of_the_adapted_icons_is_with_them() {
    let licence = read("ui/icons/tabler-LICENSE.txt");
    assert!(licence.contains("MIT License") && licence.contains("Permission is hereby granted"));
    assert!(licence.contains("Copyright (c) 2020-2026 Paweł Kuna"));
    assert!(read("README.md").contains("ui/icons/tabler-LICENSE.txt"));
}
