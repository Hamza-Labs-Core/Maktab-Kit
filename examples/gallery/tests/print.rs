// SPDX-License-Identifier: MPL-2.0
//! Drive the print window with pointer and key events, in Arabic and English.
//! The printers only take notes.
#[path = "../../../print/tests/sample/mod.rs"]
mod sample;

use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use maktab_kit::print::session::{Config, Extra, Outcome, Printers};
use maktab_kit::print::system::{JobOptions, Printer, Sides};
use maktab_kit::print::{Cancel, Printout, Result};
use maktab_kit_gallery::{MaktabHelp, MaktabSettings, PrintSample, PrintState, print_window};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, SharedString};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Notes(Mutex<Vec<JobOptions>>);
impl Printers for Notes {
    fn list(&self) -> Result<Vec<Printer>> {
        let printer = |name: &str| Printer {
            name: name.into(),
            title: name.into(),
            default: name == "First",
            duplex: true,
            color: true,
        };
        Ok(vec![printer("First"), printer("Second")])
    }
    fn print(&self, _: &Printout, options: &JobOptions, _: &Cancel) -> Result<()> {
        self.0.lock().unwrap().push(options.clone());
        Ok(())
    }
}

struct Bed {
    ui: PrintSample,
    notes: Arc<Notes>,
    closed: Rc<RefCell<Vec<Outcome>>>,
}

fn bed(arabic: bool, path: Option<std::path::PathBuf>) -> Bed {
    thread_local!(static BACKEND: () = i_slint_backend_testing::init_no_event_loop());
    BACKEND.with(|()| ());
    let ui = PrintSample::new().unwrap();
    ui.set_rtl(arabic);
    ui.show().unwrap();
    let (notes, closed) = (
        Arc::new(Notes::default()),
        Rc::new(RefCell::new(Vec::new())),
    );
    let mut config = Config::new(arabic, "Report");
    config.extras.push(Extra {
        id: "comments",
        label: ("Comments", "التعليقات"),
        choices: Vec::new(),
    });
    let log = closed.clone();
    print_window::open(
        &ui,
        config,
        Arc::new(sample::Report),
        print_window::Hooks {
            save_as: Box::new(move |_, _| path.clone()),
            closed: Box::new(move |_, outcome| log.borrow_mut().push(outcome)),
            printers: notes.clone(),
            ..Default::default()
        },
    );
    let bed = Bed { ui, notes, closed };
    bed.settle();
    bed
}

impl Bed {
    fn state(&self) -> PrintState<'_> {
        self.ui.global::<PrintState>()
    }
    /// Waits until the document is drawn for the last choice.
    fn settle(&self) {
        self.wait(|s| s.get_can_print() && !s.get_busy() && s.get_preview().size().width > 0);
    }
    fn wait(&self, ready: impl Fn(&PrintState<'_>) -> bool) {
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            // The panel comes with the next turn of the event loop.
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(5));
            self.state().invoke_refresh();
            if ready(&self.state()) {
                // The fields take over what changed.
                i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(5));
                return;
            }
            assert!(Instant::now() < end, "never ready");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    /// The control with this name. The title bar and the page under the panel
    /// can have one of the same name; the panel comes last.
    fn element(&self, label: &str) -> ElementHandle {
        ElementHandle::find_by_accessible_label(&self.ui, label)
            .filter(|e| {
                !matches!(
                    e.accessible_role(),
                    None | Some(AccessibleRole::Text | AccessibleRole::Groupbox)
                )
            })
            .last()
            .unwrap_or_else(|| panic!("no control named {label:?}"))
    }
    fn click(&self, element: &ElementHandle) {
        let (p, s) = (element.absolute_position(), element.size());
        self.click_at(p.x + s.width / 2., p.y + s.height / 2.);
    }
    fn click_at(&self, x: f32, y: f32) {
        let position = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        for event in [
            WindowEvent::PointerMoved { position },
            WindowEvent::PointerPressed { position, button },
            WindowEvent::PointerReleased { position, button },
        ] {
            self.ui.window().dispatch_event(event);
        }
    }
    fn key(&self, text: impl Into<SharedString>) {
        let text = text.into();
        self.ui
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        self.ui
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    }
    fn value(&self, label: &str) -> String {
        self.element(label)
            .accessible_value()
            .unwrap_or_default()
            .into()
    }
}

/// Closed and opened before a frame is drawn, the panel stays the same one and
/// has no new size to tell.
#[test]
fn it_opens_again_in_the_same_frame() {
    let mut bed = bed(false, None);
    bed.state().invoke_close();
    assert!(!bed.state().get_open());
    bed.notes = Arc::new(Notes::default());
    print_window::open(
        &bed.ui,
        Config::new(false, "Again"),
        Arc::new(sample::Report),
        print_window::Hooks {
            printers: bed.notes.clone(),
            ..Default::default()
        },
    );
    assert_eq!(bed.state().get_preview().size().width, 0);
    bed.settle();
    bed.state().invoke_print();
    bed.wait(|s| !s.get_open());
    assert_eq!(bed.notes.0.lock().unwrap()[0].title, "Again");
}

#[test]
fn every_choice_has_a_name_and_a_role() {
    for (arabic, names) in [
        (
            false,
            [
                "Printer",
                "Copies",
                "Color",
                "Sides",
                "Pages",
                "Paper",
                "Orientation",
                "Margins",
                "Scale",
                "Comments",
            ],
        ),
        (
            true,
            [
                "الطابعة",
                "النسخ",
                "اللون",
                "الوجهان",
                "الصفحات",
                "الورق",
                "الاتجاه",
                "الهوامش",
                "التحجيم",
                "التعليقات",
            ],
        ),
    ] {
        let bed = bed(arabic, None);
        for (index, name) in names.iter().enumerate() {
            // A group has the name of its first choice; only one is a control.
            let role = ElementHandle::find_by_accessible_label(&bed.ui, name)
                .filter_map(|e| e.accessible_role())
                .find(|r| *r != AccessibleRole::Text);
            let wanted = match index {
                1 | 4 => AccessibleRole::TextInput,
                9 => AccessibleRole::Switch,
                _ => AccessibleRole::Combobox,
            };
            assert_eq!(role, Some(wanted), "{name}");
        }
    }
}

