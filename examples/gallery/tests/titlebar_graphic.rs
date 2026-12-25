// SPDX-License-Identifier: MPL-2.0
//! The picture behind the title bars, measured on the pixels the software
//! renderer draws: where it repeats, how it mirrors, that nothing changes
//! without one, and that everything on the bars stays readable.
//!
//! The picture is `test_picture`: pure black and pure white, asked for at full
//! strength, with each suite accent as the tint. No other picture can make a
//! bar darker or lighter. Only a `cover` can: those are measured with a plain
//! picture made here and with every cashmere of the kit.
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use maktab_kit::graphic::check_cover;
use maktab_kit_gallery::{
    Accents, BarGraphic, BareedTheme, GraphicSample, KitText, MaktabHelp, MaktabSettings,
    PageSample, PageView, TEST_TILE, Tokens, test_picture,
};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{
    Key, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
};
use slint::{Color, ComponentHandle, LogicalPosition, Model, Rgb8Pixel, SharedString};
use std::path::{Path, PathBuf};
use std::{cell::RefCell, rc::Rc};

const WIDTH: u32 = 1100;
const HEIGHT: u32 = 160;
/// Where each bar starts. Their first two rows have nothing but the picture.
const BARS: [f32; 3] = [0., 40., 78.];
/// The apps with a cashmere, in the order of `Suite.apps` from 1.
const APPS: [&str; 6] = [
    "nosos", "jadawel", "shara2e7", "wathaeq", "rosoom", "bareed",
];

struct Headless(Rc<MinimalSoftwareWindow>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

struct Bed {
    window: Rc<MinimalSoftwareWindow>,
    ui: GraphicSample,
}

fn bed(buffer: RepaintBufferType, scale: f32) -> Bed {
    let window = MinimalSoftwareWindow::new(buffer);
    slint::platform::set_platform(Box::new(Headless(window.clone()))).unwrap();
    let ui = GraphicSample::new().unwrap();
    ui.show().unwrap();
    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: scale,
    });
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    let bed = Bed { window, ui };
    bed.resize(WIDTH as f32 * scale);
    bed.look(false, false);
    bed.ui.global::<Tokens>().set_reduced_motion(true);
    bed
}

/// Two mirrored test pictures and a tint, as strong as they get.
fn strongest(tint: Color) -> BarGraphic {
    BarGraphic {
        picture: test_picture(false),
        picture_rtl: test_picture(true),
        tile_width: TEST_TILE,
        strength: 1.,
        tint,
        tint_strength: 1.,
        ..Default::default()
    }
}

/// A cover of an app's own: grey-blue, with grain. Measured as the README says.
fn neutral(dark: bool) -> BarGraphic {
    let base: [u8; 3] = if dark { [53, 72, 88] } else { [184, 192, 200] };
    let mut pixels = slint::SharedPixelBuffer::<Rgb8Pixel>::new(400, 80);
    let mut seed = 7_u32;
    for pixel in pixels.make_mut_slice() {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        let grain = (seed >> 16) as u8 % 29;
        *pixel = base.map(|v| v - 14 + grain).into();
    }
    let picture = slint::Image::from_rgb8(pixels);
    check_cover(&picture, dark).unwrap();
    BarGraphic {
        picture,
        tile_width: 200.,
        cover: true,
        ..Default::default()
    }
}

/// The picture a bar takes on a screen with this scale.
fn picture_at(graphic: &BarGraphic, scale: f32) -> slint::Image {
    let mut larger = [
        (1_f32, &graphic.picture),
        (1.25, &graphic.picture_125),
        (1.5, &graphic.picture_150),
        (1.75, &graphic.picture_175),
        (2., &graphic.picture_200),
    ]
    .into_iter()
    .filter(|(_, picture)| picture.size().width > 0);
    let enough = larger.clone().find(|(made_for, _)| *made_for >= scale);
    enough.or(larger.next_back()).expect("a picture").1.clone()
}

/// The darkest and the lightest pixel anywhere behind each bar. Of a cover,
/// that of its whole picture: words may lie on any of it.
fn grounds(graphic: &BarGraphic, drawn: &Picture) -> [[Rgb8Pixel; 2]; 3] {
    if !graphic.cover {
        return BARS.map(|bar| extremes(drawn.line(bar).iter().copied()));
    }
    let picture = picture_at(graphic, drawn.scale).to_rgba8();
    let picture = picture.expect("the cover is read");
    let pixels = picture.as_slice().iter();
    [extremes(pixels.map(|p| Rgb8Pixel::new(p.r, p.g, p.b))); 3]
}

#[derive(PartialEq)]
struct Picture {
    pixels: Vec<Rgb8Pixel>,
    width: usize,
    scale: f32,
}

impl Picture {
    /// The pixel at this logical place.
    fn at(&self, x: f32, y: f32) -> Rgb8Pixel {
        self.pixels[(y * self.scale) as usize * self.width + (x * self.scale) as usize]
    }

    /// The pixels between these logical places.
    fn inside(&self, [l, t, r, b]: [f32; 4]) -> impl Iterator<Item = Rgb8Pixel> {
        let [l, t, r, b] = [l, t, r, b].map(|v| (v * self.scale) as usize);
        (t..b).flat_map(move |y| {
            self.pixels[y * self.width + l..y * self.width + r]
                .iter()
                .copied()
        })
    }

    /// One line of a bar's own background, from its first two rows.
    fn line(&self, bar: f32) -> &[Rgb8Pixel] {
        let start = ((bar + 1.) * self.scale) as usize * self.width;
        &self.pixels[start..start + self.width]
    }
}

