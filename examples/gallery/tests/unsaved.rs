// SPDX-License-Identifier: MPL-2.0
//! The question about unsaved changes: every answer by keyboard, pointer and
//! screen reader, held keys, the focus before and after it, both directions
//! and narrow windows.
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use maktab_kit_gallery::{RecoveredAnswer, Tokens, UnsavedAnswer, UnsavedOccasion, UnsavedPreview};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{Color, ComponentHandle, LogicalPosition, LogicalSize, SharedString};
use std::{cell::RefCell, rc::Rc, time::Duration};

type Log = Rc<RefCell<Vec<UnsavedAnswer>>>;

fn preview() -> (UnsavedPreview, Log) {
    i_slint_backend_testing::init_no_event_loop();
    let ui = UnsavedPreview::new().unwrap();
    maktab_kit::install_unsaved! { ui: ui, types: maktab_kit_gallery }
    let log = shown(&ui);
    (ui, log)
}

fn shown(ui: &UnsavedPreview) -> Log {
    // The kit starts in Arabic.
    ui.global::<Tokens>().set_rtl(false);
    ui.window().set_size(LogicalSize::new(900., 600.));
    ui.show().unwrap();
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    ui.invoke_edit();
    let log = Log::default();
    let sink = log.clone();
    ui.on_answered(move |answer| sink.borrow_mut().push(answer));
    log
}

fn wait(milliseconds: u64) {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(milliseconds));
}

/// Ask, and let the question appear: Slint makes it a moment later.
fn open(ui: &UnsavedPreview) {
    ui.set_asking(true);
    wait(0);
}

/// As long as a click on a question that just appeared says nothing.
fn read_it() {
    wait(600);
}

fn down(ui: &UnsavedPreview, key: impl Into<SharedString>) {
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
}

fn again(ui: &UnsavedPreview, key: impl Into<SharedString>) {
    ui.window()
        .dispatch_event(WindowEvent::KeyPressRepeated { text: key.into() });
}

fn up(ui: &UnsavedPreview, key: impl Into<SharedString>) {
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
}

fn press(ui: &UnsavedPreview, key: impl Into<SharedString>) {
    let key = key.into();
    down(ui, key.clone());
    up(ui, key);
}

fn click(ui: &UnsavedPreview, position: LogicalPosition) {
    pointer_down(ui, position);
    pointer_up(ui, position);
}

fn pointer_down(ui: &UnsavedPreview, position: LogicalPosition) {
    let button = PointerEventButton::Left;
    ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
}

fn pointer_up(ui: &UnsavedPreview, position: LogicalPosition) {
    let button = PointerEventButton::Left;
    ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
}

fn middle(ui: &UnsavedPreview, label: &str) -> LogicalPosition {
    let b = button(ui, label);
    let (p, s) = (b.absolute_position(), b.size());
    LogicalPosition::new(p.x + s.width / 2., p.y + s.height / 2.)
}

/// Beside the box, at the bottom of the window.
const BESIDE: LogicalPosition = LogicalPosition { x: 4., y: 590. };

/// The words of the three buttons, in reading order.
fn words(rtl: bool, occasion: UnsavedOccasion) -> [&'static str; 3] {
    match (rtl, occasion == UnsavedOccasion::Update) {
        (false, false) => ["Save", "Keep editing", "Discard changes"],
        (false, true) => ["Save", "Cancel update", "Discard changes"],
        (true, false) => ["حفظ", "متابعة التحرير", "تجاهل التغييرات"],
        (true, true) => ["حفظ", "إلغاء التحديث", "تجاهل التغييرات"],
    }
}

/// The button with these words. The title bar has a "Save" too, which is an
/// icon at the top of the window.
fn button(ui: &UnsavedPreview, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(ui, label)
        .filter(|e| e.accessible_role() == Some(AccessibleRole::Button))
        .find(|e| e.absolute_position().y > 40.)
        .unwrap_or_else(|| panic!("no button {label:?}"))
}

