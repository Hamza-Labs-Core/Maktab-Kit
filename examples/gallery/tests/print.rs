// SPDX-License-Identifier: MPL-2.0
//! Drive the print window with pointer and key events, in Arabic and English.
//! The printers only take notes.
#[path = "../../../print/tests/sample/mod.rs"]
mod sample;

use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use maktab_kit::files::{self, Answer, Save};
use maktab_kit::print::session::{Config, Extra, Outcome, Printers};
use maktab_kit::print::setup::Paper;
use maktab_kit::print::system::{JobOptions, Printer, Sides};
use maktab_kit::print::{Cancel, Printout, Result, Setup, Source, Tell};
use maktab_kit_gallery::{
    MaktabHelp, MaktabSettings, PrintSample, PrintState, UnsavedAnswer, print_window,
};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model, SharedString};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Notes {
    jobs: Mutex<Vec<JobOptions>>,
    /// The printer does not get on with the job.
    stuck: AtomicBool,
}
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
    fn print(&self, _: &Printout, options: &JobOptions, cancel: &Cancel) -> Result<()> {
        self.jobs.lock().unwrap().push(options.clone());
        while self.stuck.load(Ordering::Relaxed) {
            cancel.check()?;
            cancel.tell(3, 7);
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
}

struct Bed {
    ui: PrintSample,
    notes: Arc<Notes>,
    closed: Rc<RefCell<Vec<Outcome>>>,
    /// Where the system's window was asked to save.
    asked: Rc<RefCell<Vec<Save>>>,
}

fn bed(arabic: bool, typed: Option<PathBuf>) -> Bed {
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
    let asked = Rc::new(RefCell::new(Vec::new()));
    let log = asked.clone();
    files::stand_in_save(move |save| {
        log.borrow_mut().push(save.clone());
        match &typed {
            Some(path) => Answer::Files(vec![path.clone()]),
            None => Answer::Cancelled,
        }
    });
    let log = closed.clone();
    print_window::open(
        &ui,
        config,
        Arc::new(sample::Report),
        print_window::Hooks {
            suggest: Box::new(|_| Path::new("Reports").join("Report.pdf")),
            closed: Box::new(move |_, outcome| log.borrow_mut().push(outcome)),
            printers: notes.clone(),
        },
    );
    let bed = Bed {
        ui,
        notes,
        closed,
        asked,
    };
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
    /// Lets the job end, without the window hearing of it.
    fn printed_unheard(&self) {
        self.notes.stuck.store(false, Ordering::Relaxed);
        let end = Instant::now() + Duration::from_secs(60);
        while self.notes.jobs.lock().unwrap().is_empty() {
            assert!(Instant::now() < end, "never printed");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(500));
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
    assert_eq!(bed.notes.jobs.lock().unwrap()[0].title, "Again");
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

/// The language is chosen in Settings, which opens over the print window. All
/// of the window changes with it, and nothing that was chosen in it.
#[test]
fn the_language_changes_while_it_is_open() {
    let bed = bed(false, None);
    bed.state().invoke_choose("paper".into(), 5);
    bed.settle();
    let words = || {
        let mut out: Vec<SharedString> = vec![bed.state().get_position()];
        for row in bed.state().get_rows().iter() {
            out.extend([row.heading, row.label, row.hint]);
            // The names of printers and papers are the same in both.
            if !matches!(row.id.as_str(), "printer" | "paper") {
                out.extend(row.options.iter());
            }
        }
        out.retain(|text| text.contains(char::is_alphabetic));
        out
    };
    let arabic = |text: &str| text.contains(|c| matches!(c, '\u{620}'..='\u{64a}'));
    let english = words();
    assert!(!english.iter().any(|text| arabic(text)), "{english:?}");
    let left = bed.element("Print").absolute_position().x;
    bed.ui.set_rtl(true);
    // The window does this by itself, without news from the printer.
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(50));
    let other = words();
    assert!(other.iter().all(|text| arabic(text)), "{other:?}");
    assert_eq!(english.len(), other.len());
    assert_eq!(bed.value("الورق"), "Letter");
    assert!(bed.element("طباعة").absolute_position().x > left + 400.);
    bed.click(&bed.element("حفظ بصيغة PDF"));
    assert_eq!(bed.asked.borrow()[0].title, "حفظ بصيغة PDF");
    bed.ui.set_rtl(false);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(50));
    assert_eq!(words(), english);
    assert_eq!(bed.value("Paper"), "Letter");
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
    let notes = bed.notes.jobs.lock().unwrap();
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
fn a_name_that_was_typed_without_its_ending_gets_it() {
    let folder = tempfile::tempdir().unwrap();
    let bed = bed(false, Some(folder.path().join("contract")));
    bed.click(&bed.element("Save as PDF"));
    bed.wait(|s| !s.get_open());
    let asked = bed.asked.borrow();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].name, "Report.pdf");
    assert_eq!(asked[0].folder.as_deref(), Some(Path::new("Reports")));
    let path = folder.path().join("contract.pdf");
    assert!(path.is_file());
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
    assert_eq!(*bed.closed.borrow(), [Outcome::Saved(path)]);
}