impl Bed {
    fn resize(&self, physical_width: f32) {
        let height = HEIGHT as f32 * self.window.scale_factor();
        self.window.set_size(slint::PhysicalSize::new(
            physical_width as u32,
            height as u32,
        ));
    }

    fn look(&self, rtl: bool, dark: bool) {
        let (tokens, theme) = (self.ui.global::<Tokens>(), self.ui.global::<BareedTheme>());
        tokens.set_rtl(rtl);
        tokens.set_dark(dark);
        theme.set_rtl(rtl);
        theme.set_dark(dark);
    }

    fn draw(&self) -> Picture {
        slint::platform::update_timers_and_animations();
        let size = self.window.size();
        let width = size.width as usize;
        let mut pixels = vec![Rgb8Pixel::default(); width * size.height as usize];
        self.window.request_redraw();
        self.window.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, width);
        });
        Picture {
            pixels,
            width,
            scale: self.window.scale_factor(),
        }
    }

    /// Left, top, right and bottom of the element with this name in the bar
    /// that starts at `bar`.
    fn rect(&self, bar: f32, label: &str) -> [f32; 4] {
        let mut found: Vec<_> = ElementHandle::find_by_accessible_label(&self.ui, label)
            .filter(|e| (bar..bar + 38.).contains(&e.absolute_position().y))
            .collect();
        // The words in a button have its name too.
        if found.len() > 1 {
            found.retain(|e| e.accessible_role() == Some(AccessibleRole::Button));
        }
        assert_eq!(found.len(), 1, "one {label:?} in the bar at {bar}");
        let (p, s) = (found[0].absolute_position(), found[0].size());
        [p.x, p.y, p.x + s.width, p.y + s.height]
    }

    fn point(&self, x: f32, y: f32) {
        self.window.dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x, y),
        });
    }

    fn press(&self, x: f32, y: f32) {
        self.point(x, y);
        self.window.dispatch_event(WindowEvent::PointerPressed {
            position: LogicalPosition::new(x, y),
            button: PointerEventButton::Left,
        });
    }

    fn release(&self, x: f32, y: f32) {
        self.window.dispatch_event(WindowEvent::PointerReleased {
            position: LogicalPosition::new(x, y),
            button: PointerEventButton::Left,
        });
    }

    /// Click the middle of this place.
    fn click(&self, [l, t, r, b]: [f32; 4]) {
        let (x, y) = ((l + r) / 2., (t + b) / 2.);
        self.press(x, y);
        self.release(x, y);
    }

    fn key(&self, text: impl Into<SharedString>) {
        let text = text.into();
        self.window
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        self.window
            .dispatch_event(WindowEvent::KeyReleased { text });
    }
}

fn luminance(p: Rgb8Pixel) -> f64 {
    let part = |v: u8| {
        let v = f64::from(v) / 255.;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * part(p.r) + 0.7152 * part(p.g) + 0.0722 * part(p.b)
}

fn contrast(a: Rgb8Pixel, b: Rgb8Pixel) -> f64 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// The darkest and the lightest of these pixels.
fn extremes(pixels: impl Iterator<Item = Rgb8Pixel>) -> [Rgb8Pixel; 2] {
    let all: Vec<_> = pixels.collect();
    let by = |a: &&Rgb8Pixel, b: &&Rgb8Pixel| luminance(**a).total_cmp(&luminance(**b));
    [
        *all.iter().min_by(by).unwrap(),
        *all.iter().max_by(by).unwrap(),
    ]
}

/// The least contrast of `ink` with any of `grounds`.
fn least(ink: Rgb8Pixel, grounds: [Rgb8Pixel; 2]) -> f64 {
    contrast(ink, grounds[0]).min(contrast(ink, grounds[1]))
}

#[test]
fn a_bar_without_a_graphic_is_as_it_was() {
    let bed = bed(RepaintBufferType::NewBuffer, 1.);
    let tokens = bed.ui.global::<Tokens>();
    let accent = bed.ui.global::<Accents>().get_rosoom();
    for (rtl, dark, document) in [
        (false, false, false),
        (true, true, false),
        (false, true, true),
        (true, false, true),
    ] {
        let case = format!("{rtl} {dark} {document}");
        bed.look(rtl, dark);
        tokens.set_document_chrome(document);
        bed.ui.set_graphic(BarGraphic::default());
        let plain = bed.draw();
        // The bar's own colour, from end to end.
        let line = plain.line(BARS[0]);
        assert!(line.iter().all(|p| *p == line[0]));

        // A picture alone draws nothing: the app says how strong it is. A cover
        // without a picture is none.
        for nothing in [
            BarGraphic {
                strength: 0.,
                tint_strength: 0.,
                ..strongest(accent)
            },
            BarGraphic {
                cover: true,
                tint: accent,
                tint_strength: 1.,
                ..Default::default()
            },
        ] {
            bed.ui.set_graphic(nothing);
            assert!(plain == bed.draw(), "nothing to show, {case}");
        }

        // Dark document windows show it as all others do; the one switch turns
        // every graphic off, down to the last pixel.
        for graphic in [strongest(accent), bed.ui.invoke_cashmere(1, dark)] {
            bed.ui.set_graphic(graphic);
            let with = bed.draw();
            for bar in BARS {
                assert!(with.line(bar) != plain.line(bar), "bar {bar}, {case}");
            }
            tokens.set_bar_graphics(false);
            assert!(plain == bed.draw(), "switched off, {case}");
            tokens.set_bar_graphics(true);
            assert!(with == bed.draw(), "switched on again, {case}");
        }
    }
}

/// The picture of a cover, for the right theme and scale, pixel for pixel, from
/// the start edge and not mirrored.
#[test]
fn a_cover_shows_as_it_is() {
    let bed = bed(RepaintBufferType::NewBuffer, 1.);
    // 1.1 takes the picture for 1.25.
    for (scale, made_for) in [
        (1_f32, 1_f32),
        (1.1, 1.25),
        (1.25, 1.25),
        (1.5, 1.5),
        (1.75, 1.75),
        (2., 2.),
        (2.5, 2.),
    ] {
        bed.window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        for (app, rtl, dark) in [(1, false, false), (4, true, true), (6, true, false)] {
            bed.look(rtl, dark);
            let cloth = bed.ui.invoke_cashmere(app, dark);
            let picture = picture_at(&cloth, scale).to_rgba8();
            let picture = picture.expect("the cloth is read");
            let size = (picture.width(), picture.height());
            let logical = |v: f32| (v * made_for) as u32;
            assert_eq!(size, (logical(2000.), logical(40.)), "scale {scale}");
            // A tint does not reach a cover, nor does its strength.
            bed.ui.set_graphic(BarGraphic {
                tint: Color::from_rgb_u8(255, 0, 0),
                tint_strength: 1.,
                strength: 0.1,
                ..cloth
            });
            // Wider than the cloth, which goes on without a seam.
            bed.resize((2300. * scale).round());
            let drawn = bed.draw();
            if scale != made_for {
                continue;
            }
            let row = (scale as u32 * picture.width()) as usize;
            let cloth = &picture.as_slice()[row..row + picture.width() as usize];
            for bar in &BARS[..2] {
                let line = drawn.line(*bar);
                let from = if rtl { cloth.len() * 2 - line.len() } else { 0 };
                let same = line.iter().enumerate().all(|(x, p)| {
                    let q = cloth[(from + x) % cloth.len()];
                    (p.r, p.g, p.b) == (q.r, q.g, q.b)
                });
                assert!(same, "app {app}, scale {scale}, rtl {rtl}, bar {bar}");
            }
        }
    }
}

fn cashmere_folder() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ui/cashmere")
}