#[test]
fn a_list_is_picked_from_with_the_pointer_and_the_keyboard() {
    let bed = bed(false, None);
    assert_eq!(bed.value("Paper"), "As in the document");
    let paper = bed.element("Paper");
    bed.click(&paper);
    // The list lies 4 pixels under the control, and Letter is its sixth line.
    let (p, s) = (paper.absolute_position(), paper.size());
    bed.click_at(p.x + s.width / 2., p.y + s.height + 8. + 5. * 30. + 15.);
    bed.settle();
    assert_eq!(bed.value("Paper"), "Letter");
    // The keyboard is on the choice now: up from Letter to B5, and into the
    // list, up again to A5.
    bed.key(Key::UpArrow);
    bed.settle();
    assert_eq!(bed.value("Paper"), "B5");
    bed.key(" ");
    bed.key(Key::UpArrow);
    bed.key(Key::Return);
    bed.settle();
    assert_eq!(bed.value("Paper"), "A5");
    // Escape closes the list and not the window.
    bed.key(" ");
    bed.key(Key::Escape);
    assert!(bed.state().get_open());
    assert_eq!(bed.value("Paper"), "A5");
    bed.key(Key::Escape);
    assert!(!bed.state().get_open());
}

#[test]
fn help_and_settings_open_over_it() {
    let bed = bed(false, None);
    let log = Rc::new(RefCell::new(Vec::new()));
    let (help, settings) = (
        bed.ui.global::<MaktabHelp>(),
        bed.ui.global::<MaktabSettings>(),
    );
    help.set_ready(true);
    settings.set_ready(true);
    let sink = log.clone();
    help.on_open(move |_| sink.borrow_mut().push("help"));
    let sink = log.clone();
    settings.on_open(move || sink.borrow_mut().push("settings"));
    let comma = || {
        let window = bed.ui.window();
        let text = SharedString::from(Key::Control);
        window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        bed.key(",");
        window.dispatch_event(WindowEvent::KeyReleased { text });
    };
    bed.key(Key::F1);
    comma();
    assert_eq!(log.take(), ["help", "settings"]);
    // From an open list too, which closes.
    bed.click(&bed.element("Paper"));
    bed.key(Key::F1);
    assert_eq!(log.take(), ["help"]);
    bed.key(Key::DownArrow);
    bed.settle();
    assert_ne!(bed.value("Paper"), "As in the document");
    assert!(bed.state().get_open());
}

#[test]
fn prints_with_the_keyboard_alone() {
    let bed = bed(false, None);
    // Tab from the top: close, printer, copies.
    for _ in 0..3 {
        bed.key(Key::Tab);
    }
    bed.key("4");
    bed.key(Key::UpArrow);
    bed.settle();
    assert_eq!(bed.value("Copies"), "5");
    bed.click(&bed.element("Print"));
    bed.wait(|s| !s.get_open());
    let notes = bed.notes.0.lock().unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(
        (notes[0].printer.as_str(), notes[0].copies, notes[0].sides),
        ("First", 5, Sides::One)
    );
    assert_eq!(*bed.closed.borrow(), [Outcome::Printed]);
}

#[test]
fn tab_stays_in_the_panel_and_clicks_do_not_go_through() {
    let bed = bed(false, None);
    for _ in 0..60 {
        bed.key(Key::Tab);
        assert!(bed.state().get_open());
    }
    for _ in 0..60 {
        bed.key(Key::Backtab);
    }
    let under = bed.element("Under the panel");
    bed.click(&under);
    assert_eq!(bed.ui.get_under_clicks(), 0);
}

#[test]
fn saves_a_pdf_or_thinks_again() {
    let again = bed(true, None);
    again.click(&again.element("حفظ بصيغة PDF"));
    assert!(again.state().get_open(), "nothing was chosen: still there");
    drop(again);

    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("report.pdf");
    let bed = bed(true, Some(path.clone()));
    bed.click(&bed.element("حفظ بصيغة PDF"));
    bed.wait(|s| !s.get_open());
    assert_eq!(*bed.closed.borrow(), [Outcome::Saved(path.clone())]);
    assert!(std::fs::read(path).unwrap().starts_with(b"%PDF-"));
}

#[test]
fn turns_pages_and_can_be_opened_again() {
    let bed = bed(false, None);
    bed.click(&bed.element("Next page"));
    bed.settle();
    assert_eq!(bed.state().get_position(), "2 of 3");
    bed.click(&bed.element("Previous page"));
    bed.settle();
    assert_eq!(bed.state().get_page(), 0);
    bed.click(&bed.element("Close"));
    assert!(!bed.state().get_open());
    assert_eq!(*bed.closed.borrow(), [Outcome::None]);
    // The document is let go of once the window is closed, and the next one
    // that is opened is not closed with it.
    print_window::open(
        &bed.ui,
        Config::new(false, "Again"),
        Arc::new(sample::Report),
        print_window::Hooks {
            printers: bed.notes.clone(),
            ..Default::default()
        },
    );
    slint::platform::update_timers_and_animations();
    bed.settle();
    assert_eq!(bed.state().get_position(), "1 of 3");
}
