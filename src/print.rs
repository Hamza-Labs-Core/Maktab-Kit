// SPDX-License-Identifier: MPL-2.0
//! Joins the print window (`ui/print.slint`) to `maktab_print::session`.
//!
//! The window is compiled by each app, so its types are the app's own; the
//! macro [`print_window!`](crate::print_window) writes the few lines that
//! need them. Call it once, where `slint::include_modules!()` was called:
//!
//! ```ignore
//! maktab_kit::print_window!(EditorWindow);
//!
//! print_window::open(&ui, config, source, print_window::Hooks {
//!     suggest: Box::new(|ui| a_name_for_the_file(ui)),
//!     closed: Box::new(|ui, outcome| tell(ui, outcome)),
//!     ..Default::default()
//! });
//! ```
pub use maktab_print::*;

use std::path::{Path, PathBuf};

/// Asks, with the picker of the system, where to save a PDF. The answer ends
/// in `.pdf`; `None` when the user thought again.
pub fn ask_for_pdf(suggested: &Path, arabic: bool) -> Option<PathBuf> {
    let title = if arabic {
        "حفظ بصيغة PDF"
    } else {
        "Save as PDF"
    };
    let mut dialog = rfd::FileDialog::new()
        .set_title(title)
        .add_filter("PDF", &["pdf"]);
    if let Some(folder) = suggested.parent().filter(|f| f.is_dir()) {
        dialog = dialog.set_directory(folder);
    }
    if let Some(name) = suggested.file_name() {
        dialog = dialog.set_file_name(name.to_string_lossy());
    }
    dialog.save_file().map(with_ending)
}

/// The path with `.pdf` at its end, unless it has it.
fn with_ending(path: PathBuf) -> PathBuf {
    if path
        .extension()
        .is_some_and(|end| end.eq_ignore_ascii_case("pdf"))
    {
        return path;
    }
    let mut name = path.into_os_string();
    name.push(".pdf");
    name.into()
}

#[test]
fn a_pdf_is_named_as_one() {
    for (given, name) in [
        ("a", "a.pdf"),
        ("a.PDF", "a.PDF"),
        ("تقرير 1.2", "تقرير 1.2.pdf"),
    ] {
        assert_eq!(with_ending(given.into()), PathBuf::from(name));
    }
}