/// Every cloth the kit has, at every scale.
#[test]
fn every_cashmere_can_be_read_on() {
    for app in APPS {
        for (theme, dark) in [("light", false), ("dark", true)] {
            for scale in [100, 125, 150, 175, 200] {
                let name = format!("{app}-{theme}-{scale}.jpg");
                let picture = slint::Image::load_from_path(&cashmere_folder().join(&name))
                    .unwrap_or_else(|_| panic!("{name} is read"));
                let size = picture.size();
                assert_eq!((size.width, size.height), (20 * scale, 2 * scale / 5));
                match check_cover(&picture, dark) {
                    Ok(has) => println!("{name}: {has:?}"),
                    Err(why) => panic!("{name}: {why}"),
                }
            }
        }
    }
}

/// `check_cover` measures the colours the bars have.
#[test]
fn the_measured_inks_are_the_drawn_ones() {
    let bed = bed(RepaintBufferType::NewBuffer, 1.);
    bed.ui.set_graphic(neutral(false));
    for dark in [false, true] {
        bed.look(false, dark);
        let inks = maktab_kit::graphic::inks(dark);
        let measured = [
            inks.ink,
            inks.border,
            inks.saved,
            inks.unsaved,
            // Quiet icons, focus rings and titles.
            inks.ink,
            inks.ink,
            inks.ink,
        ];
        let drawn: Vec<_> = bed.ui.get_inks().iter().collect();
        assert_eq!(
            drawn,
            measured.map(|[r, g, b]| Color::from_rgb_u8(r, g, b)),
            "dark {dark}"
        );
    }
}

/// An app that imports one cashmere has no other in it. `build.rs` compiled
/// such an app.
#[test]
fn an_app_has_only_its_own_cashmere() {
    let code = include_str!(concat!(env!("OUT_DIR"), "/one-cashmere.rs"));
    let mut found: Vec<_> = code
        .split('"')
        .filter(|text| text.ends_with(".jpg"))
        .map(|path| path.rsplit(['/', '\\']).next().unwrap())
        .collect();
    found.sort_unstable();
    found.dedup();
    assert_eq!(found.len(), 10, "two themes at five scales: {found:?}");
    assert!(found.iter().all(|n| n.starts_with("nosos-")), "{found:?}");

    // The other files are alike, and have a size an app can carry.
    for app in APPS {
        let source = std::fs::read_to_string(cashmere_folder().join(format!("{app}.slint")));
        let source = source.expect("the app's cashmere");
        let pictures: Vec<_> = source
            .split('"')
            .filter(|text| text.ends_with(".jpg"))
            .collect();
        assert_eq!(pictures.len(), 10, "{app}: {pictures:?}");
        let mut bytes = 0;
        for picture in pictures {
            assert!(picture.starts_with(&format!("{app}-")), "{app}: {picture}");
            let file = std::fs::metadata(cashmere_folder().join(picture));
            bytes += file.expect("the picture").len();
        }
        println!("{app}: {} KB", bytes / 1000);
        assert!(bytes < 1_500_000, "{app} grows by {bytes} bytes");
    }
}