fn dialog(ui: &UnsavedPreview, title: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(ui, title)
        .find(|e| e.accessible_role() == Some(AccessibleRole::Groupbox))
        .unwrap_or_else(|| panic!("no question {title:?}"))
}

const ANSWERS: [UnsavedAnswer; 3] = [
    UnsavedAnswer::Save,
    UnsavedAnswer::Keep,
    UnsavedAnswer::Discard,
];

#[test]
fn every_answer_by_keyboard_and_pointer() {
    let (ui, log) = preview();
    for (rtl, width) in [(false, 900.), (true, 900.), (false, 360.), (true, 360.)] {
        ui.global::<Tokens>().set_rtl(rtl);
        ui.window().set_size(LogicalSize::new(width, 600.));
        let (forward, back) = if rtl {
            (Key::LeftArrow, Key::RightArrow)
        } else {
            (Key::RightArrow, Key::LeftArrow)
        };
        // Save first, then round the three and back to Save.
        for (next, last) in [
            (Key::Tab, Key::Backtab),
            (forward, back),
            (Key::DownArrow, Key::UpArrow),
        ] {
            for answer in [SharedString::from(Key::Return), " ".into()] {
                for steps in 0..4 {
                    open(&ui);
                    (0..steps).for_each(|_| press(&ui, next));
                    press(&ui, answer.clone());
                    assert_eq!(log.take(), [ANSWERS[steps % 3]], "{next:?} {steps}");
                    open(&ui);
                    (0..steps).for_each(|_| press(&ui, last));
                    press(&ui, answer.clone());
                    assert_eq!(log.take(), [ANSWERS[(3 - steps % 3) % 3]], "{last:?}");
                }
            }
        }
        open(&ui);
        press(&ui, Key::Tab);
        press(&ui, Key::Escape);
        assert_eq!(log.take(), [UnsavedAnswer::Keep]);
        assert!(!ui.get_asking());

        for (label, answer) in words(rtl, UnsavedOccasion::Close).into_iter().zip(ANSWERS) {
            open(&ui);
            read_it();
            click(&ui, middle(&ui, label));
            assert_eq!(log.take(), [answer], "a click on {label}");
            // What a screen reader does.
            open(&ui);
            button(&ui, label).invoke_accessible_default_action();
            assert_eq!(log.take(), [answer], "the action of {label}");
        }
        // On the box: nothing. Beside it: keep.
        open(&ui);
        read_it();
        let b = button(&ui, words(rtl, UnsavedOccasion::Close)[0]).absolute_position();
        click(&ui, LogicalPosition::new(width / 2., b.y - 10.));
        assert!(log.borrow().is_empty() && ui.get_asking());
        click(&ui, BESIDE);
        assert_eq!(log.take(), [UnsavedAnswer::Keep]);
    }
}

#[test]
fn a_click_waits_until_the_question_can_be_read() {
    let (ui, log) = preview();
    for (at, answer) in [
        (None, UnsavedAnswer::Discard),
        (Some(BESIDE), UnsavedAnswer::Keep),
    ] {
        // The second click of a double-click, and an impatient third.
        open(&ui);
        let at = at.unwrap_or_else(|| middle(&ui, "Discard changes"));
        click(&ui, at);
        click(&ui, at);
        wait(400);
        click(&ui, at);
        assert!(log.borrow().is_empty() && ui.get_asking(), "{answer:?}");
        wait(200);
        click(&ui, at);
        assert_eq!(log.take(), [answer]);

        // Down before that time and up after it.
        open(&ui);
        wait(300);
        pointer_down(&ui, at);
        wait(400);
        pointer_up(&ui, at);
        assert!(log.borrow().is_empty() && ui.get_asking(), "{answer:?}");
        click(&ui, at);
        assert_eq!(log.take(), [answer]);

        // Asking for something else begins the time again.
        open(&ui);
        read_it();
        ui.invoke_ask();
        click(&ui, at);
        assert!(log.borrow().is_empty() && ui.get_asking(), "{answer:?}");
        wait(600);
        click(&ui, at);
        assert_eq!(log.take(), [answer]);
    }
    // The keyboard and a screen reader have nothing to wait for.
    open(&ui);
    press(&ui, Key::Return);
    open(&ui);
    button(&ui, "Discard changes").invoke_accessible_default_action();
    assert_eq!(log.take(), [UnsavedAnswer::Save, UnsavedAnswer::Discard]);
}