/// Writes the module `print_window` for the window `$window`, which draws the
/// kit's `PrintPanel` while `PrintState.open`. See [the module](crate::print).
#[macro_export]
macro_rules! print_window {
    ($window:ty) => {
        /// The print window. Written by `maktab_kit::print_window!`.
        pub mod print_window {
            use super::*;
            use ::std::cell::RefCell;
            use ::std::path::{Path, PathBuf};
            use ::std::rc::Rc;
            use ::std::sync::Arc;
            use $crate::print::Source;
            use $crate::print::session::{
                Config, Group, Outcome, Printers, Row, RowKind, Session, System,
            };

            /// What the window needs from its app.
            pub struct Hooks {
                /// The folder and name offered for the PDF.
                pub suggest: Box<dyn Fn(&$window) -> PathBuf>,
                /// Asks where to save it, in Arabic or not. `None`: the user
                /// thought again. The default is the picker of the system.
                pub save_as: Box<dyn Fn(&Path, bool) -> Option<PathBuf>>,
                /// The window was closed, and what it did: the keyboard goes
                /// back to the document, and the app tells of it.
                pub closed: Box<dyn Fn(&$window, Outcome)>,
                pub printers: Arc<dyn Printers>,
            }

            impl Default for Hooks {
                fn default() -> Self {
                    Self {
                        suggest: Box::new(|_| PathBuf::new()),
                        save_as: Box::new($crate::print::ask_for_pdf),
                        closed: Box::new(|_, _| {}),
                        printers: Arc::new(System),
                    }
                }
            }

            struct Open {
                session: Session,
                hooks: Hooks,
                /// What the rows on screen show. Only a row that changed is
                /// replaced, so typing and an open list go on undisturbed.
                shown: RefCell<Vec<Row>>,
                rows: Rc<::slint::VecModel<PrintRow>>,
                preview: RefCell<Option<Arc<$crate::print::preview::Pixels>>>,
            }

            /// Opens the print window over the document.
            pub fn open(ui: &$window, config: Config, source: Arc<dyn Source>, hooks: Hooks) {
                use ::slint::ComponentHandle as _;
                let arabic = config.arabic;
                let weak = ui.as_weak();
                let session = Session::open(config, source, hooks.printers.clone(), move || {
                    let _ =
                        weak.upgrade_in_event_loop(|ui| ui.global::<PrintState>().invoke_refresh());
                });
                let open = Rc::new(Open {
                    session,
                    hooks,
                    shown: RefCell::default(),
                    rows: Rc::default(),
                    preview: RefCell::default(),
                });
                let state = ui.global::<PrintState>();
                state.set_rows(::slint::ModelRc::from(open.rows.clone()));
                state.set_preview(::slint::Image::default());
                let o = open.clone();
                state.on_choose(move |id, index| {
                    o.session.choose(&id, usize::try_from(index).unwrap_or(0))
                });
                let o = open.clone();
                state.on_switch(move |id, on| o.session.switch(&id, on));
                let o = open.clone();
                state.on_write(move |id, text| o.session.write(&id, &text));
                let o = open.clone();
                state.on_step(move |id, up| o.session.step(&id, up));
                let o = open.clone();
                state.on_go_to(move |page| o.session.go_to(usize::try_from(page).unwrap_or(0)));
                let o = open.clone();
                state.on_resize(move |width, height| {
                    let side = |v: i32| u32::try_from(v).unwrap_or(0);
                    o.session.resize(side(width), side(height))
                });
                let o = open.clone();
                state.on_print(move || o.session.print());
                let (o, weak) = (open.clone(), ui.as_weak());
                state.on_save(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    if let Some(path) = (o.hooks.save_as)(&(o.hooks.suggest)(&ui), arabic) {
                        o.session.save(path);
                    }
                });
                let (o, weak) = (open.clone(), ui.as_weak());
                state.on_close(move || {
                    if let Some(ui) = weak.upgrade() {
                        close(&ui, &o, Outcome::None);
                    }
                });
                let (o, weak) = (open.clone(), ui.as_weak());
                state.on_refresh(move || {
                    if let Some(ui) = weak.upgrade() {
                        refresh(&ui, &o, arabic);
                    }
                });
                state.invoke_resize(state.get_room_width(), state.get_room_height());
                refresh(ui, &open, arabic);
                state.set_open(true);
            }

            fn close(ui: &$window, open: &Rc<Open>, outcome: Outcome) {
                use ::slint::ComponentHandle as _;
                let state = ui.global::<PrintState>();
                if !state.get_open() {
                    return;
                }
                state.set_open(false);
                state.set_rows(::slint::ModelRc::default());
                state.set_preview(::slint::Image::default());
                (open.hooks.closed)(ui, outcome);
                // The callbacks hold the session and the document. They
                // cannot be replaced while one of them runs.
                let weak = ui.as_weak();
                ::slint::Timer::single_shot(::std::time::Duration::ZERO, move || {
                    let Some(ui) = weak.upgrade() else { return };
                    let state = ui.global::<PrintState>();
                    if state.get_open() {
                        return;
                    }
                    state.on_choose(|_, _| {});
                    state.on_switch(|_, _| {});
                    state.on_write(|_, _| {});
                    state.on_step(|_, _| {});
                    state.on_go_to(|_| {});
                    state.on_resize(|_, _| {});
                    state.on_print(|| {});
                    state.on_save(|| {});
                    state.on_close(|| {});
                    state.on_refresh(|| {});
                });
            }

            fn refresh(ui: &$window, open: &Rc<Open>, arabic: bool) {
                use ::slint::{ComponentHandle as _, Model as _};
                let view = open.session.view();
                if view.outcome != Outcome::None {
                    close(ui, open, view.outcome);
                    return;
                }
                let state = ui.global::<PrintState>();
                let mut shown = open.shown.borrow_mut();
                for (index, row) in view.rows.iter().enumerate() {
                    if shown.get(index) == Some(row) {
                        continue;
                    }
                    let first = index == 0 || view.rows[index - 1].group != row.group;
                    // The list keeps its place while only the choice changes.
                    let options = match (shown.get(index), open.rows.row_data(index)) {
                        (Some(old), Some(drawn)) if old.options == row.options => drawn.options,
                        _ => ::slint::ModelRc::new(::slint::VecModel::from_iter(
                            row.options.iter().map(::slint::SharedString::from),
                        )),
                    };
                    let drawn = PrintRow {
                        id: row.id.into(),
                        kind: match row.kind {
                            RowKind::Choice => PrintRowKind::Choice,
                            RowKind::Number => PrintRowKind::Number,
                            RowKind::Text => PrintRowKind::Text,
                            RowKind::Switch => PrintRowKind::Switch,
                        },
                        heading: match (first, row.group, arabic) {
                            (false, ..) => "",
                            (_, Group::Printer, false) => "Printer",
                            (_, Group::Printer, true) => "الطابعة",
                            (_, Group::Page, false) => "Page setup",
                            (_, Group::Page, true) => "إعداد الصفحة",
                        }
                        .into(),
                        label: (&row.label).into(),
                        options,
                        index: row.index as i32,
                        text: (&row.text).into(),
                        hint: (&row.hint).into(),
                        checked: row.checked,
                        enabled: row.enabled,
                        shown: row.shown,
                        error: (&row.error).into(),
                    };
                    if index < open.rows.row_count() {
                        open.rows.set_row_data(index, drawn);
                    } else {
                        open.rows.push(drawn);
                    }
                }
                *shown = view.rows;
                let mut preview = open.preview.borrow_mut();
                let same = match (&*preview, &view.preview) {
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    (None, None) => true,
                    _ => false,
                };
                if !same {
                    state.set_preview(view.preview.as_ref().map_or_else(
                        ::slint::Image::default,
                        |p| {
                            ::slint::Image::from_rgba8(
                                ::slint::SharedPixelBuffer::clone_from_slice(
                                    &p.rgba, p.width, p.height,
                                ),
                            )
                        },
                    ));
                    *preview = view.preview;
                }
                state.set_page(view.page as i32);
                state.set_pages(view.pages as i32);
                state.set_position(view.position.into());
                state.set_busy(view.busy);
                state.set_message(view.message.into());
                state.set_failed(view.failed);
                state.set_can_print(view.can_print);
                state.set_can_save(view.can_save);
            }
        }
    };
}