#[test]
fn the_picture_repeats_without_a_seam_from_the_start_edge() {
    let bed = bed(RepaintBufferType::NewBuffer, 1.);
    // 50 is no whole number of pixels at 1.25 and 1.5: it is rounded.
    for (scale, tile) in [
        (1., 64.),
        (1.25, 64.),
        (1.25, 50.),
        (1.5, 64.),
        (1.5, 33.),
        (1.75, 50.),
        (2., 64.),
    ] {
        bed.window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        bed.ui.set_graphic(BarGraphic {
            tile_width: tile,
            ..strongest(Color::from_rgb_u8(0, 0, 0))
        });
        let period = (tile * scale).round() as usize;
        for rtl in [false, true] {
            bed.look(rtl, false);
            let width = 1100. * scale;
            bed.resize(width);
            let (narrow, start) = (bed.draw(), |line: &[Rgb8Pixel], n: usize| {
                if rtl {
                    line[line.len() - n..].to_vec()
                } else {
                    line[..n].to_vec()
                }
            });
            bed.resize(width + 1.);
            let wide = bed.draw();
            for bar in BARS {
                let line = narrow.line(bar);
                assert!(line.iter().any(|p| *p != line[0]), "drawn");
                let repeats = line.iter().zip(&line[period..]).all(|(a, b)| a == b);
                assert!(repeats, "scale {scale}, tile {tile}, rtl {rtl}, bar {bar}");
                // Nothing moves while the window gets wider.
                assert!(
                    start(wide.line(bar), line.len()) == line,
                    "still, scale {scale}, tile {tile}, rtl {rtl}, bar {bar}"
                );
            }
        }
    }
}

#[test]
fn right_to_left_takes_the_mirrored_picture() {
    let bed = bed(RepaintBufferType::NewBuffer, 2.);
    let both = strongest(Color::from_rgb_u8(0, 0, 0));
    for stretched in [false, true] {
        let mut lines = Vec::new();
        for (rtl, mirrored) in [(false, true), (true, true), (true, false)] {
            bed.look(rtl, true);
            let mut graphic = both.clone();
            graphic.stretched = stretched;
            if !mirrored {
                graphic.picture_rtl = slint::Image::default();
            }
            bed.ui.set_graphic(graphic);
            let drawn = bed.draw();
            // Both rows that have nothing but the picture. In one line alone the
            // slanted stripes can happen to look the same from either side.
            lines.push(BARS.map(|bar| {
                let row = |n: usize| {
                    let start = ((bar * drawn.scale) as usize + n) * drawn.width;
                    drawn.pixels[start..start + drawn.width].to_vec()
                };
                [0, 1, 2, 3].map(row)
            }));
        }
        for bar in 0..BARS.len() {
            // The share of pixels that are not those of left to right, turned.
            let wrong = |rows: &[Vec<Rgb8Pixel>; 4]| {
                let pairs = rows.iter().zip(&lines[0][bar]);
                let wrong: usize = pairs
                    .map(|(row, ltr)| row.iter().zip(ltr.iter().rev()))
                    .map(|pairs| pairs.filter(|(a, b)| a != b).count())
                    .sum();
                wrong as f32 / (4 * rows[0].len()) as f32
            };
            // Stretched, each of the 17 edges of stripes in a line of 2200 pixels
            // can fall on either of two pixels: 0.8%.
            let most = if stretched { 0.008 } else { 0. };
            let mirrored = wrong(&lines[1][bar]);
            assert!(
                mirrored <= most,
                "mirrored: {mirrored} of it is wrong, bar {bar}, stretched {stretched}"
            );
            let other = wrong(&lines[2][bar]);
            assert!(
                other > 0.1,
                "not mirrored: only {other} differs, bar {bar}, stretched {stretched}"
            );
        }
    }
}