#[test]
fn a_double_click_answers_for_one_document() {
    let (ui, log) = preview();
    let weak = ui.as_weak();
    let sink = log.clone();
    ui.on_answered(move |answer| {
        sink.borrow_mut().push(answer);
        if sink.borrow().len() < 2 {
            weak.unwrap().set_asking(true);
        }
    });
    open(&ui);
    read_it();
    let at = middle(&ui, "Discard changes");
    click(&ui, at);
    click(&ui, at);
    assert_eq!(*log.borrow(), [UnsavedAnswer::Discard]);
    assert!(ui.get_asking(), "the next document is still asked about");
    wait(600);
    click(&ui, at);
    assert_eq!(log.take().len(), 2);
    assert!(!ui.get_asking());
}

#[test]
fn a_question_opened_again_at_once_is_a_new_one() {
    let (ui, log) = preview();
    open(&ui);
    read_it();
    let at = middle(&ui, "Discard changes");
    click(&ui, at);
    // The save was over before the old question had left the window.
    ui.set_asking(true);
    click(&ui, at);
    assert_eq!(log.take(), [UnsavedAnswer::Discard]);
    assert!(ui.get_asking() && !ui.get_document_has_focus());
    press(&ui, Key::Return);
    assert_eq!(log.take(), [UnsavedAnswer::Save]);
}

#[test]
fn a_name_cannot_turn_the_question_of_an_app_that_connected_nothing() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = UnsavedPreview::new().unwrap();
    shown(&ui);
    ui.set_document(
        "a\u{61c}\u{200e}\u{200f}\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\u{2066}\u{2067}\u{2068}\u{2069}b\nc\t\u{85}d.drawio"
            .into(),
    );
    open(&ui);
    dialog(
        &ui,
        "Save changes to “\u{2068}ab c  d.drawio\u{2069}” before closing?",
    );
}

#[test]
fn one_of_several_says_which() {
    let (ui, _) = preview();
    open(&ui);
    let there = |text: &str| ElementHandle::find_by_accessible_label(&ui, text).count() == 1;
    let read = |rtl| {
        let save = button(&ui, words(rtl, UnsavedOccasion::Close)[0]);
        save.accessible_description().unwrap()
    };
    ui.set_number(1);
    ui.set_count(1);
    assert!(!there("1 of 1") && !read(false).contains("1 of 1"));
    ui.set_number(2);
    ui.set_count(5);
    assert!(there("2 of 5") && read(false).contains("2 of 5"));
    ui.global::<Tokens>().set_rtl(true);
    assert!(there("2 من 5") && read(true).contains("2 من 5"));
}