#[test]
fn an_answer_after_the_end_writes_nothing() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("late.pdf");
    let bed = bed(false, None);
    let (weak, late) = (bed.ui.as_weak(), path.clone());
    files::stand_in_save(move |_| {
        weak.unwrap().global::<PrintState>().invoke_close();
        Answer::Files(vec![late.clone()])
    });
    bed.click(&bed.element("Save as PDF"));
    assert!(!bed.state().get_open());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(5));
    assert!(!path.exists());
    assert_eq!(*bed.closed.borrow(), [Outcome::None]);
}

#[test]
fn says_when_the_desktop_has_no_window_for_files() {
    let bed = bed(false, None);
    files::stand_in_save(|_| Answer::Unavailable);
    bed.click(&bed.element("Save as PDF"));
    bed.wait(|s| s.get_failed());
    assert!(bed.state().get_message().contains("zenity"));
    assert!(bed.state().get_open() && bed.state().get_can_save());
}

#[test]
fn asks_before_it_stops_a_running_job() {
    for (arabic, print, page, keep, stop) in [
        (
            false,
            "Print",
            "Page 3 of 7",
            "Keep printing",
            "Stop printing",
        ),
        (
            true,
            "طباعة",
            "الصفحة 3 من 7",
            "متابعة الطباعة",
            "إيقاف الطباعة",
        ),
    ] {
        let bed = bed(arabic, None);
        assert!(!print_window::hold_close(&bed.ui), "nothing to lose yet");
        bed.notes.stuck.store(true, Ordering::Relaxed);
        bed.click(&bed.element(print));
        bed.wait(|s| s.get_message() == page);
        bed.key(Key::Escape);
        bed.wait(|s| s.get_asking());
        assert!(bed.state().get_open());
        // The keyboard is on the answer that loses nothing.
        bed.element(keep);
        bed.key(Key::Return);
        bed.wait(|s| !s.get_asking());
        assert!(bed.state().get_open() && bed.state().get_printing());
        // The window of the app is to close.
        assert!(print_window::hold_close(&bed.ui));
        bed.wait(|s| s.get_asking());
        bed.click(&bed.element(stop));
        assert!(!bed.state().get_open());
        assert_eq!(*bed.closed.borrow(), [Outcome::Stopped]);
        assert!(!print_window::hold_close(&bed.ui));
    }
}

/// The document, which takes its time over another paper.
struct Slow(Arc<AtomicBool>);
impl Source for Slow {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        while setup.paper != Paper::Document && self.0.load(Ordering::Relaxed) {
            cancel.check()?;
            std::thread::sleep(Duration::from_millis(1));
        }
        sample::Report.build(setup, cancel)
    }
}

