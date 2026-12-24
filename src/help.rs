// SPDX-License-Identifier: MPL-2.0
//! The app's side of the shared help window: which page is open, back and
//! forward, search, and the page as the window draws it. The guide itself is
//! in the app ([`crate::guide`]); nothing here uses the network.
//!
//! An app adopts it with one macro per window, after `install_settings!`:
//!
//! ```ignore
//! static GUIDE: maktab_kit::guide::Source =
//!     include!(concat!(env!("OUT_DIR"), "/guide.rs"));
//!
//! maktab_kit::install_help! {
//!     ui: ui, app: App::Nosos, types: crate, guide: &GUIDE,
//!     site: "https://nosos.hamzalabs.dev",
//!     // The app's own way to open a link, with its question to the user.
//!     online: |address: &str| open_link(address),
//! }
//! ```
//!
//! The title bar then shows a Help button, and F1 and the "Help" command
//! open the window. `MaktabHelp.open("find")` opens it at a page.
use crate::guide::{self, Block, Guide, Hit, Lang, Source, Span};
use slint::{Image, SharedString, StyledText};
use std::cell::RefCell;
use std::rc::Rc;

/// The command field's id for "Help".
pub const COMMAND: i32 = 9201;

/// The keys that open help, as shown to the user.
pub const SHORTCUT: &str = "F1";

/// What a part of a page is, for `GuideBlock.kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Paragraph = 0,
    Item = 1,
    /// `##`
    Section = 2,
    /// `###`
    Part = 3,
    Table = 4,
    Picture = 5,
}

/// A line of a table.
#[derive(Clone, Debug, Default)]
pub struct Row {
    /// In the order they are drawn, from left to right.
    pub cells: Vec<StyledText>,
    /// The whole line for screen readers.
    pub name: String,
}

/// A part of a page, ready to draw.
#[derive(Clone, Debug)]
pub struct Part {
    pub kind: Kind,
    pub text: StyledText,
    /// The same words without their looks.
    pub plain: String,
    /// The bullet or the number of a list line.
    pub marker: String,
    /// The first one is the table's heading.
    pub rows: Vec<Row>,
    /// `(words, where to)`, for the keyboard and screen readers.
    pub links: Vec<(String, String)>,
    pub picture: Image,
    /// In logical pixels.
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Debug, PartialEq)]
struct Place {
    file: String,
    scroll: f32,
}

/// What the help window shows now.
pub struct Reader {
    source: &'static Source,
    guide: Guide,
    dark: bool,
    mac: bool,
    page: usize,
    back: Vec<Place>,
    forward: Vec<Place>,
}

fn language(rtl: bool) -> Lang {
    if rtl { Lang::Ar } else { Lang::En }
}

impl Reader {
    pub fn new(source: &'static Source, rtl: bool, dark: bool) -> Self {
        Self {
            source,
            guide: Guide::new(source, language(rtl)),
            dark,
            mac: cfg!(target_os = "macos"),
            page: 0,
            back: Vec::new(),
            forward: Vec::new(),
        }
    }

    /// Show Mac keys, or not, whatever this computer is.
    pub fn with_mac_keys(mut self, mac: bool) -> Self {
        self.mac = mac;
        self
    }

    /// Follow the app's language and theme: the same page in the other
    /// language, and the pictures of the other theme. False: nothing changed.
    pub fn set_look(&mut self, rtl: bool, dark: bool) -> bool {
        let lang = language(rtl);
        let changed = lang != self.guide.lang || dark != self.dark;
        self.dark = dark;
        if lang != self.guide.lang {
            let file = self.file().to_owned();
            self.guide = Guide::new(self.source, lang);
            self.page = self.guide.page(&file).unwrap_or(0);
        }
        changed
    }

    pub fn page(&self) -> usize {
        self.page
    }

    pub fn title(&self) -> &str {
        self.guide.pages.get(self.page).map_or("", |p| &p.title)
    }

    pub fn titles(&self) -> impl Iterator<Item = &str> {
        self.guide.pages.iter().map(|page| page.title.as_str())
    }