#[test]
fn a_held_key_never_answers() {
    let (ui, log) = preview();
    // Return in the document asks. It stays down and comes up again.
    down(&ui, Key::Return);
    assert!(ui.get_asking());
    (0..5).for_each(|_| again(&ui, Key::Return));
    up(&ui, Key::Return);
    assert!(log.borrow().is_empty() && ui.get_asking());

    // A new one answers, once, when it goes up; what repeats before does not.
    down(&ui, Key::Return);
    (0..5).for_each(|_| again(&ui, Key::Return));
    assert!(log.borrow().is_empty() && ui.get_asking());
    up(&ui, Key::Return);
    assert_eq!(log.take(), [UnsavedAnswer::Save]);
    assert!(!ui.get_asking());

    // The same for Space and Escape.
    for key in [SharedString::from(" "), Key::Escape.into()] {
        open(&ui);
        again(&ui, key.clone());
        up(&ui, key.clone());
        assert!(log.borrow().is_empty() && ui.get_asking(), "{key:?}");
        press(&ui, key);
        assert_eq!(log.borrow_mut().drain(..).count(), 1);
    }

    // A key that goes down on one button and up on another is no answer.
    open(&ui);
    down(&ui, Key::Return);
    press(&ui, Key::Tab);
    up(&ui, Key::Return);
    down(&ui, Key::Escape);
    press(&ui, Key::Tab);
    up(&ui, Key::Escape);
    assert!(log.borrow().is_empty() && ui.get_asking());
    // Nor is one that goes up only after the user came back from elsewhere.
    down(&ui, Key::Return);
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(false));
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    up(&ui, Key::Return);
    assert!(log.borrow().is_empty() && ui.get_asking());

    // Letters are no shortcuts, and Ctrl+Enter is not Enter.
    for letter in ["d", "s", "D", "S", "n", "y"] {
        press(&ui, letter);
    }
    down(&ui, Key::Control);
    press(&ui, Key::Return);
    press(&ui, "s");
    up(&ui, Key::Control);
    assert!(log.borrow().is_empty() && ui.get_asking());
    assert_eq!(ui.get_typed(), "", "nothing reached the document");
}

#[test]
fn the_focus_comes_back() {
    let (ui, log) = preview();
    for close in [
        SharedString::from(Key::Return),
        Key::Escape.into(),
        " ".into(),
    ] {
        assert!(ui.get_document_has_focus());
        ui.set_typed("".into());
        press(&ui, Key::Return);
        press(&ui, Key::Tab);
        assert!(ui.get_asking() && !ui.get_document_has_focus());
        press(&ui, close);
        assert_eq!(log.take(), [UnsavedAnswer::Keep]);
        assert!(ui.get_document_has_focus());
        press(&ui, "a");
        assert_eq!(ui.get_typed(), "a", "writing goes on");
    }
}

#[test]
fn the_next_document_starts_on_save() {
    let (ui, log) = preview();
    // The app asks about the next one in the same dialog.
    let weak = ui.as_weak();
    let sink = log.clone();
    ui.on_answered(move |answer| {
        sink.borrow_mut().push(answer);
        if sink.borrow().len() < 3 {
            weak.unwrap().set_asking(true);
        }
    });
    open(&ui);
    press(&ui, Key::Backtab);
    press(&ui, Key::Return);
    press(&ui, Key::Return);
    press(&ui, Key::Tab);
    press(&ui, Key::Return);
    assert_eq!(
        log.take(),
        [
            UnsavedAnswer::Discard,
            UnsavedAnswer::Save,
            UnsavedAnswer::Keep
        ]
    );
    assert!(!ui.get_asking());
}

#[test]
fn asking_again_brings_the_focus_back_to_save() {
    let (ui, log) = preview();
    ui.invoke_ask();
    press(&ui, Key::Tab);
    // As an update that ends and a window that closes, in one turn.
    ui.set_asking(false);
    ui.invoke_edit();
    ui.set_occasion(UnsavedOccasion::Update);
    ui.invoke_ask();
    press(&ui, Key::Return);
    assert_eq!(log.take(), [UnsavedAnswer::Save]);
    assert!(!ui.get_asking() && ui.get_document_has_focus());
}