#[test]
fn asks_before_it_loses_a_pdf() {
    for (arabic, keep, stop) in [
        (false, "Keep saving", "Stop saving"),
        (true, "متابعة الحفظ", "إيقاف الحفظ"),
    ] {
        for stopped in [false, true] {
            let folder = tempfile::tempdir().unwrap();
            let path = folder.path().join("long.pdf");
            let bed = bed(arabic, Some(path.clone()));
            bed.state().invoke_close();
            bed.closed.take();
            let (slow, log) = (Arc::new(AtomicBool::new(true)), bed.closed.clone());
            print_window::open(
                &bed.ui,
                Config::new(arabic, "Long"),
                Arc::new(Slow(slow.clone())),
                print_window::Hooks {
                    closed: Box::new(move |_, outcome| log.borrow_mut().push(outcome)),
                    printers: bed.notes.clone(),
                    ..Default::default()
                },
            );
            bed.settle();
            bed.state().invoke_choose("paper".into(), 2);
            bed.state().invoke_save();
            bed.wait(|s| s.get_saving());
            assert!(print_window::hold_close(&bed.ui));
            bed.wait(|s| s.get_asking());
            bed.element(keep);
            if stopped {
                bed.click(&bed.element(stop));
                assert!(!bed.state().get_open());
                assert_eq!(*bed.closed.borrow(), [Outcome::None]);
                assert!(!path.exists());
            } else {
                bed.key(Key::Return);
                bed.wait(|s| !s.get_asking());
                slow.store(false, Ordering::Relaxed);
                bed.wait(|s| !s.get_open());
                assert_eq!(*bed.closed.borrow(), [Outcome::Saved(path.clone())]);
                assert!(path.is_file());
            }
            assert!(!print_window::hold_close(&bed.ui));
        }
    }
}

#[test]
fn a_job_that_was_done_before_the_answer_is_printed() {
    let bed = bed(false, None);
    bed.notes.stuck.store(true, Ordering::Relaxed);
    bed.state().invoke_print();
    assert!(print_window::hold_close(&bed.ui));
    bed.printed_unheard();
    bed.state().invoke_stop();
    assert_eq!(*bed.closed.borrow(), [Outcome::Printed]);
}

#[test]
fn a_job_that_was_done_at_once_is_told_on_close() {
    let bed = bed(false, None);
    bed.state().invoke_print();
    bed.printed_unheard();
    // It was done before the window asked whether it is printing.
    bed.state().set_printing(false);
    bed.state().invoke_close();
    assert_eq!(*bed.closed.borrow(), [Outcome::Printed]);
}

#[test]
fn the_question_goes_when_the_job_is_done() {
    let bed = bed(false, None);
    bed.notes.stuck.store(true, Ordering::Relaxed);
    bed.click(&bed.element("Print"));
    bed.wait(|s| s.get_printing());
    bed.key(Key::Escape);
    bed.wait(|s| s.get_asking());
    bed.notes.stuck.store(false, Ordering::Relaxed);
    bed.wait(|s| !s.get_open());
    assert!(!bed.state().get_asking());
    assert_eq!(*bed.closed.borrow(), [Outcome::Printed]);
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

/// What the question about unsaved changes was answered.
fn answers(bed: &Bed) -> Rc<RefCell<Vec<UnsavedAnswer>>> {
    let log = Rc::new(RefCell::new(Vec::new()));
    let sink = log.clone();
    bed.ui
        .on_answered(move |answer| sink.borrow_mut().push(answer));
    log
}

fn turn() {
    for _ in 0..3 {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(5));
    }
}

fn asks_about_changes(bed: &Bed) -> bool {
    ElementHandle::find_by_accessible_label(&bed.ui, "Discard changes")
        .next()
        .is_some()
}

