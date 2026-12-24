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
//!
//! // In the window's `on_close_requested`, before anything else:
//! if print_window::hold_close(&ui) {
//!     return slint::CloseRequestResponse::KeepWindowShown;
//! }
//! ```
pub use maktab_print::*;

use std::path::Path;

/// Where [`crate::files::save`] is to ask for the PDF.
#[doc(hidden)]
pub fn pdf_place(suggested: &Path, arabic: bool) -> crate::files::Save {
    let title = if arabic {
        "حفظ بصيغة PDF"
    } else {
        "Save as PDF"
    };
    crate::files::Save {
        title: title.into(),
        kinds: vec![("PDF".into(), vec!["pdf".into()])],
        folder: suggested
            .parent()
            .filter(|folder| !folder.as_os_str().is_empty())
            .map(Path::to_path_buf),
        name: suggested
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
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
            use ::std::cell::{Cell, RefCell};
            use ::std::path::PathBuf;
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
                /// The window was closed, and what it did: the keyboard goes
                /// back to the document, and the app tells of it.
                pub closed: Box<dyn Fn(&$window, Outcome)>,
                pub printers: Arc<dyn Printers>,
            }

            impl Default for Hooks {
                fn default() -> Self {
                    Self {
                        suggest: Box::new(|_| PathBuf::new()),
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
                /// An answer of the system's window can come after the end.
                closed: Cell<bool>,
            }

            /// Opens the print window over the document. Nothing happens while
            /// it is open already: its choices and its job go on.
            pub fn open(ui: &$window, config: Config, source: Arc<dyn Source>, hooks: Hooks) {
                use ::slint::ComponentHandle as _;
                if ui.global::<PrintState>().get_open() {
                    return;
                }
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
                    closed: Cell::new(false),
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
                let weak = ui.as_weak();
                state.on_print(move || {
                    o.session.print();
                    if let Some(ui) = weak.upgrade() {
                        mark(&ui, &o.session);
                    }
                });
                let (o, weak) = (open.clone(), ui.as_weak());
                state.on_save(move || {
                    use $crate::files::Answer;
                    let Some(ui) = weak.upgrade() else { return };
                    // Asked again after it was held back, it is the same one.
                    let held = o.session.held_place();
                    let place = $crate::print::pdf_place(
                        &held.unwrap_or_else(|| (o.hooks.suggest)(&ui)),
                        ui.global::<PrintState>().get_arabic(),
                    );
                    o.session.choosing();
                    let (o, weak) = (Rc::downgrade(&o), weak.clone());
                    $crate::files::save(ui.window(), place, move |answer| {
                        let Some(o) = o.upgrade().filter(|o| !o.closed.get()) else {
                            return;
                        };
                        match answer {
                            Answer::Files(files) => {
                                files.into_iter().take(1).for_each(|to| o.session.save(to))
                            }
                            Answer::Cancelled => {}
                            Answer::Unavailable => o.session.no_picker(),
                        }
                        if let Some(ui) = weak.upgrade() {
                            mark(&ui, &o.session);
                        }
                    });
                });
                let (o, weak) = (open.clone(), ui.as_weak());
                state.on_close(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    if !hold_close(&ui) {
                        // It can be done without the window having heard.
                        close(&ui, &o, o.session.view().outcome);
                    }
                });
                let (o, weak) = (open.clone(), ui.as_weak());
                state.on_stop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    match o.session.stop() {
                        Some(outcome) => close(&ui, &o, outcome),
                        None => refresh(&ui, &o),
                    }
                });
                let (o, weak) = (open.clone(), ui.as_weak());
                state.on_refresh(move || {
                    if let Some(ui) = weak.upgrade() {
                        refresh(&ui, &o);
                    }
                });
                state.set_asking(false);
                state.invoke_resize(state.get_room_width(), state.get_room_height());
                refresh(ui, &open);
                state.set_open(true);
            }

            /// Whether a job is still on its way to the printer, or a PDF to
            /// its file. The panel then asks the user whether to stop it. An
            /// app calls this when its window is to close, and keeps the
            /// window open on `true`.
            #[allow(dead_code)]
            pub fn hold_close(ui: &$window) -> bool {
                use ::slint::ComponentHandle as _;
                let state = ui.global::<PrintState>();
                let hold = state.get_open() && (state.get_printing() || state.get_saving());
                if hold {
                    state.set_asking(true);
                }
                hold
            }

            /// Whether the print window does something that must not be cut
            /// off: a job on its way, a PDF being written, or the system's
            /// window that asks where to save it. An update that another
            /// window started waits for this, without a question.
            #[allow(dead_code)]
            pub fn busy(ui: &$window) -> bool {
                use ::slint::ComponentHandle as _;
                let state = ui.global::<PrintState>();
                state.get_open()
                    && (state.get_printing() || state.get_saving() || $crate::files::asking())
            }

            /// Closes the print window to make room for a question of the
            /// app, unless it is [`busy`].
            #[allow(dead_code)]
            pub fn dismiss(ui: &$window) {
                use ::slint::ComponentHandle as _;
                let state = ui.global::<PrintState>();
                if state.get_open() && !busy(ui) {
                    state.invoke_close();
                }
            }

            /// At once, for whoever closes the window right now.
            fn mark(ui: &$window, session: &Session) {
                use ::slint::ComponentHandle as _;
                let state = ui.global::<PrintState>();
                state.set_printing(session.printing());
                state.set_saving(session.saving());
                state.set_checking(session.checking());
            }

            fn close(ui: &$window, open: &Rc<Open>, outcome: Outcome) {
                use ::slint::ComponentHandle as _;
                let state = ui.global::<PrintState>();
                if !state.get_open() {
                    return;
                }
                open.closed.set(true);
                state.set_open(false);
                state.set_printing(false);
                state.set_saving(false);
                state.set_checking(false);
                state.set_asking(false);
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
                    state.on_stop(|| {});
                    state.on_refresh(|| {});
                });
            }

            fn refresh(ui: &$window, open: &Rc<Open>) {
                use ::slint::{ComponentHandle as _, Model as _};
                // The language can be switched while the window is open.
                let arabic = ui.global::<PrintState>().get_arabic();
                open.session.speak(arabic);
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
                state.set_printing(view.printing);
                state.set_saving(view.saving);
                state.set_checking(view.checking);
                if !view.printing && !view.saving {
                    // The work ended while the question was open.
                    state.set_asking(false);
                }
                let message = ::slint::SharedString::from(view.message);
                let held = |held: bool| if held { message.clone() } else { "".into() };
                state.set_why_not_printed(held(view.print_held));
                state.set_why_not_saved(if view.paper_only.is_empty() {
                    held(view.save_held)
                } else {
                    view.paper_only.into()
                });
                state.set_message(message);
                state.set_failed(view.failed);
                state.set_notes(view.notes.into());
                state.set_can_print(view.can_print);
                state.set_can_save(view.can_save);
            }
        }
    };
}
