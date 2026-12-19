// SPDX-License-Identifier: MPL-2.0
//! Checks the icon groups in `ui/icons/*.slint`:
//! - every path uses only plain path commands and stays on the 20×20 grid;
//! - a directional icon's `mirrored` is exactly its path flipped left to
//!   right (on failure the message gives the value to paste);
//! - every icon is listed once in its group's `all`, so the gallery shows it.
use std::path::Path;

const GRID: f64 = 20.;

/// Number of arguments of each path command.
fn arity(command: char) -> Option<usize> {
    Some(match command.to_ascii_uppercase() {
        'M' | 'L' | 'T' => 2,
        'H' | 'V' => 1,
        'C' => 6,
        'S' | 'Q' => 4,
        'A' => 7,
        'Z' => 0,
        _ => return None,
    })
}

#[derive(Debug)]
enum Token {
    Command(char),
    Number(f64),
}

fn tokens(path: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut number = String::new();
    let flush = |number: &mut String, out: &mut Vec<Token>| {
        if !number.is_empty() {
            out.push(Token::Number(number.parse().expect("a number")));
            number.clear();
        }
    };
    for c in path.chars() {
        if c.is_ascii_alphabetic() {
            flush(&mut number, &mut out);
            out.push(Token::Command(c));
        } else if c == '-' && !number.is_empty() {
            flush(&mut number, &mut out);
            number.push(c);
        } else if c.is_ascii_digit() || c == '.' || c == '-' {
            number.push(c);
        } else {
            flush(&mut number, &mut out);
        }
    }
    flush(&mut number, &mut out);
    out
}

/// Each command with its arguments, repeated commands expanded.
fn segments(path: &str) -> Vec<(char, Vec<f64>)> {
    let mut out = Vec::new();
    let mut command = None;
    let mut args = Vec::new();
    for token in tokens(path) {
        match token {
            Token::Command(c) => {
                assert!(args.is_empty(), "missing arguments before {c} in {path:?}");
                arity(c).unwrap_or_else(|| panic!("unknown path command {c} in {path:?}"));
                command = Some(c);
                if arity(c) == Some(0) {
                    out.push((c, Vec::new()));
                }
            }
            Token::Number(n) => {
                let c = command.unwrap_or_else(|| panic!("number before a command in {path:?}"));
                args.push(n);
                if args.len() == arity(c).unwrap() {
                    out.push((c, std::mem::take(&mut args)));
                }
            }
        }
    }
    assert!(args.is_empty(), "missing arguments at the end of {path:?}");
    out
}

fn number(v: f64) -> String {
    let s = format!("{v:.2}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" || s.is_empty() {
        "0".into()
    } else {
        s.into()
    }
}

/// The path flipped left to right on the 20-wide grid: x → 20 − x
/// (relative dx → −dx) and every arc's rotation and sweep reversed.
fn mirror(path: &str) -> String {
    let mut out = Vec::new();
    for (c, mut a) in segments(path) {
        let relative = c.is_ascii_lowercase();
        let flip = |x: f64| if relative { -x } else { GRID - x };
        match c.to_ascii_uppercase() {
            'A' => {
                a[2] = -a[2];
                a[4] = 1. - a[4];
                a[5] = flip(a[5]);
            }
            'H' => a[0] = flip(a[0]),
            'V' | 'Z' => {}
            _ => {
                for i in (0..a.len()).step_by(2) {
                    a[i] = flip(a[i]);
                }
            }
        }
        let args: Vec<String> = a.into_iter().map(number).collect();
        out.push(format!("{c}{}", args.join(" ")));
    }
    out.join(" ")
}

/// Absolute points a path visits (end points and control points).
fn points_in_grid(path: &str) -> bool {
    segments(path).iter().all(|(c, a)| {
        if c.is_ascii_lowercase() {
            return true;
        }
        let xs_ys: Vec<f64> = match c {
            'A' => vec![a[5], a[6]],
            'Z' => vec![],
            _ => a.clone(),
        };
        xs_ys.iter().all(|v| (-0.01..=GRID + 0.01).contains(v))
    })
}

struct Icon {
    group: String,
    name: String,
    path: String,
    mirrored: Option<String>,
}

fn quoted_after<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let start = line.find(key)? + key.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn read_group(file: &Path) -> (Vec<Icon>, Vec<String>) {
    let text = std::fs::read_to_string(file).unwrap();
    let group = file.file_stem().unwrap().to_string_lossy().to_string();
    let mut icons = Vec::new();
    let mut listed = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("out property <IconShape> ") {
            let name = rest.split(':').next().unwrap().trim().to_string();
            icons.push(Icon {
                group: group.clone(),
                name,
                path: quoted_after(line, "path: \"").expect("a path").to_string(),
                mirrored: quoted_after(line, "mirrored: \"").map(str::to_string),
            });
        } else if line.starts_with("{ name: \"") {
            listed.push(quoted_after(line, "{ name: \"").unwrap().to_string());
        }
    }
    (icons, listed)
}