/// Everything on the bars, for each suite accent, with the pointer elsewhere, on
/// a button and pressing it.
fn readable(dark: bool, document: bool, cover: bool) {
    let bed = bed(RepaintBufferType::NewBuffer, 2.);
    let (ui, tokens) = (&bed.ui, bed.ui.global::<Tokens>());
    tokens.set_document_chrome(document);
    let accents = ui.global::<Accents>();
    let accents = [
        accents.get_maktab(),
        accents.get_nosos(),
        accents.get_jadawel(),
        accents.get_shara2e7(),
        accents.get_wathaeq(),
        accents.get_rosoom(),
        accents.get_bareed(),
    ];
    for (i, accent) in accents.into_iter().enumerate() {
        let rtl = i % 2 == 1;
        bed.look(rtl, dark);
        tokens.set_accent(accent);
        let graphics = if !cover {
            [0., 1.]
                .map(|tint_strength| BarGraphic {
                    tint_strength,
                    ..strongest(accent)
                })
                .to_vec()
        } else if i == 0 {
            // Maktab has no cashmere.
            vec![neutral(dark)]
        } else {
            vec![ui.invoke_cashmere(i as i32, dark)]
        };
        for (n, graphic) in graphics.into_iter().enumerate() {
            ui.set_graphic(graphic.clone());
            let case = format!("accent {i}, graphic {n}, cover {cover}, {dark} {document}");
            // The ink in this place: what is furthest from the bar.
            let ink = |drawn: &Picture, [l, t, r, b]: [f32; 4], inset: f32| {
                let place = [l + inset, t + inset, r - inset, b - inset];
                extremes(drawn.inside(place))[usize::from(dark)]
            };
            let check = |what: &str, ink, grounds, need: f64| {
                let has = least(ink, grounds);
                assert!(has >= need, "{what}: {has:.2} of {need}, {case}");
            };
            let t = ui.global::<KitText>();
            let title = format!(
                "{}: {}",
                t.get_document_title(),
                if rtl {
                    "تقرير المبيعات.docx"
                } else {
                    "Sales report.docx"
                }
            );
            let own = |ar: &'static str, en: &'static str| if rtl { ar } else { en };

            ui.set_saved(true);
            bed.point(550., 150.);
            let drawn = bed.draw();
            for bar in BARS {
                let [dark, light] = extremes(drawn.line(bar).iter().copied());
                let least = if cover { 1.02 } else { 1.2 };
                assert!(contrast(dark, light) > least, "the picture shows, {case}");
            }
            let grounds = grounds(&graphic, &drawn);
            // Text on the picture.
            check(
                "title",
                ink(&drawn, bed.rect(BARS[0], &title), 0.),
                grounds[0],
                4.5,
            );
            let sync = bed.rect(BARS[1], own("مزامنة", "Sync"));
            check("text button", ink(&drawn, sync, 3.), grounds[1], 4.5);
            let name = bed.rect(BARS[1], own("نصوص", "Nosos"));
            check("name", ink(&drawn, name, 0.), grounds[1], 4.5);
            let words = bed.rect(BARS[2], own("شريط التطبيق نفسه", "The app's own bar"));
            check("own text", ink(&drawn, words, 0.), grounds[2], 4.5);
            // Icons on the picture.
            for (bar, label) in [
                (0, t.get_save_hint()),
                (0, t.get_theme_hint()),
                (0, t.get_language_hint()),
                (0, t.get_minimize()),
                (0, t.get_maximize()),
                (0, t.get_close()),
                (0, t.get_saved()),
                (1, own("تصغير", "Minimize").into()),
                (1, own("تكبير أو استعادة", "Maximize or restore").into()),
                (1, own("إغلاق", "Close").into()),
                (2, "Own button".into()),
                (2, "Delete".into()),
            ] {
                let place = bed.rect(BARS[bar], &label);
                check(&label, ink(&drawn, place, 0.), grounds[bar], 3.);
            }
            ui.set_saved(false);
            let unsaved = bed.draw();
            let place = bed.rect(BARS[0], &t.get_unsaved());
            check("unsaved", ink(&unsaved, place, 0.), grounds[0], 3.);

            // The command field: no picture in it, a border around it.
            let field = bed.rect(BARS[0], &t.get_command_field_label());
            let [l, top, r, b] = field;
            let inner = drawn.at(l + 5., top + 4.);
            let solid = drawn
                .inside([l + 8., top + 2., r - 8., top + 4.])
                .all(|p| p == inner);
            assert!(solid, "the field covers the picture, {case}");
            check("field text", ink(&drawn, field, 3.), [inner; 2], 4.5);
            let border = drawn.at(l + 0.5, (top + b) / 2.);
            check("field border", border, grounds[0], 3.);
            check("field border from inside", border, [inner; 2], 3.);

            // Under the pointer and pressed: a plate that covers the picture.
            for (bar, label) in [
                (0, t.get_save_hint()),
                (0, t.get_minimize()),
                (2, "Own button".into()),
                (2, "Delete".into()),
                (2, "Own page".into()),
                (1, own("تصغير", "Minimize").into()),
            ] {
                let place = bed.rect(BARS[bar], &label);
                let [l, top, r, b] = place;
                let (x, y) = ((l + r) / 2., (top + b) / 2.);
                bed.point(x, y);
                let hover = bed.draw();
                let position = LogicalPosition::new(x, y);
                let button = PointerEventButton::Left;
                bed.window
                    .dispatch_event(WindowEvent::PointerPressed { position, button });
                let pressed = bed.draw();
                bed.window
                    .dispatch_event(WindowEvent::PointerReleased { position, button });
                for (state, drawn) in [("hover", &hover), ("pressed", &pressed)] {
                    let what = format!("{label} {state}");
                    let plate = drawn.at(x, top + 3.);
                    let row = [l + 6., top + 2., r - 6., top + 4.];
                    assert!(
                        drawn.inside(row).all(|p| p == plate),
                        "{what} covers, {case}"
                    );
                    check(&what, ink(drawn, place, 3.), [plate; 2], 3.);
                    // The line around it.
                    check(&what, drawn.at(l + 0.5, y), grounds[bar], 3.);
                }
            }
            // A checked button is a plate that stands out from the picture, and
            // from one that is only under the pointer, with its icon on it.
            for label in ["Checked", "Checked delete"] {
                let [l, top, r, b] = bed.rect(BARS[2], label);
                let (x, y) = ((l + r) / 2., (top + b) / 2.);
                bed.point(550., 150.);
                let rest = bed.draw();
                bed.press(x, y);
                let pressed = bed.draw();
                bed.release(x, y);
                let hover = bed.draw();
                for (state, drawn) in [("rest", &rest), ("hover", &hover), ("pressed", &pressed)] {
                    let what = format!("{label} {state}");
                    let plate = drawn.at(x, top + 3.);
                    let row = [l + 6., top + 2., r - 6., top + 4.];
                    assert!(
                        drawn.inside(row).all(|p| p == plate),
                        "{what} covers, {case}"
                    );
                    check(&what, plate, grounds[2], 3.);
                    let icon = extremes(drawn.inside([l + 5., top + 5., r - 5., b - 5.]));
                    check(&what, icon[usize::from(!dark)], [plate; 2], 3.);
                }
                let [l, top, r, b] = bed.rect(BARS[2], "Own button");
                bed.point((l + r) / 2., (top + b) / 2.);
                let other = bed.draw().at((l + r) / 2., top + 3.);
                let plate = rest.at(x, bed.rect(BARS[2], label)[1] + 3.);
                check("checked and hovered differ", plate, [other; 2], 3.);
            }
            // The page button of an app's own bar: words on a plate.
            let [l, top, r, b] = bed.rect(BARS[2], "Own page");
            let plate = drawn.at((l + r) / 2., top + 3.);
            let words = ink(&drawn, [l, top, r, b], 3.);
            check("own page button", words, [plate; 2], 4.5);
            let line = drawn.at(l + 0.5, (top + b) / 2.);
            check("line around it", line, grounds[2], 3.);
            // The white cross on the red close button.
            let [l, top, r, b] = bed.rect(BARS[0], &t.get_close());
            bed.point((l + r) / 2., (top + b) / 2.);
            let hover = bed.draw();
            let red = extremes(hover.inside([l + 2., top + 7., l + 8., b - 7.]));
            let white = extremes(hover.inside([l, top, r, b]))[1];
            check("close", white, red, 3.);
        }
    }
}

