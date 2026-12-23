// SPDX-License-Identifier: MPL-2.0
//! Screen colours only. Never pass a display palette to a writer or printer.
pub type Rgb = [u8; 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Paper {
    pub name: &'static str,
    pub arabic: &'static str,
    pub page: Rgb,
    pub text: Rgb,
    pub link: Rgb,
    pub selection: Rgb,
    pub highlight: Rgb,
    pub edge: Rgb,
}

pub const THEMES: [Paper; 3] = [
    Paper {
        name: "Graphite",
        arabic: "رمادي",
        page: [57, 58, 60],
        text: [233, 230, 223],
        link: [166, 212, 244],
        selection: [56, 89, 120],
        highlight: [246, 225, 111],
        edge: [148, 150, 155],
    },
    Paper {
        name: "Slate",
        arabic: "أزرق رمادي",
        page: [52, 61, 72],
        text: [230, 233, 237],
        link: [159, 209, 255],
        selection: [52, 92, 128],
        highlight: [246, 225, 111],
        edge: [141, 159, 177],
    },
    Paper {
        name: "Warm charcoal",
        arabic: "بنّي دافئ",
        page: [64, 58, 55],
        text: [236, 229, 217],
        link: [162, 216, 220],
        selection: [66, 93, 108],
        highlight: [246, 225, 111],
        edge: [163, 151, 140],
    },
];

pub fn theme(id: i32) -> Option<Paper> {
    THEMES
        .get(usize::try_from(id.checked_sub(1)?).ok()?)
        .copied()
}

fn luminance(rgb: Rgb) -> f32 {
    let [r, g, b] = rgb.map(|v| {
        let x = f32::from(v) / 255.;
        if x <= 0.04045 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

pub fn contrast(a: Rgb, b: Rgb) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

impl Paper {
    /// Preserve stroke coverage at the antialiased edges of black PDF type.
    pub fn coverage(self, gray: u8) -> Rgb {
        let k = u32::from(gray);
        std::array::from_fn(|i| {
            ((u32::from(self.text[i]) * (255 - k) + u32::from(self.page[i]) * k + 127) / 255) as u8
        })
    }

    /// Map flattened vector colours only. Image areas are excluded by the reader.
    pub fn pixel(self, rgb: Rgb) -> Rgb {
        let min = *rgb.iter().min().unwrap();
        let max = *rgb.iter().max().unwrap();
        if max == min {
            return self.coverage(min);
        }
        if min > 180 {
            return self.shading(rgb);
        }
        if min < 45 && max > 210 && rgb[0] > 210 && rgb[1] > 185 {
            return self.highlight;
        }
        self.ink(rgb)
    }

    /// Preserve hue by scaling all channels about the same neutral point.
    pub fn ink(self, rgb: Rgb) -> Rgb {
        if rgb == [0; 3] {
            return self.text;
        }
        if rgb != [255; 3] && contrast(rgb, self.page) >= 7. {
            return rgb;
        }
        let max = *rgb.iter().max().unwrap();
        let min = *rgb.iter().min().unwrap();
        let range = f32::from(max - min);
        if range == 0. {
            return [211 + max / 7; 3];
        }
        // Deep blue-grey body type needs a quiet tint. Vivid authored
        // colours such as hyperlinks need room for channel separation.
        let smooth = |low: f32, high: f32| {
            let t = ((range - low) / (high - low)).clamp(0., 1.);
            t * t * (3. - 2. * t)
        };
        let colour = smooth(34., 88.);
        let vivid = smooth(94., 146.);
        let normal = (42. + range * 0.34).min(114.);
        let strength = normal + (135. - normal) * vivid;
        let tint = |floor: f32| {
            rgb.map(|c| {
                (floor + (f32::from(c - min) / range) * strength.min(249. - floor)).round() as u8
            })
        };
        let mut floor = 115. + f32::from(max) * 0.11;
        let target = 6.8 - 1.8 * vivid;
        while floor < 205. && contrast(tint(floor), self.page) < target {
            floor += 1.;
        }
        let saturated = tint(floor);
        std::array::from_fn(|i| {
            let quiet = 216. + f32::from(rgb[i] - min) / 3.;
            (quiet + (f32::from(saturated[i]) - quiet) * colour).round() as u8
        })
    }

    pub fn shading(self, rgb: Rgb) -> Rgb {
        if rgb == [255; 3] {
            return self.page;
        }
        // Tint a slightly raised surface. Keep the darkest channel above
        // the base, even for very saturated source fills.
        let min = *rgb.iter().min().unwrap();
        let range = rgb.iter().max().unwrap() - min;
        std::array::from_fn(|i| {
            self.page[i] + 4 + ((u16::from(rgb[i] - min) * 20) / (u16::from(range) + 16)) as u8
        })
    }

    /// A highlight is a bright band with dark type, distinct from cell shading.
    pub fn marker(self, rgb: Rgb) -> Rgb {
        let min = *rgb.iter().min().unwrap();
        let range = rgb.iter().max().unwrap() - min;
        if range == 0 {
            return self.highlight;
        }
        let mut band = rgb.map(|c| 111 + (u16::from(c - min) * 135 / u16::from(range)) as u8);
        while contrast(band, self.page) < 3.2 || contrast(band, [40; 3]) < 4.5 {
            band = band.map(|c| c.saturating_add(5).min(246));
        }
        band
    }

    pub fn marked_ink(self, rgb: Rgb) -> Rgb {
        let max = *rgb.iter().max().unwrap();
        rgb.map(|c| 15 + (u16::from(c) * 25 / u16::from(max.max(1))) as u8)
    }
}

/// Preference file contains only a signed palette number. Negative means
/// white preview, with the absolute value identifying the last dark paper.
#[derive(Clone, Copy)]
pub enum Reader {
    Nosos,
    Wathaeq,
    Shara2e7,
}

impl Reader {
    fn path(self) -> Option<std::path::PathBuf> {
        let root = if cfg!(windows) {
            std::env::var_os("APPDATA").map(std::path::PathBuf::from)
        } else {
            std::env::var_os("XDG_CONFIG_HOME")
                .map(std::path::PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config"))
                })
        }?;
        Some(
            root.join("Maktab")
                .join(match self {
                    Self::Nosos => "Nosos",
                    Self::Wathaeq => "Wathaeq",
                    Self::Shara2e7 => "Shara2e7",
                })
                .join("page-view"),
        )
    }

    /// The choice this app kept by itself, if the user ever made one.
    fn kept(self) -> Option<i32> {
        self.path().and_then(|file| read_choice(&file))
    }

    /// What `app` kept by itself, to hand over to the Maktab-wide settings.
    /// The file stays for an older version of the app.
    #[cfg(feature = "settings")]
    pub fn kept_by(app: crate::App) -> crate::shared::Choices {
        let kept = kept_in(app.title(), |name| std::env::var_os(name));
        crate::shared::Choices {
            dark_page: kept.and_then(|i| crate::shared::DarkPage::from_number(i.abs())),
            dark_pages: kept.map(|i| i > 0),
            ..Default::default()
        }
    }

    /// The Maktab-wide choice where the app uses the shared settings.
    pub fn load(self) -> i32 {
        #[cfg(feature = "settings")]
        if let Some(look) = crate::settings::look() {
            return look.page;
        }
        self.kept().unwrap_or(-1)
    }

    pub fn remember(self, choice: i32) {
        #[cfg(feature = "settings")]
        if crate::settings::active() {
            crate::settings::choose_page(choice);
            return;
        }
        if let Some(path) = self.path()
            && let Some(dir) = path.parent()
        {
            let _ = std::fs::create_dir_all(dir);
            let _ = std::fs::write(path, choice.to_string());
        }
    }
}

fn read_choice(file: &std::path::Path) -> Option<i32> {
    let choice: i32 = std::fs::read_to_string(file).ok()?.trim().parse().ok()?;
    choice.checked_abs().and_then(theme).map(|_| choice)
}

/// The page choice an app kept by itself. Apps that delete their data with one
/// folder keep it in that folder, others where [`Reader::remember`] does. The
/// app's folder comes first: a file left in the other one is older.
#[cfg(feature = "settings")]
fn kept_in(app: &str, var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<i32> {
    let var = |name: &str| {
        var(name)
            .map(std::path::PathBuf::from)
            .filter(|folder| folder.is_absolute())
    };
    let home = |inside: &str| var("HOME").map(|home| home.join(inside));
    let old = if cfg!(windows) {
        var("APPDATA")
    } else {
        var("XDG_CONFIG_HOME").or_else(|| home(".config"))
    };
    let own = if cfg!(windows) {
        [var("LOCALAPPDATA"), None]
    } else if cfg!(target_os = "macos") {
        [home("Library/Application Support"), None]
    } else {
        // Jadawel and Shara2e7 keep their data in the first, Nosos in the second.
        [
            var("XDG_DATA_HOME").or_else(|| home(".local/share")),
            var("XDG_STATE_HOME").or_else(|| home(".local/state")),
        ]
    };
    own.into_iter()
        .chain([old.map(|folder| folder.join("Maktab"))])
        .flatten()
        .find_map(|folder| read_choice(&folder.join(app).join("page-view")))
}

/// Whether `text`, typed with Shift, comes from the 9 key: the page shortcut
/// is Ctrl+Shift+9, and Slint only tells what was typed. Arabic keyboards, 101
/// and 102, type ")" there and "(" with the 0; English ones the other way
/// round. `rtl` is the language of the app, for systems that do not tell which
/// key types a character.
pub fn is_nine(text: &str, rtl: bool) -> bool {
    is_nine_on(text, rtl, key_of)
}

fn is_nine_on(text: &str, rtl: bool, key_of: impl Fn(char) -> Option<u8>) -> bool {
    match text {
        "9" | "٩" => true,
        "(" => key_of('(').is_none_or(|key| key == b'9'),
        ")" => key_of(')').map_or(rtl, |key| key == b'9'),
        _ => false,
    }
}

/// The key that types `c` on the keyboard in use, as a Windows virtual key:
/// the digit itself for the digit row.
#[cfg(windows)]
fn key_of(c: char) -> Option<u8> {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn VkKeyScanW(ch: u16) -> i16;
    }
    // SAFETY: takes a character and only looks at this thread's layout.
    let [key, _held] = unsafe { VkKeyScanW(u16::try_from(c).ok()?) }.to_le_bytes();
    // Both bytes are 0xff when no key types it.
    (key != 0xff).then_some(key)
}

#[cfg(not(windows))]
fn key_of(_: char) -> Option<u8> {
    None
}

/// Bind the generated Slint types from the host. Only the app window owns
/// these settings. The host's document and export sessions never receive them.
#[cfg(feature = "slint")]
#[macro_export]
macro_rules! install_page_view {
    ($window:expr, $reader:ident, $types:path) => {{
        use slint::{ComponentHandle as _, Model as _};
        use types::{PageSample, PageView, PaletteItem};
        use $crate::paper::{Reader, THEMES};
        use $types as types;
        let reader = Reader::$reader;
        let view = $window.global::<PageView>();
        let color = |[r, g, b]: [u8; 3]| slint::Color::from_rgb_u8(r, g, b);
        view.set_samples(
            std::rc::Rc::new(slint::VecModel::from(
                THEMES
                    .map(|p| PageSample {
                        name: p.name.into(),
                        arabic: p.arabic.into(),
                        page: color(p.page),
                        ink: color(p.text),
                        selection: color(p.selection),
                        highlight: color(p.highlight),
                        edge: color(p.edge),
                    })
                    .to_vec(),
            ))
            .into(),
        );
        let shortcut = if cfg!(target_os = "macos") {
            "⌘⇧9"
        } else {
            "Ctrl+Shift+9"
        };
        view.set_shortcut(shortcut.into());
        view.set_choice(reader.load());
        let pdf = matches!(reader, Reader::Wathaeq);
        view.set_pdf(pdf);
        view.on_remember(move |id| reader.remember(id));
        view.on_is_nine(|text, rtl| $crate::paper::is_nine(&text, rtl));
        view.on_commands(move |base, query, active| {
            let mut rows = base.iter().collect::<Vec<_>>();
            let mut add = |id, ar: &str, en: &str, keys: &str| {
                if $crate::commands::matches(&query, &[ar, en, keys]) {
                    rows.push(PaletteItem {
                        id,
                        ar: ar.into(),
                        en: en.into(),
                        keys: keys.into(),
                    });
                }
            };
            if active {
                add(9100, "صفحة بيضاء", "White page", shortcut);
            } else {
                add(9100, "صفحة داكنة", "Dark page", shortcut);
            }
            for (i, p) in THEMES.iter().enumerate() {
                add(9101 + i as i32, p.arabic, p.name, "");
            }
            if pdf {
                add(9104, "تطبيق على كل الصفحات", "Apply to all pages", "");
            }
            std::rc::Rc::new(slint::VecModel::from(rows)).into()
        });
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn navy_saturation_changes_gradually() {
        for paper in THEMES {
            let first = paper.ink([26, 41, 64]);
            let second = paper.ink([31, 41, 55]);
            for i in 0..3 {
                assert!(first[i].abs_diff(second[i]) <= 6);
            }
            assert!(first[2] - first[0] <= 16);
            let navy = |n: u8| paper.ink([26, 26 + n * 2 / 5, 26 + n]);
            for n in 20..=120 {
                let (a, b) = (navy(n), navy(n + 1));
                for i in 0..3 {
                    assert!(a[i].abs_diff(b[i]) <= 3, "{n}: {a:?} {b:?}");
                }
            }
        }
    }

    /// A profile with nothing in it, for one test.
    #[cfg(feature = "settings")]
    struct Profile(std::path::PathBuf);

    #[cfg(feature = "settings")]
    impl Profile {
        fn new(name: &str) -> Self {
            let id = std::process::id();
            let root = std::env::temp_dir().join(format!("maktab-page-kept-{name}-{id}"));
            let _ = std::fs::remove_dir_all(&root);
            Self(root)
        }

        fn write(&self, folder: &str, text: &str) {
            let folder = self.0.join(folder);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("page-view"), text).unwrap();
        }

        /// The folders an app has without the variables of Linux.
        fn var(&self, name: &str) -> Option<std::ffi::OsString> {
            let inside = match name {
                "HOME" => "",
                "APPDATA" => ".config",
                "LOCALAPPDATA" => "local",
                _ => return None,
            };
            Some(self.0.join(inside).into_os_string())
        }
    }

    #[cfg(feature = "settings")]
    impl Drop for Profile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The page `app` kept is found in the old place and in its own folder,
    /// and the one in its own folder is newer.
    #[cfg(feature = "settings")]
    fn found_in_both_places_newer_first(app: crate::App) {
        let app = app.title();
        let profile = Profile::new(app);
        let kept = || kept_in(app, |name| profile.var(name));
        let own: &[&str] = if cfg!(windows) {
            &["local"]
        } else if cfg!(target_os = "macos") {
            &["Library/Application Support"]
        } else {
            &[".local/state", ".local/share"]
        };
        assert_eq!(kept(), None, "{app}: nothing kept");
        for folder in own {
            let folder = format!("{folder}/{app}");
            profile.write(&folder, "3");
            assert_eq!(kept(), Some(3), "{app}: only in {folder}");
            std::fs::remove_dir_all(profile.0.join(folder)).unwrap();
        }
        profile.write(&format!(".config/Maktab/{app}"), "-2");
        assert_eq!(kept(), Some(-2), "{app}: only in the old place");
        for (folder, choice) in own.iter().zip([3, -1]) {
            let folder = format!("{folder}/{app}");
            let before = kept();
            profile.write(&folder, "?");
            assert_eq!(kept(), before, "{app}: a damaged file is no choice");
            profile.write(&folder, &choice.to_string());
            assert_eq!(kept(), Some(choice), "{app}: {folder} first");
        }
    }

    #[cfg(feature = "settings")]
    #[test]
    fn the_page_nosos_kept_is_found() {
        found_in_both_places_newer_first(crate::App::Nosos);
    }

    #[cfg(feature = "settings")]
    #[test]
    fn the_page_jadawel_kept_is_found() {
        found_in_both_places_newer_first(crate::App::Jadawel);
    }

    #[cfg(feature = "settings")]
    #[test]
    fn the_page_shara2e7_kept_is_found() {
        found_in_both_places_newer_first(crate::App::Shara2e7);
    }

    #[cfg(feature = "settings")]
    #[test]
    fn the_page_wathaeq_kept_is_found() {
        found_in_both_places_newer_first(crate::App::Wathaeq);
    }

    #[cfg(feature = "settings")]
    #[test]
    fn the_page_rosoom_kept_is_found() {
        found_in_both_places_newer_first(crate::App::Rosoom);
    }

    #[cfg(feature = "settings")]
    #[test]
    fn only_the_apps_own_page_in_a_real_folder_counts() {
        let profile = Profile::new("folders");
        if cfg!(all(unix, not(target_os = "macos"))) {
            for (name, folder, choice) in
                [("XDG_DATA_HOME", "data", 2), ("XDG_STATE_HOME", "state", 1)]
            {
                profile.write(&format!("{folder}/Nosos"), &choice.to_string());
                let set = |var: &str| (var == name).then(|| profile.0.join(folder).into());
                assert_eq!(kept_in("Nosos", set), Some(choice), "{name}");
            }
        }
        // Another app's file, a relative folder and no folder at all are no choice.
        profile.write(".config/Maktab/Nosos", "2");
        assert_eq!(kept_in("Shara2e7", |name| profile.var(name)), None);
        assert_eq!(kept_in("Nosos", |_| Some("relative".into())), None);
        assert_eq!(kept_in("Nosos", |_| None), None);
    }

    #[test]
    fn the_nine_key_is_known_on_every_keyboard() {
        // What Shift types on the 9 and the 0, from the system's own tables.
        let english = |c| Some(if c == '(' { b'9' } else { b'0' });
        let arabic = |c| Some(if c == ')' { b'9' } else { b'0' });
        for rtl in [false, true] {
            for digit in ["9", "٩"] {
                assert!(is_nine_on(digit, rtl, english) && is_nine_on(digit, rtl, arabic));
            }
            assert!(is_nine_on("(", rtl, english) && !is_nine_on(")", rtl, english));
            assert!(is_nine_on(")", rtl, arabic) && !is_nine_on("(", rtl, arabic));
            // A system that does not tell: "(" as always, ")" in Arabic.
            assert!(is_nine_on("(", rtl, |_| None));
            assert_eq!(is_nine_on(")", rtl, |_| None), rtl);
            assert!(!is_nine_on("0", rtl, english) && !is_nine_on("", rtl, arabic));
        }
    }

    #[test]
    fn contrast_and_authored_hues() {
        for paper in THEMES {
            assert_eq!(paper.coverage(0), paper.text);
            assert_eq!(paper.coverage(255), paper.page);
            assert!(contrast(paper.text, paper.page) >= 7.);
            assert!(contrast(paper.edge, paper.page) >= 3.);
            assert!(contrast(paper.link, paper.page) >= 4.5);
            assert!(contrast(paper.text, paper.selection) >= 4.5);
            let markers = [[255, 238, 110], [0, 255, 0], [255, 90, 180], [0, 80, 255]];
            for rgb in markers {
                let band = paper.marker(rgb);
                assert!(contrast(band, paper.page) >= 3.);
                assert!(contrast(paper.marked_ink([0; 3]), band) >= 4.5);
                assert!(contrast(paper.marked_ink([25, 89, 222]), band) >= 4.5);
                for i in 0..3 {
                    let j = (i + 1) % 3;
                    assert_eq!(rgb[i].cmp(&rgb[j]), band[i].cmp(&band[j]));
                }
            }
            let body = paper.ink([31, 43, 56]);
            let link = paper.ink([26, 69, 192]);
            assert!(contrast(body, paper.page) >= 7.);
            assert!(contrast(link, paper.page) >= 4.5);
            assert!(body[2].abs_diff(body[0]) <= 10);
            assert!(link[2] >= link[0] + 85 && link[1] > link[0]);
            assert!(body[0].abs_diff(link[0]) >= 55);
            let headings = [
                [20, 39, 69],
                [113, 17, 29],
                [18, 85, 40],
                [82, 25, 111],
                [113, 65, 29],
                [20, 45, 80],
            ];
            let pale = [
                [230, 240, 255],
                [255, 231, 235],
                [225, 251, 238],
                [240, 229, 254],
                [250, 236, 222],
                [220, 238, 255],
            ];
            let inks = headings.map(|rgb| paper.ink(rgb));
            let shades = pale.map(|rgb| paper.shading(rgb));
            for i in 0..headings.len() {
                assert!(!inks[..i].contains(&inks[i]));
                assert!(!shades[..i].contains(&shades[i]));
                for j in 0..3 {
                    let k = (j + 1) % 3;
                    assert_eq!(
                        headings[i][j].cmp(&headings[i][k]),
                        inks[i][j].cmp(&inks[i][k])
                    );
                }
                assert!(contrast(inks[i], paper.page) >= 4.5);
                for bg in shades {
                    assert!(luminance(bg) > luminance(paper.page));
                    assert!(contrast(inks[i], bg) >= 4.5);
                }
            }
        }
    }
}