#[test]
fn the_question_about_changes_takes_the_place_of_an_idle_print_window() {
    let bed = bed(false, None);
    let log = answers(&bed);
    bed.ui.set_asks_unsaved(true);
    turn();
    assert!(!bed.state().get_open());
    assert_eq!(*bed.closed.borrow(), [Outcome::None]);
    assert!(bed.ui.get_asks_unsaved() && asks_about_changes(&bed));

    // Nor does a print window come up over it.
    print_window::open(
        &bed.ui,
        Config::new(false, "Over the question"),
        Arc::new(sample::Report),
        print_window::Hooks {
            printers: bed.notes.clone(),
            ..Default::default()
        },
    );
    turn();
    assert!(!bed.state().get_open());
    assert!(bed.ui.get_asks_unsaved() && asks_about_changes(&bed));
    assert!(log.borrow().is_empty());
    // The keyboard is on Save.
    bed.key(Key::Return);
    assert_eq!(log.take(), [UnsavedAnswer::Save]);
}

#[test]
fn a_running_job_is_asked_about_before_the_changes() {
    let bed = bed(false, None);
    let log = answers(&bed);
    bed.notes.stuck.store(true, Ordering::Relaxed);
    bed.state().invoke_print();
    bed.wait(|s| s.get_printing());
    // The second time its question is open already.
    for _ in 0..2 {
        bed.ui.set_asks_unsaved(true);
        turn();
        assert_eq!(log.take(), [UnsavedAnswer::Keep]);
        assert!(!bed.ui.get_asks_unsaved() && !asks_about_changes(&bed));
        assert!(bed.state().get_open() && bed.state().get_asking());
    }
    // It has the keyboard, on the answer that loses nothing.
    bed.key(Key::Return);
    bed.wait(|s| !s.get_asking());
    assert!(bed.state().get_open() && bed.state().get_printing());
    assert!(bed.closed.borrow().is_empty());

    // Stopped, there is nothing before the question any more.
    bed.ui.set_asks_unsaved(true);
    turn();
    bed.click(&bed.element("Stop printing"));
    assert_eq!(*bed.closed.borrow(), [Outcome::Stopped]);
    log.take();
    bed.ui.set_asks_unsaved(true);
    turn();
    assert!(asks_about_changes(&bed));
}

#[test]
fn opened_twice_it_goes_on_with_its_job() {
    let bed = bed(false, None);
    let again = || {
        print_window::open(
            &bed.ui,
            Config::new(false, "Again"),
            Arc::new(sample::Report),
            print_window::Hooks {
                printers: bed.notes.clone(),
                ..Default::default()
            },
        );
    };
    bed.click(&bed.element("Next page"));
    bed.settle();
    again();
    bed.settle();
    assert_eq!(bed.state().get_position(), "2 of 3", "a new window");
    assert!(!print_window::busy(&bed.ui));

    bed.notes.stuck.store(true, Ordering::Relaxed);
    bed.state().invoke_print();
    assert!(print_window::busy(&bed.ui), "at once");
    bed.wait(|s| s.get_printing());
    again();
    print_window::dismiss(&bed.ui);
    assert!(bed.state().get_open() && !bed.state().get_asking());
    bed.notes.stuck.store(false, Ordering::Relaxed);
    bed.wait(|s| !s.get_open());
    assert_eq!(*bed.closed.borrow(), [Outcome::Printed]);
    assert_eq!(bed.notes.jobs.lock().unwrap().len(), 1);
}

#[test]
fn an_idle_window_makes_room() {
    let bed = bed(false, None);
    print_window::dismiss(&bed.ui);
    assert!(!bed.state().get_open());
    assert_eq!(*bed.closed.borrow(), [Outcome::None]);
    print_window::dismiss(&bed.ui);
    assert_eq!(bed.closed.borrow().len(), 1);
}