fn groups() -> Vec<std::path::PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("ui")
        .join("icons");
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "slint"))
        .collect();
    files.sort();
    files
}

#[test]
fn every_group_is_exported_and_lists_each_icon_once() {
    let kit = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/kit.slint"))
        .unwrap();
    let files = groups();
    assert!(files.len() >= 7, "the icon groups: {files:?}");
    let mut total = 0;
    for file in files {
        let (icons, listed) = read_group(&file);
        let stem = file.file_stem().unwrap().to_string_lossy();
        assert!(
            kit.contains(&format!("\"icons/{stem}.slint\"")),
            "kit.slint exports icons/{stem}.slint"
        );
        let names: Vec<_> = icons.iter().map(|i| i.name.clone()).collect();
        assert_eq!(
            names, listed,
            "{stem}: `all` lists every icon once, in order"
        );
        total += icons.len();
    }
    assert!(total >= 116, "{total} icons");
}

#[test]
fn paths_parse_and_stay_on_the_grid() {
    for file in groups() {
        for icon in read_group(&file).0 {
            assert!(!icon.path.is_empty(), "{}/{}", icon.group, icon.name);
            assert!(
                points_in_grid(&icon.path),
                "{}/{} leaves the 20×20 grid: {}",
                icon.group,
                icon.name,
                icon.path
            );
        }
    }
}

#[test]
fn directional_icons_are_exact_mirrors() {
    let mut directional = 0;
    for file in groups() {
        for icon in read_group(&file).0 {
            if let Some(mirrored) = &icon.mirrored {
                directional += 1;
                let expected = mirror(&icon.path);
                assert_eq!(
                    mirror(mirrored),
                    mirror(&expected),
                    "{}/{}: set `mirrored: \"{expected}\"`",
                    icon.group,
                    icon.name
                );
            }
        }
    }
    assert!(directional >= 13, "{directional} directional icons");
}

#[test]
fn mirroring_flips_x_and_arc_sweeps() {
    assert_eq!(
        mirror("M7.5 5 L12.5 10 L7.5 15"),
        "M12.5 5 L7.5 10 L12.5 15"
    );
    assert_eq!(mirror("M3 10 A7 7 0 0 1 10 3"), "M17 10 A7 7 0 0 0 10 3");
    assert_eq!(mirror("M4 4 H16 V8 h-2 Z"), "M16 4 H4 V8 h2 Z");
    assert_eq!(mirror(&mirror("M1 2 C3 4 5 6 7 8")), "M1 2 C3 4 5 6 7 8");
}

/// The icons Wathaeq drew for itself, shared by every app since 0.3.0:
/// (group, icon, directional).
const FROM_WATHAEQ: [(&str, &str, bool); 36] = [
    ("app", "sidebar", true),
    ("app", "inspector", false),
    ("app", "sun", false),
    ("app", "moon", false),
    ("app", "night-paper", false),
    ("app", "language", false),
    ("app", "save", false),
    ("app", "save-incremental", false),
    ("app", "save-compact", false),
    ("app", "unlock", false),
    ("app", "reader", false),
    ("app", "organize", false),
    ("app", "close", false),
    ("navigation", "single-page", false),
    ("navigation", "thumbnails", false),
    ("edit", "copy", false),
    ("edit", "rotate-cw", false),
    ("edit", "rotate-ccw", false),
    ("edit", "undo", true),
    ("edit", "redo", true),
    ("edit", "grip", false),
    ("edit", "crop", false),
    ("edit", "merge", false),
    ("format", "transparent", false),
    ("format", "grayscale", false),
    ("format", "margins", false),
    ("format", "behind", false),
    ("format", "tile", false),
    ("insert", "blank-page", false),
    ("insert", "stamp", false),
    ("insert", "page-numbers", false),
    ("insert", "label", false),
    ("state", "shield-check", false),
    ("state", "shield-unverified", false),
    ("state", "shield-alert", false),
    ("state", "read-only", false),
];

#[test]
fn icons_from_wathaeq_are_in_their_groups_and_mirror_only_when_directional() {
    let all: Vec<Icon> = groups().iter().flat_map(|f| read_group(f).0).collect();
    for (group, name, directional) in FROM_WATHAEQ {
        let icon = all
            .iter()
            .find(|i| i.group == group && i.name == name)
            .unwrap_or_else(|| panic!("{group}/{name} is in the kit"));
        assert_eq!(
            icon.mirrored.is_some(),
            directional,
            "{group}/{name}: mirrored only when directional"
        );
    }
}