#[test]
fn each_occasion_says_what_happens_next() {
    let (ui, _) = preview();
    open(&ui);
    let cases = [
        (UnsavedOccasion::Close, "closing", "الإغلاق"),
        (
            UnsavedOccasion::CloseTab,
            "closing the tab",
            "إغلاق علامة التبويب",
        ),
        (
            UnsavedOccasion::OpenFile,
            "opening another file",
            "فتح ملف آخر",
        ),
        (
            UnsavedOccasion::NewFile,
            "creating a new file",
            "إنشاء ملف جديد",
        ),
        (
            UnsavedOccasion::Template,
            "using the template",
            "استخدام القالب",
        ),
        (UnsavedOccasion::Update, "updating", "التحديث"),
    ];
    for rtl in [false, true] {
        ui.global::<Tokens>().set_rtl(rtl);
        for (occasion, english, arabic) in cases {
            ui.set_occasion(occasion);
            for name in [
                "",
                "خطة 2027 (v2).drawio",
                &"long name, ".repeat(20),
                "a\u{202e}b.drawio",
            ] {
                ui.set_document(name.into());
                let name = maktab_kit::names::short(name);
                let title = match (rtl, name.is_empty()) {
                    (false, true) => format!("Save your changes before {english}?"),
                    (false, false) => {
                        format!("Save changes to “\u{2068}{name}\u{2069}” before {english}?")
                    }
                    (true, true) => format!("أتريد حفظ التغييرات قبل {arabic}؟"),
                    (true, false) => {
                        format!("أتريد حفظ التغييرات في «\u{2068}{name}\u{2069}» قبل {arabic}؟")
                    }
                };
                let lost = if rtl {
                    "إن تجاهلتها فستفقدها."
                } else {
                    "If you discard them, they are lost."
                };
                let question = dialog(&ui, &title);
                assert_eq!(question.accessible_description().unwrap(), lost);
                let save = button(&ui, words(rtl, occasion)[0]);
                let read = save.accessible_description().unwrap();
                assert_eq!(read, format!("{title} {lost}"));
                for word in words(rtl, occasion) {
                    button(&ui, word);
                }
            }
        }
    }
    ui.set_note("The signature will be lost.".into());
    let note = ElementHandle::find_by_accessible_label(&ui, "The signature will be lost.");
    assert_eq!(note.count(), 1);
}

#[test]
fn nothing_is_cut_at_any_width() {
    let (ui, _) = preview();
    let long = "Network of the northern offices, second draft after the review.drawio";
    for rtl in [false, true] {
        ui.global::<Tokens>().set_rtl(rtl);
        for width in [260., 320., 360., 420., 480., 560., 900., 1600.] {
            for name in ["Plan.drawio", long] {
                ui.set_document(name.into());
                ui.window().set_size(LogicalSize::new(width, 480.));
                open(&ui);
                let at = words(rtl, UnsavedOccasion::Close).map(|word| {
                    let b = button(&ui, word);
                    let (p, s) = (b.absolute_position(), b.size());
                    assert!(p.x >= 16. && p.x + s.width <= width - 16., "{word} {width}");
                    assert!(p.y >= 40. && p.y + s.height <= 480., "{word} at {width}");
                    // The words themselves are inside their button.
                    let text = ElementHandle::find_by_element_type_name(&ui, "Text")
                        .filter(|t| t.absolute_position().y > 40.)
                        .filter(|t| t.accessible_label().as_deref() == Some(word));
                    for t in text {
                        assert!(t.size().width <= s.width, "{word} at {width}");
                    }
                    (p, s)
                });
                let [save, keep, discard] = at;
                // One shape for all three.
                assert_eq!((save.1.width, save.1.height), (keep.1.width, keep.1.height));
                assert_eq!(
                    (save.1.width, save.1.height),
                    (discard.1.width, discard.1.height)
                );
                if save.0.y == keep.0.y {
                    // In reading order, with room between them.
                    assert_eq!(keep.0.y, discard.0.y);
                    let line = if rtl {
                        [discard, keep, save]
                    } else {
                        [save, keep, discard]
                    };
                    for pair in line.windows(2) {
                        assert!(pair[0].0.x + pair[0].1.width + 9. <= pair[1].0.x);
                    }
                } else {
                    assert!(save.0.y + save.1.height < keep.0.y);
                    assert!(keep.0.y + keep.1.height < discard.0.y);
                    assert_eq!((save.0.x, keep.0.x), (keep.0.x, discard.0.x));
                }
                assert!(width > 320. || save.0.y < keep.0.y, "stacked at {width}");
                assert!(width < 900. || save.0.y == keep.0.y, "a row at {width}");
                // The title ends above the buttons.
                let title = ElementHandle::find_by_element_type_name(&ui, "Text")
                    .find(|t| {
                        t.accessible_label()
                            .is_some_and(|l| l.contains('\u{2068}') && !l.contains("lost"))
                    })
                    .expect("the title");
                assert!(title.absolute_position().y + title.size().height < save.0.y);
                ui.set_asking(false);
            }
        }
    }
}