/// In a low window the notes scroll, and nothing pushes the buttons out.
#[test]
fn long_notes_scroll_in_a_low_window() {
    thread_local!(static BACKEND: () = i_slint_backend_testing::init_no_event_loop());
    BACKEND.with(|()| ());
    let turn = || i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    let why = "الملف محمي بكلمة مرور، ولا تُحفظ نسخة بلا حماية.";
    let notes = [
        why,
        "لا يُطبع تعليقان على هذا المستند.",
        "تستخدم الطابعة مقاس ورق واحدًا لكل الصفحات. تُصغَّر الصفحات الأكبر.",
        "تعذّر تجهيز ثلاث صفحات، وتُطبع بيضاء.",
    ]
    .join(" ")
    .repeat(3);
    for news in ["", "تعذّر رسم بعض أجزاء هذا المستند."] {
        let ui = PrintSample::new().unwrap();
        ui.set_rtl(true);
        ui.set_tall(420.);
        let state = ui.global::<PrintState>();
        state.set_can_print(true);
        state.set_message(news.into());
        state.set_failed(!news.is_empty());
        state.set_notes(notes.as_str().into());
        state.set_why_not_saved(why.into());
        state.set_open(true);
        ui.show().unwrap();
        turn();
        let button = |label| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .filter(|e| e.accessible_role() == Some(AccessibleRole::Button))
                .last()
                .unwrap()
        };
        let (save, print) = (button("حفظ بصيغة PDF"), button("طباعة"));
        for one in [&save, &print] {
            assert!(one.absolute_position().y + one.size().height <= 420.);
        }
        assert_eq!(save.accessible_enabled(), Some(false));
        assert_eq!(save.accessible_description().unwrap(), why);
        let text = || {
            let text = ElementHandle::find_by_accessible_label(&ui, &notes)
                .next()
                .expect("the notes");
            let top = text.absolute_position().y;
            (top, top + text.size().height)
        };
        let (first, end) = text();
        assert!(first > 40. && end > print.absolute_position().y, "{end}");
        let key = |key: Key| {
            let text = SharedString::from(key);
            let window = ui.window();
            window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            window.dispatch_event(WindowEvent::KeyReleased { text });
            turn();
        };
        let reached = (0..6).any(|_| {
            key(Key::Tab);
            key(Key::DownArrow);
            text().0 < first
        });
        assert!(reached, "the keyboard reaches the notes");
        for _ in 0..60 {
            key(Key::DownArrow);
        }
        assert!(text().1 <= print.absolute_position().y, "to the last line");
        for _ in 0..60 {
            key(Key::UpArrow);
        }
        assert_eq!(text().0, first);
        let region = ElementHandle::find_by_accessible_label(&ui, "ملاحظات")
            .next()
            .expect("the notes have a name");
        assert_eq!(region.accessible_role(), Some(AccessibleRole::Groupbox));
        assert_eq!(region.accessible_description().unwrap(), notes);
        // And so does the wheel.
        let at = print.absolute_position();
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(at.x + 5., first + 10.),
            delta_x: 0.,
            delta_y: -60.,
        });
        turn();
        assert!(text().0 < first);
        // Other notes are read from their start.
        state.set_notes(format!("{notes} ").as_str().into());
        turn();
        let other = ElementHandle::find_by_accessible_label(&ui, &format!("{notes} "))
            .next()
            .unwrap();
        assert_eq!(other.absolute_position().y, first);
    }
}

/// Finds something, once it may.
struct Closer(Arc<AtomicBool>);
impl Source for Closer {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        sample::Report.build(setup, cancel)
    }
    fn look(&self, _: &Setup, _: usize, cancel: &Cancel, tell: &Tell<'_>) -> Result<()> {
        while !self.0.load(Ordering::Relaxed) {
            cancel.check()?;
            std::thread::sleep(Duration::from_millis(1));
        }
        tell(vec![(
            "Page 2 has a broken picture.".into(),
            "في الصفحة 2 صورة تالفة.".into(),
        )]);
        Ok(())
    }
}