#[test]
fn all_of_it_reads_in_light() {
    readable(false, false, false);
}

#[test]
fn all_of_it_reads_on_a_cover_in_light() {
    readable(false, false, true);
}

#[test]
fn all_of_it_reads_in_light_document_windows() {
    readable(false, true, false);
}

#[test]
fn all_of_it_reads_on_a_cover_in_light_document_windows() {
    readable(false, true, true);
}

#[test]
fn all_of_it_reads_in_dark() {
    readable(true, false, false);
}

#[test]
fn all_of_it_reads_on_a_cover_in_dark() {
    readable(true, false, true);
}

#[test]
fn all_of_it_reads_in_dark_document_windows() {
    readable(true, true, false);
}

#[test]
fn all_of_it_reads_on_a_cover_in_dark_document_windows() {
    readable(true, true, true);
}

#[test]
fn the_focus_ring_is_clear() {
    let bed = bed(RepaintBufferType::NewBuffer, 2.);
    let ui = &bed.ui;
    let t = ui.global::<KitText>();
    let controls = [
        (0, t.get_save_hint(), 0.5_f32),
        (0, t.get_saved(), -1.5),
        (0, t.get_command_field_label(), 0.5),
        (0, t.get_theme_hint(), 0.5),
        (0, t.get_language_hint(), 0.5),
        (0, t.get_minimize(), 0.5),
        (0, t.get_maximize(), 0.5),
        (0, t.get_close(), 0.5),
        // It has a line around it at rest; the ring is thicker.
        (1, "Sync".into(), 1.5),
        (1, "Minimize".into(), 0.5),
        (1, "Maximize or restore".into(), 0.5),
        (1, "Close".into(), 0.5),
        (2, "Own button".into(), 0.5),
    ];
    let accents = ui.global::<Accents>();
    let accents = [
        accents.get_maktab(),
        accents.get_nosos(),
        accents.get_jadawel(),
        accents.get_shara2e7(),
        accents.get_wathaeq(),
        accents.get_rosoom(),
        accents.get_bareed(),
    ];
    for (i, accent) in accents.into_iter().enumerate() {
        for (dark, cover) in [(false, false), (true, false), (false, true), (true, true)] {
            bed.look(false, dark);
            let graphic = match (cover, i) {
                (false, _) => strongest(accent),
                (true, 0) => neutral(dark),
                (true, _) => ui.invoke_cashmere(i as i32, dark),
            };
            ui.set_graphic(graphic.clone());
            let mut seen = [false; 13];
            let mut before = bed.draw();
            let grounds = grounds(&graphic, &before);
            // Around once, whichever control had the keyboard first.
            // Four more buttons of the app's own bar come in between.
            for _ in 0..controls.len() + 8 {
                let text = SharedString::from(Key::Tab);
                bed.window
                    .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                bed.window.dispatch_event(WindowEvent::KeyReleased { text });
                let drawn = bed.draw();
                for (i, (bar, label, inset)) in controls.iter().enumerate() {
                    let [l, top, _, b] = bed.rect(BARS[*bar], label);
                    let ring = drawn.at(l + inset, (top + b) / 2.);
                    // The ring came to this one with the last Tab.
                    if ring != before.at(l + inset, (top + b) / 2.)
                        && least(ring, grounds[*bar]) >= 3.
                    {
                        seen[i] = true;
                    }
                }
                before = drawn;
            }
            for ((_, label, _), seen) in controls.iter().zip(seen) {
                assert!(
                    seen,
                    "a clear ring on {label:?}, {accent:?}, dark {dark}, cover {cover}"
                );
            }
        }
    }
}