/// The contrast of two colors after WCAG 2.
fn contrast(a: Color, b: Color) -> f32 {
    let light = |c: Color| {
        let part = |v: u8| {
            let v = f32::from(v) / 255.;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * part(c.red()) + 0.7152 * part(c.green()) + 0.0722 * part(c.blue()) + 0.05
    };
    let (a, b) = (light(a), light(b));
    a.max(b) / a.min(b)
}

#[test]
fn the_red_words_read_on_their_button() {
    let (ui, _) = preview();
    let tokens = ui.global::<Tokens>();
    for dark in [true, false] {
        tokens.set_dark(dark);
        let lit = if dark {
            tokens.get_row_alt()
        } else {
            tokens.get_control()
        };
        for behind in [tokens.get_surface(), lit] {
            let found = contrast(tokens.get_err_ink(), behind);
            assert!(found >= 4.5, "{found} in dark={dark}");
        }
    }
}

#[test]
fn work_that_was_left_is_offered_in_the_same_box() {
    let (ui, _) = preview();
    let log = Rc::new(RefCell::new(Vec::new()));
    let sink = log.clone();
    ui.on_recovered(move |answer| sink.borrow_mut().push(answer));
    ui.set_when("3 minutes ago".into());
    let offer = || {
        ui.set_offering(true);
        wait(0);
    };
    let answers = [
        RecoveredAnswer::Restore,
        RecoveredAnswer::Later,
        RecoveredAnswer::Delete,
    ];
    for (rtl, title, words) in [
        (
            false,
            "Unsaved work was found",
            ["Restore", "Later", "Delete the copy"],
        ),
        (
            true,
            "عُثر على عمل لم يُحفظ",
            ["استعادة", "لاحقًا", "حذف النسخة"],
        ),
    ] {
        ui.global::<Tokens>().set_rtl(rtl);
        for (word, answer) in words.into_iter().zip(answers) {
            offer();
            let said = dialog(&ui, title).accessible_description().unwrap();
            assert!(said.contains("· 3 minutes ago"), "{said}");
            // The click that started the app is no answer.
            click(&ui, middle(&ui, word));
            assert!(log.borrow().is_empty());
            read_it();
            click(&ui, middle(&ui, word));
            assert_eq!(log.take(), [answer]);
            assert!(!ui.get_offering() && ui.get_document_has_focus());
        }
        offer();
        press(&ui, Key::Escape);
        assert_eq!(log.take(), [RecoveredAnswer::Later]);
        offer();
        press(&ui, Key::Return);
        assert_eq!(log.take(), [RecoveredAnswer::Restore]);
    }
    ui.global::<Tokens>().set_rtl(false);
    // The app offers again while the offer is open, as after its own dialog.
    ui.invoke_offer();
    wait(0);
    ui.invoke_edit();
    assert!(ui.get_document_has_focus());
    ui.invoke_offer();
    wait(0);
    assert!(!ui.get_document_has_focus());
    press(&ui, Key::Escape);
    assert_eq!(log.take(), [RecoveredAnswer::Later]);
    ui.set_document("".into());
    offer();
    let said = dialog(&ui, "Unsaved work was found").accessible_description();
    assert_eq!(said.unwrap(), "New file · 3 minutes ago");
}
