// SPDX-License-Identifier: MPL-2.0
//! Answer the save dialog with the keyboard and the pointer, in Arabic and
//! English, and check what a screen reader is told.
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use maktab_kit_gallery::{SaveDialogPreview, SaveQuestion, Tokens};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, SharedString};
use std::{cell::RefCell, rc::Rc};

fn press(ui: &SaveDialogPreview, key: impl Into<SharedString>) {
    let text = key.into();
    for event in [
        WindowEvent::KeyPressed { text: text.clone() },
        WindowEvent::KeyReleased { text },
    ] {
        ui.window().dispatch_event(event);
    }
}

fn label(question: SaveQuestion, answer: &str, rtl: bool) -> &'static str {
    let (en, ar) = match (question, answer) {
        (_, "copy") => ("Save a copy", "حفظ نسخة"),
        (_, "replace") => ("Replace anyway", "الاستبدال على أي حال"),
        (_, "open") => ("Open it", "فتحها"),
        (_, "delete") => ("Delete it", "حذفها"),
        (SaveQuestion::Recovered, _) => ("Keep it", "الاحتفاظ بها"),
        _ => ("Cancel", "إلغاء"),
    };
    if rtl { ar } else { en }
}

#[test]
fn every_answer_by_keyboard_and_pointer() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = SaveDialogPreview::new().unwrap();
    ui.show().unwrap();
    let log = Rc::new(RefCell::new(Vec::<String>::new()));
    let sink = log.clone();
    ui.on_answer(move |a| sink.borrow_mut().push(a.into()));
    let took = || std::mem::take(&mut *log.borrow_mut());
    let long = "comments, charts, ".repeat(200);
    for (rtl, size) in [(true, 900.), (false, 900.), (true, 420.)] {
        ui.global::<Tokens>().set_rtl(rtl);
        ui.window().set_size(LogicalSize::new(size, 500.));
        ui.set_text(if size < 500. { long.as_str() } else { "Why" }.into());
        for (question, answers) in [
            (SaveQuestion::Replace, &["copy", "replace", "dismissed"][..]),
            (SaveQuestion::Copy, &["copy", "dismissed"]),
            (SaveQuestion::Recovered, &["open", "delete", "dismissed"]),
        ] {
            ui.set_question(question);
            // Enter gives the safe answer, Tab goes round, Escape leaves.
            for (tabs, answer) in answers.iter().chain(&answers[..1]).enumerate() {
                ui.invoke_open();
                (0..tabs).for_each(|_| press(&ui, Key::Tab));
                press(&ui, Key::Return);
                assert_eq!(took(), [*answer], "{question:?} {tabs}");
            }
            ui.invoke_open();
            press(&ui, if rtl { Key::LeftArrow } else { Key::RightArrow });
            press(&ui, " ");
            assert_eq!(took(), [answers[1]]);
            ui.invoke_open();
            press(&ui, Key::Backtab);
            press(&ui, Key::Return);
            press(&ui, Key::Escape);
            press(&ui, "x");
            assert_eq!(took(), ["dismissed", "dismissed"]);
            // The arrows reach the end of a long text and stop there.
            ui.invoke_open();
            press(&ui, Key::UpArrow);
            assert_eq!(ui.get_scrolled(), 0.);
            press(&ui, Key::DownArrow);
            assert_eq!(ui.get_scrolled() > 0., size < 500.);
            (0..200).for_each(|_| press(&ui, Key::DownArrow));
            let end = ui.get_scrolled();
            press(&ui, Key::DownArrow);
            assert_eq!(ui.get_scrolled(), end);
            ui.invoke_open();
            assert_eq!(ui.get_scrolled(), 0.);

            let mut at = Vec::new();
            for answer in answers {
                let label = label(question, answer, rtl);
                let button = ElementHandle::find_by_accessible_label(&ui, label)
                    .find(|b| b.accessible_role() == Some(AccessibleRole::Button))
                    .unwrap_or_else(|| panic!("no button {label}"));
                let (p, s) = (button.absolute_position(), button.size());
                assert!(p.x >= 0. && p.x + s.width <= size, "inside the window");
                assert!(p.y >= 0. && p.y + s.height <= 500., "inside the window");
                at.push(LogicalPosition::new(
                    p.x + s.width / 2.,
                    p.y + s.height / 2.,
                ));
            }
            assert_eq!(at[0].x > at[1].x, rtl, "the first answer is at the start");
            for position in at {
                let button = PointerEventButton::Left;
                ui.window()
                    .dispatch_event(WindowEvent::PointerPressed { position, button });
                ui.window()
                    .dispatch_event(WindowEvent::PointerReleased { position, button });
            }
            assert_eq!(took(), answers, "{question:?} rtl={rtl}");
        }
    }
}