/// The buttons that come with the dark page, help and Settings, also with the
/// page button too narrow for its words, and the checked ones: their icons, and
/// their focus rings.
fn more_buttons(cover: bool) {
    let bed = bed(RepaintBufferType::NewBuffer, 2.);
    let (ui, tokens) = (&bed.ui, bed.ui.global::<Tokens>());
    ui.global::<MaktabHelp>().set_ready(true);
    ui.global::<MaktabSettings>().set_ready(true);
    let page = ui.global::<PageView>();
    page.set_samples(slint::ModelRc::from([PageSample::default()]));
    let accents = ui.global::<Accents>();
    let accents = [
        accents.get_maktab(),
        accents.get_nosos(),
        accents.get_jadawel(),
        accents.get_shara2e7(),
        accents.get_wathaeq(),
        accents.get_rosoom(),
        accents.get_bareed(),
    ];
    for (i, accent) in accents.into_iter().enumerate() {
        tokens.set_accent(accent);
        // The page button is there in the dark theme only.
        for (dark, wide, active, document) in [
            (false, true, false, false),
            (true, true, false, i % 2 == 0),
            (true, true, true, i % 2 == 1),
            (true, false, false, i % 2 == 1),
            (true, false, true, i % 2 == 0),
        ] {
            let case = format!("accent {i}, cover {cover}, {dark} {wide} {active} {document}");
            bed.look(false, dark);
            tokens.set_document_chrome(document);
            page.set_choice(if active { 1 } else { -1 });
            bed.resize(if wide { 2400. } else { 2200. });
            let graphic = match (cover, i) {
                (false, _) => strongest(accent),
                (true, 0) => neutral(dark),
                (true, _) => ui.invoke_cashmere(i as i32, dark),
            };
            ui.set_graphic(graphic.clone());
            bed.point(550., 150.);
            let rest = bed.draw();
            let grounds = grounds(&graphic, &rest);
            let t = ui.global::<KitText>();
            let mut places = vec![
                ("help", bed.rect(BARS[0], &t.get_help())),
                ("settings", bed.rect(BARS[0], &t.get_settings())),
                ("own page", bed.rect(BARS[2], "Own page")),
                ("checked", bed.rect(BARS[2], "Checked")),
                ("checked delete", bed.rect(BARS[2], "Checked delete")),
                ("delete", bed.rect(BARS[2], "Delete")),
            ];
            if dark {
                let menu = bed.rect(BARS[0], "Page view");
                let [l, top, _, b] = menu;
                places.push(("page view", menu));
                places.push(if wide {
                    ("page", bed.rect(BARS[0], &page.get_action()))
                } else {
                    // Its words are gone; the icon is beside the menu.
                    ("page icon", [l - 32., top, l - 4., b])
                });
            }
            // What is directly under the icon or the words of each.
            let under = |drawn: &Picture, what: &str, [l, top, r, _]: [f32; 4]| {
                let plate = matches!(what, "own page" | "page" | "checked" | "checked delete")
                    || active && matches!(what, "page view" | "page icon");
                if plate {
                    [drawn.at((l + r) / 2., top + 5.); 2]
                } else {
                    grounds[0]
                }
            };
            for (what, place) in &places {
                let [l, top, r, b] = *place;
                let seen = extremes(rest.inside([l + 5., top + 5., r - 5., b - 5.]));
                let light = dark != what.starts_with("checked");
                let has = least(seen[usize::from(light)], under(&rest, what, *place));
                let need = if matches!(*what, "own page" | "page") {
                    4.5
                } else {
                    3.
                };
                assert!(has >= need, "{what}: {has:.2} of {need}, {case}");
            }

            let mut ringed = vec![false; places.len()];
            let mut before = rest;
            for _ in 0..28 {
                bed.key(Key::Tab);
                let drawn = bed.draw();
                for ((what, place), ringed) in places.iter().zip(&mut ringed) {
                    let [l, top, _, b] = *place;
                    // Inside the plate of a checked button, else at the edge.
                    let x = l + if what.starts_with("checked") { 3. } else { 1.5 };
                    let y = (top + b) / 2.;
                    let ring = drawn.at(x, y);
                    // Clear beside it, and against what was there without it.
                    let mut clear = least(ring, under(&drawn, what, *place)) >= 3.;
                    if !what.starts_with("checked") {
                        clear &= least(ring, grounds[0]) >= 3.;
                    }
                    if ring != before.at(x, y) && clear && contrast(ring, before.at(x, y)) >= 3. {
                        *ringed = true;
                    }
                }
                before = drawn;
            }
            for ((what, _), ringed) in places.iter().zip(ringed) {
                assert!(ringed, "a clear ring on {what}, {case}");
            }
        }
    }
}

#[test]
fn page_help_settings_and_checked_buttons_read_on_a_picture() {
    more_buttons(false);
}

#[test]
fn page_help_settings_and_checked_buttons_read_on_a_cover() {
    more_buttons(true);
}

/// The graphic lies under everything: clicks, dragging and renaming work, and
/// the name can be read while it is typed.
#[test]
fn the_graphic_takes_no_click() {
    let bed = bed(RepaintBufferType::NewBuffer, 2.);
    let ui = &bed.ui;
    let log = Rc::new(RefCell::new(Vec::new()));
    let l = log.clone();
    ui.on_did(move |what| l.borrow_mut().push(what.to_string()));
    let did = || std::mem::take(&mut *log.borrow_mut());
    let accent = ui.global::<Accents>().get_nosos();
    for (rtl, dark) in [(false, false), (true, true)] {
        bed.look(rtl, dark);
        for graphic in [
            strongest(accent),
            BarGraphic {
                stretched: true,
                ..strongest(accent)
            },
            ui.invoke_cashmere(1, dark),
        ] {
            ui.set_graphic(graphic.clone());
            let drawn = bed.draw();
            let grounds = grounds(&graphic, &drawn);
            let t = ui.global::<KitText>();
            bed.click(bed.rect(BARS[0], &t.get_save_hint()));
            assert_eq!(did(), ["save"]);
            bed.click(bed.rect(BARS[0], &t.get_minimize()));
            assert_eq!(did(), ["minimize"]);
            bed.click(bed.rect(BARS[1], if rtl { "مزامنة" } else { "Sync" }));
            assert_eq!(did(), ["sync"]);
            bed.click(bed.rect(BARS[1], if rtl { "إغلاق" } else { "Close" }));
            assert_eq!(did(), ["plain close"]);

            // The empty bar, beside the command field.
            let field = bed.rect(BARS[0], &t.get_command_field_label());
            let x = if rtl { field[2] + 14. } else { field[0] - 14. };
            bed.press(x, 20.);
            bed.release(x, 20.);
            assert_eq!(did(), ["click"]);
            bed.press(x, 20.);
            bed.point(x + 10., 22.);
            bed.release(x + 10., 22.);
            assert_eq!(did(), ["drag"]);
            bed.press(550., 59.);
            bed.release(550., 59.);
            assert_eq!(did(), ["plain drag"]);

            // Rename in place.
            let (name, new) = if rtl {
                ("تقرير المبيعات.docx", "خطة.docx")
            } else {
                ("Sales report.docx", "Plan.docx")
            };
            let place = bed.rect(BARS[0], &format!("{}: {name}", t.get_document_title()));
            bed.click(place);
            // The field comes with the next frame.
            bed.draw();
            for c in new.chars() {
                bed.key(c);
            }
            bed.point(550., 150.);
            let typing = bed.draw();
            let [l, top, r, b] = place;
            let y = (top + b) / 2.;
            let plate = typing.at(l + 3., y);
            assert!(least(typing.at(l + 0.5, y), grounds[0]) >= 3., "its border");
            let words = extremes(typing.inside([l + 3., top + 3., r - 3., b - 3.]));
            assert!(contrast(words[usize::from(dark)], plate) >= 4.5, "the name");
            bed.key(Key::Return);
            assert_eq!(did(), [format!("rename {new}")]);
        }
    }
}