    fn file(&self) -> &str {
        self.guide.pages.get(self.page).map_or("", |p| &p.file)
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    /// Go to `page#heading`; `page` is a file name or a slug. `scroll` is
    /// where the page that is left was scrolled to. Returns the part to
    /// scroll to: -1 for the top of the page, `None` when there is no such
    /// page.
    pub fn go(&mut self, to: &str, scroll: f32) -> Option<i32> {
        let (page, anchor) = to.split_once('#').unwrap_or((to, ""));
        let page = self
            .guide
            .pages
            .iter()
            .position(|p| p.file == page || p.slug() == page)?;
        self.visit(page, anchor, scroll)
    }

    /// As [`go`](Self::go), to a page by its number in the contents.
    pub fn go_to_page(&mut self, page: usize, scroll: f32) -> Option<i32> {
        self.visit(page, "", scroll)
    }

    /// As [`go`](Self::go), to a place that a search found.
    pub fn go_to_hit(&mut self, hit: &Hit, scroll: f32) -> Option<i32> {
        self.visit(hit.page, &hit.anchor, scroll)
    }

    fn visit(&mut self, page: usize, anchor: &str, scroll: f32) -> Option<i32> {
        let target = self.guide.pages.get(page)?.blocks.iter().position(
            |block| matches!(block, Block::Heading { anchor: a, .. } if !a.is_empty() && a == anchor),
        );
        if page != self.page || target.is_some() {
            self.back.push(Place {
                file: self.file().to_owned(),
                scroll,
            });
            self.forward.clear();
        }
        self.page = page;
        Some(target.map_or(-1, |at| at as i32))
    }

    /// Back, or forward again. Returns where that page was scrolled to.
    pub fn step(&mut self, back: bool, scroll: f32) -> Option<f32> {
        let here = Place {
            file: self.file().to_owned(),
            scroll,
        };
        let (from, to) = if back {
            (&mut self.back, &mut self.forward)
        } else {
            (&mut self.forward, &mut self.back)
        };
        let place = from.pop()?;
        to.push(here);
        self.page = self.guide.page(&place.file).unwrap_or(0);
        Some(place.scroll)
    }

    pub fn search(&self, query: &str) -> Vec<Hit> {
        self.guide.search(query)
    }

    /// The title of the page a search found.
    pub fn title_of(&self, hit: &Hit) -> &str {
        self.guide.pages.get(hit.page).map_or("", |p| &p.title)
    }

    /// The page's address on the app's website.
    pub fn online(&self, site: &str) -> String {
        guide::online(site, self.guide.lang, self.file(), "")
    }

    /// The page, from top to bottom.
    pub fn parts(&self) -> Vec<Part> {
        let blocks = self.guide.pages.get(self.page).map(|page| &page.blocks);
        blocks.into_iter().flatten().map(|b| self.part(b)).collect()
    }

    fn part(&self, block: &Block) -> Part {
        let mut part = Part {
            kind: Kind::Paragraph,
            text: StyledText::default(),
            plain: String::new(),
            marker: String::new(),
            rows: Vec::new(),
            links: Vec::new(),
            picture: Image::default(),
            width: 0.,
            height: 0.,
        };
        match block {
            Block::Heading { level, spans, .. } => {
                part.kind = if *level == 2 {
                    Kind::Section
                } else {
                    Kind::Part
                };
                part.plain = self.plain(spans);
            }
            Block::Paragraph(spans) => self.words(spans, &mut part),
            Block::Item { number, spans } => {
                part.kind = Kind::Item;
                part.marker = number.map_or_else(|| "•".to_owned(), |n| format!("{n}."));
                self.words(spans, &mut part);
            }
            Block::Table { head, rows } => {
                part.kind = Kind::Table;
                for row in std::iter::once(head).chain(rows) {
                    let mut cells: Vec<_> = row.iter().map(|cell| self.styled(cell)).collect();
                    if self.guide.lang == Lang::Ar {
                        cells.reverse();
                    }
                    let name: Vec<_> = row.iter().map(|cell| self.plain(cell)).collect();
                    part.rows.push(Row {
                        cells,
                        name: name.join(" · "),
                    });
                    part.links.extend(row.iter().flat_map(|cell| links(cell)));
                }
            }
            Block::Picture { alt, name } => {
                part.kind = Kind::Picture;
                part.plain.clone_from(alt);
                if let Some(picture) = self.guide.picture(name, self.dark)
                    && let Ok(image) = Image::load_from_data(picture.png, Some("png"))
                {
                    // `@2x`: two pixels of the file for each on the page.
                    part.width = image.size().width as f32 / 2.;
                    part.height = image.size().height as f32 / 2.;
                    part.picture = image;
                }
            }
        }
        part
    }

    fn words(&self, spans: &[Span], part: &mut Part) {
        part.text = self.styled(spans);
        part.plain = self.plain(spans);
        part.links = links(spans).collect();
    }

    /// The words as this computer's user reads them: with its keys.
    fn plain(&self, spans: &[Span]) -> String {
        spans
            .iter()
            .map(|span| match span {
                Span::Keys(keys) => guide::keys(keys, self.mac).into_owned(),
                other => guide::plain(std::slice::from_ref(other)),
            })
            .collect()
    }

    fn styled(&self, spans: &[Span]) -> StyledText {
        StyledText::from_markdown(&self.markdown(spans))
            .unwrap_or_else(|_| StyledText::from_plain_text(&self.plain(spans)))
    }

    /// The line for Slint's own Markdown. Everything the guide does not mark
    /// is escaped, so it means nothing there.
    fn markdown(&self, spans: &[Span]) -> String {
        // The line's direction is the language's, whatever it starts with.
        let mut line = String::from(if self.guide.lang == Lang::Ar {
            '\u{200f}'
        } else {
            '\u{200e}'
        });
        for span in spans {
            // Each piece keeps its own direction (U+2068 to U+2069), which
            // also lets bold words touch the letters beside them.
            match span {
                Span::Text(text) => escape(text, &mut line),
                Span::Bold(text) => {
                    line.push_str("**\u{2068}");
                    escape(text, &mut line);
                    line.push_str("\u{2069}**");
                }
                Span::Code(text) => code(text, &mut line),
                Span::Keys(keys) => {
                    code(&guide::keys(keys, self.mac), &mut line);
                }
                Span::Link { text, page, anchor } => {
                    line.push('[');
                    escape(text, &mut line);
                    line.push_str(&format!("](<{}>)", address(page, anchor)));
                }
            }
        }
        line
    }
}

fn address(page: &str, anchor: &str) -> String {
    if anchor.is_empty() {
        page.to_owned()
    } else {
        format!("{page}#{anchor}")
    }
}

fn links(spans: &[Span]) -> impl Iterator<Item = (String, String)> {
    spans.iter().filter_map(|span| match span {
        Span::Link { text, page, anchor } => Some((text.clone(), address(page, anchor))),
        _ => None,
    })
}

/// Code or keys, in the box Slint draws.
///
/// Slint draws one box for each stretch of one script, and signs take the
/// script of what stands before them. In an Arabic line `--rtl` would so get a
/// box for the dashes and one for the letters. An unseen Latin letter in place
/// of the space, which is as narrow, makes all of it Latin. The line can still
/// break there (U+200B).
fn code(text: &str, line: &mut String) {
    let sign = text.starts_with(|c: char| !c.is_alphabetic());
    let latin = text
        .chars()
        .find(|c| c.is_alphabetic())
        .is_some_and(|c| c.is_ascii());
    let before = line.chars().rev().find(|c| c.is_alphabetic());
    if sign && latin && before.is_some_and(|c| !c.is_ascii()) && line.ends_with(' ') {
        line.pop();
        line.push_str("<font color=\"#00000000\">\u{131}</font>\u{200b}");
    }
    line.push_str(&format!("`\u{2066}{text}\u{2069}`"));
}

fn escape(text: &str, line: &mut String) {
    for c in text.chars() {
        if c.is_ascii_punctuation() {
            line.push('\\');
        }
        line.push(c);
    }
}

/// A window of the app that help can be opened from. The help window is one for
/// all of them, so "Open online" asks in the window that opened it last.
#[doc(hidden)]
#[derive(Clone)]
pub struct Asker {
    /// Whether the window shows; `None` when it is gone.
    shown: Rc<dyn Fn() -> Option<bool>>,
    online: Rc<dyn Fn(&str)>,
}

thread_local! {
    /// The window that opened help last is at the end.
    static ASKERS: RefCell<Vec<Asker>> = const { RefCell::new(Vec::new()) };
}

impl Asker {
    pub fn new(
        shown: impl Fn() -> Option<bool> + 'static,
        online: impl Fn(&str) + 'static,
    ) -> Self {
        let asker = Self {
            shown: Rc::new(shown),
            online: Rc::new(online),
        };
        ASKERS.with_borrow_mut(|all| {
            all.retain(|a| (a.shown)().is_some());
            all.insert(0, asker.clone());
        });
        asker
    }