/// A key that is held down starts a job once. It does not also confirm what the
/// window says about the pages then.
#[test]
fn a_key_held_down_confirms_nothing() {
    for (on_button, text) in [
        (false, SharedString::from(Key::Return)),
        (true, Key::Return.into()),
        (true, " ".into()),
    ] {
        let mut bed = bed(false, None);
        bed.state().invoke_close();
        bed.notes = Arc::new(Notes::default());
        let may = Arc::new(AtomicBool::new(false));
        print_window::open(
            &bed.ui,
            Config::new(false, "Report"),
            Arc::new(Closer(may.clone())),
            print_window::Hooks {
                printers: bed.notes.clone(),
                ..Default::default()
            },
        );
        bed.settle();
        if on_button {
            // Backwards from the panel is its last button.
            bed.key(Key::Backtab);
        }
        let send = |event| bed.ui.window().dispatch_event(event);
        send(WindowEvent::KeyPressed { text: text.clone() });
        assert!(bed.state().get_printing(), "the key prints");
        bed.wait(|s| s.get_checking());
        if !on_button {
            bed.state().invoke_close();
            bed.wait(|s| s.get_asking());
            let words = "Nothing was printed yet. Stop?";
            assert!(
                ElementHandle::find_by_accessible_label(&bed.ui, words)
                    .next()
                    .is_some()
            );
            // Nor does it answer that question.
            send(WindowEvent::KeyPressRepeated { text: text.clone() });
            assert!(bed.state().get_asking());
        }
        may.store(true, Ordering::Relaxed);
        bed.wait(|s| !s.get_printing());
        assert!(!bed.state().get_asking());
        std::thread::sleep(Duration::from_millis(800));
        for _ in 0..5 {
            send(WindowEvent::KeyPressRepeated { text: text.clone() });
        }
        assert!(bed.state().get_open() && !bed.state().get_printing());
        assert!(bed.notes.jobs.lock().unwrap().is_empty());
        send(WindowEvent::KeyReleased { text });
        assert!(bed.state().get_notes().contains("Page 2"));
        // A screen reader says so on the button.
        let words = bed.state().get_message();
        assert!(words.contains("Nothing was printed yet."));
        let print = bed.element("Print");
        assert_eq!(print.accessible_description().unwrap(), words);
        let save = bed.element("Save as PDF");
        assert_eq!(save.accessible_description().unwrap_or_default(), "");
        bed.click(&print);
        bed.wait(|s| !s.get_open());
        assert_eq!(bed.notes.jobs.lock().unwrap().len(), 1);
    }
}

/// Asked again after the PDF was held back, the window suggests the same place.
#[test]
fn a_held_pdf_keeps_its_place() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("Chosen.pdf");
    let mut bed = bed(false, Some(path.clone()));
    bed.state().invoke_close();
    bed.notes = Arc::new(Notes::default());
    let may = Arc::new(AtomicBool::new(false));
    print_window::open(
        &bed.ui,
        Config::new(false, "Report"),
        Arc::new(Closer(may.clone())),
        print_window::Hooks {
            suggest: Box::new(|_| Path::new("Reports").join("Report.pdf")),
            printers: bed.notes.clone(),
            ..Default::default()
        },
    );
    bed.settle();
    bed.click(&bed.element("Save as PDF"));
    bed.wait(|s| s.get_checking());
    may.store(true, Ordering::Relaxed);
    bed.wait(|s| !s.get_saving());
    let words = bed.state().get_message();
    assert!(words.contains("The PDF was not saved yet.") && !path.exists());
    let save = bed.element("Save as PDF");
    assert_eq!(save.accessible_description().unwrap(), words);
    let print = bed.element("Print");
    assert_eq!(print.accessible_description().unwrap_or_default(), "");
    bed.click(&save);
    bed.wait(|s| !s.get_open());
    assert!(path.exists());
    let asked = bed.asked.borrow();
    let places: Vec<_> = asked
        .iter()
        .map(|s| (s.folder.as_deref(), &*s.name))
        .collect();
    assert_eq!(
        places,
        [
            (Some(Path::new("Reports")), "Report.pdf"),
            (Some(folder.path()), "Chosen.pdf"),
        ]
    );
}