/// A picture that is not drawn 1:1 shows from its first column to its last, at
/// the right places: a ramp, stretched and repeated.
#[test]
fn a_scaled_picture_is_shown_to_its_end() {
    let bed = bed(RepaintBufferType::NewBuffer, 1.);
    let mut pixels = slint::SharedPixelBuffer::<Rgb8Pixel>::new(128, 40);
    for (i, pixel) in pixels.make_mut_slice().iter_mut().enumerate() {
        *pixel = Rgb8Pixel::new((i % 128) as u8, 0, 0);
    }
    let picture = slint::Image::from_rgb8(pixels);
    for (width, stretched, over) in [
        (1100_usize, true, 1100_usize),
        (2200, true, 2200),
        (1100, false, 100),
        (2200, false, 1000),
    ] {
        bed.resize(width as f32);
        bed.ui.set_graphic(BarGraphic {
            picture: picture.clone(),
            tile_width: over as f32,
            stretched,
            cover: true,
            ..Default::default()
        });
        let drawn = bed.draw();
        for bar in BARS {
            for (x, pixel) in drawn.line(bar).iter().enumerate() {
                let x = x % over;
                let right = (x * 128 / over) as i32;
                let off = (i32::from(pixel.r) - right).abs();
                // One column; two where the picture gets smaller.
                let most = 128 / over as i32 + 1;
                assert!(
                    off <= most,
                    "column {} at {x} of {over} and not {right}, stretched {stretched}",
                    pixel.r
                );
            }
        }
    }
}

/// Each repeat is an element, so a tiny picture does not make thousands.
#[test]
fn a_tiny_picture_is_enlarged() {
    let bed = bed(RepaintBufferType::NewBuffer, 1.);
    for (wide, tile_width, period) in [(2_u32, 0., 32), (2, 2., 32), (64, 64., 512)] {
        let mut pixels = slint::SharedPixelBuffer::<Rgb8Pixel>::new(wide, 1);
        let half = wide as usize / 2;
        pixels.make_mut_slice()[half..].fill(Rgb8Pixel::new(255, 255, 255));
        bed.ui.set_graphic(BarGraphic {
            picture: slint::Image::from_rgb8(pixels),
            tile_width,
            cover: true,
            ..Default::default()
        });
        let drawn = bed.draw();
        for bar in BARS {
            let line = drawn.line(bar);
            let same = |from: usize, to: usize| line[from..to].iter().all(|p| *p == line[from]);
            // The edges may fall on either of two pixels.
            assert!(same(0, period / 2 - 1), "{wide} {tile_width}");
            assert!(same(period / 2 + 1, period - 1), "{wide} {tile_width}");
            assert!(line[0] != line[period / 2 + 1], "{wide} {tile_width}");
            assert!(line.iter().zip(&line[period..]).all(|(a, b)| a == b));
        }
    }
}

#[test]
fn a_bar_at_rest_costs_nothing() {
    let bed = bed(RepaintBufferType::ReusedBuffer, 1.);
    let mut pixels = vec![Rgb8Pixel::default(); (WIDTH * HEIGHT) as usize];
    let mut draw = || {
        slint::platform::update_timers_and_animations();
        let mut drawn = None;
        bed.window.draw_if_needed(|renderer| {
            let region = renderer.render(&mut pixels, WIDTH as usize);
            drawn = Some((region.bounding_box_origin(), region.bounding_box_size()));
        });
        drawn
    };
    let accent = bed.ui.global::<Accents>().get_nosos();
    for graphic in [strongest(accent), bed.ui.invoke_cashmere(1, false)] {
        bed.ui.set_graphic(graphic);
        assert!(draw().is_some());
        // Nothing asks for another frame.
        assert!(!bed.ui.window().has_active_animations());
        assert!(draw().is_none());
        // Typing below draws the line of text and not the bars.
        for typed in ["C", "Ca", "Cas"] {
            bed.ui.set_typed(typed.into());
            let (at, size) = draw().expect("the text is drawn");
            assert!(at.y >= 118, "drawn from {at:?}, {size:?}");
            assert!(size.width < WIDTH / 2, "drawn {size:?}");
        }
        assert!(draw().is_none());
    }
}