    pub fn opens_help(&self) {
        ASKERS.with_borrow_mut(|all| {
            all.retain(|a| !Rc::ptr_eq(&a.shown, &self.shown));
            all.push(self.clone());
        });
    }
}

/// Hand `address` to the window that opened help last, or to another one when
/// that one is closed.
#[doc(hidden)]
pub fn ask(address: &str) {
    let online = ASKERS.with_borrow(|all| {
        let open = all.iter().rfind(|a| (a.shown)() == Some(true));
        open.or(all.last()).map(|a| a.online.clone())
    });
    // Called outside the borrow: the app may open a window.
    if let Some(online) = online {
        online(address);
    }
}

/// `text` for a Slint property.
#[doc(hidden)]
pub fn shared(text: &str) -> SharedString {
    text.into()
}

/// Give a window of the app the shared help window: a Help button in the
/// title bar, F1 and the "Help" command. See [`crate::help`].
///
/// - `ui`: the window. Call the macro once for each window with a title bar.
/// - `app`: which `maktab_kit::App` this is.
/// - `types`: the module with the generated Slint types. The app's `.slint`
///   exports `Tokens`, `PaletteItem`, `MaktabHelp` and `HelpWindow` from the
///   kit.
/// - `guide`: the `&'static Source` that `guide::embed` made.
/// - `site`: the app's website, for "Open online".
/// - `online`: `|address: &str|`, the app's own way to open a link. With more
///   than one window, that of the window help was last opened from is called.
///
/// The window follows the shared Settings. In an app that has not adopted
/// them it takes the look of `ui` each time it is opened.
#[macro_export]
macro_rules! install_help {
    (
        ui: $ui:expr, app: $app:expr, types: $types:path, guide: $guide:expr,
        site: $site:expr, online: $online:expr $(,)?
    ) => {{
        #[allow(unused_imports)]
        use slint::{ComponentHandle as _, Model as _};
        use std::{cell::RefCell, rc::Rc};
        use $crate::{help, settings};
        use $types as types;
        let ui = &$ui;
        let app: $crate::App = $app;
        let guide: &'static $crate::guide::Source = $guide;
        let site: String = $site.into();
        let weak = ui.as_weak();
        let asker = help::Asker::new(
            move || weak.upgrade().map(|ui| ui.window().is_visible()),
            $online,
        );

        let weak = ui.as_weak();
        settings::app_window(move || weak.upgrade().is_some_and(|ui| ui.window().is_visible()));

        $crate::install_caret! { ui: ui, types: $types }

        let state = ui.global::<types::MaktabHelp>();
        state.on_commands(|base, query| {
            let mut rows = base.iter().collect::<Vec<_>>();
            if $crate::commands::matches(&query, &["المساعدة", "Help", help::SHORTCUT]) {
                rows.push(types::PaletteItem {
                    id: help::COMMAND,
                    ar: "المساعدة".into(),
                    en: "Help".into(),
                    keys: help::SHORTCUT.into(),
                });
            }
            Rc::new(slint::VecModel::from(rows)).into()
        });
        let main = ui.as_weak();
        state.on_open(move |topic| {
            let Some(main) = main.upgrade() else { return };
            let (rtl, dark) = {
                let tokens = main.global::<types::Tokens>();
                (tokens.get_rtl(), tokens.get_dark())
            };
            asker.opens_help();
            let site = site.clone();
            settings::open(move || {
                let window = types::HelpWindow::new()?;
                let tokens = window.global::<types::Tokens>();
                tokens.set_accent(app.accent());
                tokens.set_reduced_motion($crate::motion::reduced());
                $crate::install_caret! { ui: window, types: $types }
                $crate::__help_window!(window, types, guide, rtl, dark, site);
                let weak = window.as_weak();
                settings::follow(move |look| {
                    let Some(window) = weak.upgrade() else {
                        return false;
                    };
                    window
                        .global::<types::MaktabHelp>()
                        .invoke_look(look.rtl, look.dark);
                    true
                });
                Ok(window)
            });
            if let Some(window) = settings::window::<types::HelpWindow>() {
                let help = window.global::<types::MaktabHelp>();
                if !settings::active() {
                    help.invoke_look(rtl, dark);
                }
                help.invoke_open(topic);
            }
        });
        // Last: only now does the title bar show the button.
        state.set_ready(true);
    }};
}

/// Wire a help window to its reader.
#[doc(hidden)]
#[macro_export]
macro_rules! __help_window {
    ($window:ident, $types:ident, $guide:ident, $rtl:ident, $dark:ident, $site:ident) => {{
        let reader = Rc::new(RefCell::new(help::Reader::new($guide, $rtl, $dark)));
        let hits = Rc::new(RefCell::new(Vec::<$crate::guide::Hit>::new()));
        let state = $window.global::<$types::MaktabHelp>();

        // Draw the page of the reader: scrolled to `scroll`, or to a part.
        let weak = $window.as_weak();
        let shown = reader.clone();
        let show = Rc::new(move |target: i32, scroll: f32| {
            let Some(window) = weak.upgrade() else { return };
            let state = window.global::<$types::MaktabHelp>();
            let reader = shown.borrow();
            let contents: Vec<slint::SharedString> = reader.titles().map(help::shared).collect();
            state.set_contents(Rc::new(slint::VecModel::from(contents)).into());
            state.set_page(reader.page() as i32);
            state.set_page_title(reader.title().into());
            state.set_can_go_back(reader.can_go_back());
            state.set_can_go_forward(reader.can_go_forward());
            let blocks: Vec<$types::GuideBlock> = reader
                .parts()
                .into_iter()
                .map(|part| $types::GuideBlock {
                    kind: part.kind as i32,
                    text: part.text,
                    plain: part.plain.into(),
                    marker: part.marker.into(),
                    rows: Rc::new(slint::VecModel::from(
                        part.rows
                            .into_iter()
                            .map(|row| $types::GuideRow {
                                cells: Rc::new(slint::VecModel::from(row.cells)).into(),
                                name: row.name.into(),
                            })
                            .collect::<Vec<_>>(),
                    ))
                    .into(),
                    links: Rc::new(slint::VecModel::from(
                        part.links
                            .into_iter()
                            .map(|(text, to)| $types::GuideLink {
                                text: text.into(),
                                to: to.into(),
                            })
                            .collect::<Vec<_>>(),
                    ))
                    .into(),
                    picture: part.picture,
                    picture_width: part.width,
                    picture_height: part.height,
                })
                .collect();
            state.set_blocks(Rc::new(slint::VecModel::from(blocks)).into());
            state.set_scroll(scroll);
            state.set_target(target);
            state.set_visit(state.get_visit().wrapping_add(1));
        });

        let weak = $window.as_weak();
        let scroll = Rc::new(move || {
            weak.upgrade()
                .map_or(0., |w| w.global::<$types::MaktabHelp>().get_scroll())
        });

        // Fill the list of finds for the words asked for.
        let weak = $window.as_weak();
        let (searched, found) = (reader.clone(), hits.clone());
        let search = Rc::new(move |query: &str| {
            let Some(window) = weak.upgrade() else { return };
            let reader = searched.borrow();
            let hits = reader.search(query);
            let rows: Vec<$types::GuideHit> = hits
                .iter()
                .map(|hit| $types::GuideHit {
                    heading: hit.heading.as_str().into(),
                    page: reader.title_of(hit).into(),
                    text: hit.text.as_str().into(),
                })
                .collect();
            *found.borrow_mut() = hits;
            window
                .global::<$types::MaktabHelp>()
                .set_hits(Rc::new(slint::VecModel::from(rows)).into());
        });
        let search_now = search.clone();
        state.on_search(move |query| search_now(query.as_str()));

        let (r, s, at) = (reader.clone(), show.clone(), scroll.clone());
        state.on_open(move |topic| {
            // Without a page, or with one that is not there: where the reader is.
            let here = at();
            let went = (!topic.is_empty())
                .then(|| r.borrow_mut().go(&topic, here))
                .flatten();
            match went {
                Some(target) => s(target, 0.),
                None => s(-1, here),
            }
        });
        let (r, s, at) = (reader.clone(), show.clone(), scroll.clone());
        state.on_follow(move |to| {
            let went = r.borrow_mut().go(&to, at());
            if let Some(target) = went {
                s(target, 0.);
            }
        });
        let (r, s, at) = (reader.clone(), show.clone(), scroll.clone());
        state.on_go(move |page| {
            let went = r.borrow_mut().go_to_page(page.max(0) as usize, at());
            if let Some(target) = went {
                s(target, 0.);
            }
        });
        let (r, s, at) = (reader.clone(), show.clone(), scroll.clone());
        state.on_go_to_hit(move |row| {
            let hit = hits.borrow().get(row.max(0) as usize).cloned();
            let went = hit.and_then(|hit| r.borrow_mut().go_to_hit(&hit, at()));
            if let Some(target) = went {
                s(target, 0.);
            }
        });
        let (r, s, at) = (reader.clone(), show.clone(), scroll.clone());
        state.on_step(move |back| {
            let went = r.borrow_mut().step(back, at());
            if let Some(scroll) = went {
                s(-1, scroll);
            }
        });
        let r = reader.clone();
        state.on_online(move || {
            let address = r.borrow().online(&$site);
            help::ask(&address);
        });
        let weak = $window.as_weak();
        let (r, s, at) = (reader, show, scroll);
        state.on_look(move |rtl, dark| {
            let Some(window) = weak.upgrade() else { return };
            let tokens = window.global::<$types::Tokens>();
            tokens.set_rtl(rtl);
            tokens.set_dark(dark);
            let changed = r.borrow_mut().set_look(rtl, dark);
            if changed {
                s(-1, at());
                search(window.global::<$types::MaktabHelp>().get_query().as_str());
            }
        });
        let weak = $window.as_weak();
        state.on_frame(move |action| {
            let Some(window) = weak.upgrade() else { return };
            if action == "close" {
                let _ = window.hide();
            } else {
                $crate::window::act(&window, &action);
            }
        });
        state.invoke_look($rtl, $dark);
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_that_starts_with_a_sign_is_one_script_in_an_arabic_line() {
        let line = |before: &str, text: &str| {
            let mut line = String::from(before);
            code(text, &mut line);
            assert!(StyledText::from_markdown(&line).is_ok(), "{line}");
            line
        };
        let unseen = "<font color=\"#00000000\">\u{131}</font>\u{200b}`";
        assert!(line("أضف ", "--rtl").starts_with(&format!("أضف{unseen}")));
        // Nothing to join: a letter first, no letters, Arabic, or English before.
        for (before, text) in [
            ("اضغط ", "Ctrl+,"),
            ("أضف ", "--"),
            ("أضف ", "-عربي"),
            ("add ", "--rtl"),
            ("", "--rtl"),
        ] {
            assert_eq!(
                line(before, text),
                format!("{before}`\u{2066}{text}\u{2069}`")
            );
        }
    }
}
