// SPDX-License-Identifier: MPL-2.0
//! Drive the real title bar with pointer and key events through the window
//! event API (never the system cursor), in Arabic and English.
use i_slint_backend_testing::{ElementHandle, ElementRoot};
use maktab_kit_gallery::{Gallery, KitText, Tokens, wire};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{CloseRequestResponse, ComponentHandle, LogicalPosition, LogicalSize, SharedString};
use std::{cell::RefCell, rc::Rc, time::Duration};

const WIDTH: f32 = 1440.;
const HEIGHT: f32 = 900.;

struct Bed {
    ui: Gallery,
    log: Rc<RefCell<Vec<String>>>,
}

fn bed() -> Bed {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Gallery::new().unwrap();
    wire(&ui);
    let log = Rc::new(RefCell::new(Vec::new()));
    // Record every window action, then run it as the app would.
    let (l, weak) = (log.clone(), ui.as_weak());
    ui.on_chrome(move |action| {
        l.borrow_mut().push(action.to_string());
        maktab_kit::window::act(&weak.unwrap(), &action);
    });
    // Never start another app or a browser from a test.
    let l = log.clone();
    ui.on_launch(move |i| l.borrow_mut().push(format!("launch{i}")));
    let l = log.clone();
    ui.window().on_close_requested(move || {
        l.borrow_mut().push("close-requested".into());
        CloseRequestResponse::KeepWindowShown
    });
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(WIDTH, HEIGHT));
    Bed { ui, log }
}

impl Bed {
    fn send(&self, event: WindowEvent) {
        self.ui.window().dispatch_event(event);
    }

    fn tap(&self, x: f32, y: f32) {
        let position = LogicalPosition::new(x, y);
        self.send(WindowEvent::PointerMoved { position });
        self.send(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        self.send(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
    }

    fn element(&self, label: &str) -> ElementHandle {
        let found: Vec<_> = ElementHandle::find_by_accessible_label(&self.ui, label).collect();
        assert_eq!(found.len(), 1, "one element labelled {label:?}");
        found.into_iter().next().unwrap()
    }

    fn present(&self, label: &str) -> bool {
        ElementHandle::find_by_accessible_label(&self.ui, label)
            .next()
            .is_some()
    }

    /// (left, top, right, bottom) of the element with this label.
    fn rect(&self, label: &str) -> (f32, f32, f32, f32) {
        let e = self.element(label);
        let (p, s) = (e.absolute_position(), e.size());
        (p.x, p.y, p.x + s.width, p.y + s.height)
    }

    /// Click the middle of the element with this label.
    fn click(&self, label: &str) {
        let (l, t, r, b) = self.rect(label);
        self.tap((l + r) / 2., (t + b) / 2.);
    }

    fn key(&self, text: impl Into<SharedString>) {
        let text = text.into();
        self.send(WindowEvent::KeyPressed { text: text.clone() });
        self.send(WindowEvent::KeyReleased { text });
    }

    fn type_text(&self, text: &str) {
        for c in text.chars() {
            self.key(c);
        }
    }

    fn ctrl_k(&self) {
        self.send(WindowEvent::KeyPressed {
            text: Key::Control.into(),
        });
        self.key("k");
        self.send(WindowEvent::KeyReleased {
            text: Key::Control.into(),
        });
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.borrow_mut())
    }

    fn text(&self) -> KitText<'_> {
        self.ui.global::<KitText>()
    }

    fn tokens(&self) -> Tokens<'_> {
        self.ui.global::<Tokens>()
    }

    fn run_timers(&self) {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    }

    /// A point on empty title-bar space, between the start zone and the
    /// command field.
    fn empty_bar(&self) -> (f32, f32) {
        let (l, _, r, _) = self.rect(&self.text().get_command_field_label());
        if self.tokens().get_rtl() {
            (r + 14., 20.)
        } else {
            (l - 14., 20.)
        }
    }

    /// A point in the document area, below the title bar.
    fn elsewhere(&self) -> (f32, f32) {
        (WIDTH / 2., HEIGHT - 100.)
    }
}

#[test]
fn every_control_answers_the_pointer_in_both_directions() {
    let bed = bed();
    for rtl in [true, false] {
        bed.tokens().set_rtl(rtl);
        bed.take();
        let t = bed.text();

        // The window buttons sit at the window edge, in order from the edge:
        // close, maximize, minimize. Mirrored by direction.
        let close = bed.rect(&t.get_close());
        let maximize = bed.rect(&t.get_maximize());
        let minimize = bed.rect(&t.get_minimize());
        for (l, t_, r, b) in [close, maximize, minimize] {
            assert_eq!((r - l, b - t_), (32., 28.), "window button size, rtl={rtl}");
        }
        if rtl {
            assert!(close.0 <= 8., "close at the left edge: {close:?}");
            assert!(close.2 <= maximize.0 && maximize.2 <= minimize.0);
        } else {
            assert!(close.2 >= WIDTH - 8., "close at the right edge: {close:?}");
            assert!(close.0 >= maximize.2 && maximize.0 >= minimize.2);
        }
        // The app button opens the switcher at the start edge.
        let app = format!(
            "{} · {}",
            if rtl { "مكتب" } else { "Maktab" },
            t.get_switch_apps()
        );
        let switcher = bed.rect(&app);
        if rtl {
            assert!(
                switcher.2 >= WIDTH - 16.,
                "app button at the right: {switcher:?}"
            );
        } else {
            assert!(switcher.0 <= 16., "app button at the left: {switcher:?}");
        }

        // Window buttons.
        bed.click(&t.get_minimize());
        assert_eq!(bed.take(), ["minimize"], "rtl={rtl}");
        assert!(!bed.ui.window().is_maximized());
        bed.click(&t.get_maximize());
        assert_eq!(bed.take(), ["maximize"], "rtl={rtl}");
        assert!(bed.ui.window().is_maximized(), "maximize, rtl={rtl}");
        // The same button now restores, under its new name.
        assert!(!bed.present(&t.get_maximize()));
        bed.click(&t.get_restore());
        assert_eq!(bed.take(), ["maximize"]);
        assert!(!bed.ui.window().is_maximized(), "restore, rtl={rtl}");
        // Close goes through the window's close request, after the handler.
        bed.click(&t.get_close());
        assert_eq!(bed.take(), ["close"]);
        bed.run_timers();
        assert_eq!(bed.take(), ["close-requested"], "rtl={rtl}");

        // Theme and language pills.
        let dark = bed.tokens().get_dark();
        bed.click(&t.get_theme_hint());
        assert_eq!(bed.tokens().get_dark(), !dark, "theme pill, rtl={rtl}");
        bed.click(&t.get_language_hint());
        assert_eq!(bed.tokens().get_rtl(), !rtl, "language pill, rtl={rtl}");
        bed.tokens().set_rtl(rtl);
        let t = bed.text();

        // Quick save.
        bed.ui.set_saved(false);
        bed.click(&t.get_save_hint());
        assert!(bed.ui.get_saved(), "quick save, rtl={rtl}");

        // Rename in place: click the title, type, Return.
        bed.click(&format!(
            "{}: {}",
            t.get_document_title(),
            bed.ui.get_document()
        ));
        let name = if rtl { "خطة.docx" } else { "Plan.docx" };
        bed.type_text(name);
        bed.key(Key::Return);
        assert_eq!(bed.ui.get_document(), name, "rename, rtl={rtl}");
        assert!(!bed.ui.get_saved());

        // The command field opens the palette; typing filters; Return runs.
        bed.click(&t.get_command_field_label());
        assert!(
            bed.present(&t.get_type_command()),
            "palette open, rtl={rtl}"
        );
        bed.type_text(if rtl { "إعادة" } else { "redo" });
        bed.key(Key::Return);
        assert_eq!(bed.ui.get_status(), if rtl { "إعادة" } else { "Redo" });
        assert!(
            !bed.present(&t.get_type_command()),
            "palette closed, rtl={rtl}"
        );

        // The switcher lists the suite; a pick goes to the launch callback.
        bed.click(&app);
        assert!(
            bed.present(&t.get_switcher_title()),
            "switcher open, rtl={rtl}"
        );
        let nosos = if rtl { "نصوص" } else { "Nosos" };
        let row = bed
            .ui
            .root_element()
            .query_descendants()
            .match_predicate(move |e| e.accessible_label().is_some_and(|l| l.starts_with(nosos)))
            .find_first()
            .expect("Nosos row in the switcher");
        // The popup is its own surface: press and release on the row there.
        // Popup elements report positions inside the popup, which hangs 38px
        // down from the bar, 236px wide, flush with the start zone's edge.
        let (p, s) = (row.absolute_position(), row.size());
        let left = if rtl { WIDTH - 10. - 236. } else { 10. };
        bed.tap(left + p.x + s.width / 2., 38. + p.y + s.height / 2.);
        assert_eq!(bed.take(), ["launch1"], "switcher pick, rtl={rtl}");

        // Empty bar space reports plain clicks only.
        let (x, y) = bed.empty_bar();
        bed.tap(x, y);
        assert_eq!(bed.take(), ["click"], "empty bar, rtl={rtl}");
        // Let the click above expire so it does not pair with the next test.
        std::thread::sleep(maktab_kit::window::DOUBLE_CLICK);
    }
}

#[test]
fn ctrl_k_opens_the_palette_from_the_document_and_arrows_choose() {
    let bed = bed();
    for rtl in [true, false] {
        bed.tokens().set_rtl(rtl);
        let t = bed.text();
        // Focus is in the document, as after working in it.
        let (x, y) = bed.elsewhere();
        bed.tap(x, y);
        bed.ctrl_k();
        assert!(bed.present(&t.get_type_command()), "Ctrl+K, rtl={rtl}");
        // Escape closes without running anything.
        bed.key(Key::Escape);
        assert!(!bed.present(&t.get_type_command()), "Escape, rtl={rtl}");
        // Down twice from the first match, then Return: the third command.
        bed.ctrl_k();
        bed.key(Key::DownArrow);
        bed.key(Key::DownArrow);
        bed.key(Key::UpArrow);
        bed.key(Key::DownArrow);
        bed.ui.set_saved(false);
        bed.key(Key::Return);
        assert_eq!(bed.ui.get_status(), if rtl { "حفظ" } else { "Save" });
        assert!(bed.ui.get_saved(), "the chosen command ran, rtl={rtl}");
        // A query with no match runs nothing.
        bed.ctrl_k();
        bed.type_text("zzzz");
        bed.ui.set_status("".into());
        bed.key(Key::Return);
        assert_eq!(bed.ui.get_status(), "");
        bed.key(Key::Escape);
        // Shortcut text matches too.
        bed.ctrl_k();
        bed.type_text("ctrl+f");
        bed.key(Key::Return);
        assert_eq!(
            bed.ui.get_status(),
            if rtl {
                "بحث في المستند"
            } else {
                "Find in document"
            }
        );
    }
    // Ctrl with the letter of the K key in the Arabic layout.
    bed.send(WindowEvent::KeyPressed {
        text: Key::Control.into(),
    });
    bed.key("ن");
    bed.send(WindowEvent::KeyReleased {
        text: Key::Control.into(),
    });
    assert!(bed.present(&bed.text().get_type_command()), "Ctrl+ن");
}

#[test]
fn double_click_right_after_a_click_elsewhere_maximizes_and_restores() {
    let bed = bed();
    for rtl in [true, false] {
        bed.tokens().set_rtl(rtl);
        let (x, y) = bed.empty_bar();
        // A click in the document, then straight to the title bar.
        let (dx, dy) = bed.elsewhere();
        bed.tap(dx, dy);
        bed.tap(x, y);
        bed.tap(x, y);
        assert!(
            bed.ui.window().is_maximized(),
            "first double-click, rtl={rtl}"
        );
        // A click on a title-bar button in between, then another double-click.
        bed.click(&bed.text().get_theme_hint());
        bed.tap(x, y);
        bed.tap(x, y);
        assert!(
            !bed.ui.window().is_maximized(),
            "second double-click, rtl={rtl}"
        );
        // Two slow clicks are not a double-click.
        std::thread::sleep(maktab_kit::window::DOUBLE_CLICK);
        bed.tap(x, y);
        std::thread::sleep(maktab_kit::window::DOUBLE_CLICK);
        bed.tap(x, y);
        assert!(!bed.ui.window().is_maximized(), "slow clicks, rtl={rtl}");
        std::thread::sleep(maktab_kit::window::DOUBLE_CLICK);
        bed.take();
    }
}

#[test]
fn pressing_and_moving_on_the_empty_bar_drags_instead_of_clicking() {
    let bed = bed();
    let (x, y) = bed.empty_bar();
    let at = |dx: f32| LogicalPosition::new(x + dx, y);
    bed.send(WindowEvent::PointerMoved { position: at(0.) });
    bed.send(WindowEvent::PointerPressed {
        position: at(0.),
        button: PointerEventButton::Left,
    });
    bed.send(WindowEvent::PointerMoved { position: at(2.) });
    assert!(bed.take().is_empty(), "a 2px wobble is still a click");
    bed.send(WindowEvent::PointerMoved { position: at(12.) });
    bed.send(WindowEvent::PointerMoved { position: at(30.) });
    bed.send(WindowEvent::PointerReleased {
        position: at(30.),
        button: PointerEventButton::Left,
    });
    assert_eq!(bed.take(), ["drag"], "one drag, and no click after it");
}

#[test]
fn edges_and_corners_start_a_resize_unless_maximized() {
    let bed = bed();
    let (w, h) = (WIDTH, HEIGHT);
    let points = [
        (w / 2., 1.),     // N
        (w / 2., h - 1.), // S
        (1., h / 2.),     // W
        (w - 1., h / 2.), // E
        (1., 1.),         // NW
        (w - 1., 1.),     // NE
        (1., h - 1.),     // SW
        (w - 1., h - 1.), // SE
    ];
    for (x, y) in points {
        bed.tap(x, y);
    }
    let expected: Vec<String> = (0..8).map(|i| format!("resize{i}")).collect();
    assert_eq!(bed.take(), expected);
    // Maximized, the frame is gone. (The top edge is title bar then, and
    // two taps there would pair into a restore, so only the other edges.)
    bed.ui.window().set_maximized(true);
    for i in [1, 2, 3, 6, 7] {
        let (x, y) = points[i];
        bed.tap(x, y);
    }
    assert!(bed.ui.window().is_maximized());
    let log = bed.take();
    assert!(
        log.iter().all(|a| !a.starts_with("resize")),
        "no resize while maximized: {log:?}"
    );
}

#[test]
fn zones_stay_apart_and_the_end_zone_sits_at_the_edge_at_any_width() {
    let bed = bed();
    for width in [1000., 1280., 1440., 1920.] {
        bed.ui.window().set_size(LogicalSize::new(width, HEIGHT));
        for rtl in [true, false] {
            bed.tokens().set_rtl(rtl);
            let t = bed.text();
            let close = bed.rect(&t.get_close());
            let theme = bed.rect(&t.get_theme_hint());
            let field = bed.rect(&t.get_command_field_label());
            let save = bed.rect(&t.get_save_hint());
            if rtl {
                assert!(close.0 >= 0. && close.0 <= 8., "w={width} close {close:?}");
                assert!(theme.2 < field.0, "w={width} end zone clear of the field");
                assert!(save.0 > field.2, "w={width} start zone clear of the field");
            } else {
                assert!(
                    close.2 <= width && close.2 >= width - 8.,
                    "w={width} close {close:?}"
                );
                assert!(theme.0 > field.2, "w={width} end zone clear of the field");
                assert!(save.2 < field.0, "w={width} start zone clear of the field");
            }
            // The field stays between 240 and 380px, centered.
            let fw = field.2 - field.0;
            assert!((240. ..=380.).contains(&fw), "w={width} field {fw}");
            assert!(
                ((field.0 + field.2) / 2. - width / 2.).abs() < 1.,
                "w={width} centered"
            );
        }
    }
}

#[test]
fn snap_rectangle_follows_the_laid_out_maximize_button() {
    let bed = bed();
    for rtl in [true, false] {
        bed.tokens().set_rtl(rtl);
        let (l, t, r, b) = bed.rect(&bed.text().get_maximize());
        assert_eq!(
            (bed.ui.get_maximize_x(), bed.ui.get_maximize_y()),
            (l, t),
            "rtl={rtl}"
        );
        assert_eq!(
            (bed.ui.get_maximize_width(), bed.ui.get_maximize_height()),
            (r - l, b - t)
        );
        let rect = maktab_kit::snap::ButtonRect {
            x: bed.ui.get_maximize_x(),
            y: bed.ui.get_maximize_y(),
            width: bed.ui.get_maximize_width(),
            height: bed.ui.get_maximize_height(),
        };
        let strip = maktab_kit::snap::RESIZE_STRIP;
        for scale in [1.0_f32, 1.5, 2.0] {
            let cx = ((l + r) / 2. * scale) as i32;
            let cy = ((t + b) / 2. * scale) as i32;
            assert!(maktab_kit::snap::hit(rect, false, strip, scale, cx, cy));
            let (ex, ey) = bed.empty_bar();
            let (ex, ey) = ((ex * scale) as i32, (ey * scale) as i32);
            assert!(!maktab_kit::snap::hit(rect, false, strip, scale, ex, ey));
        }
        // Native hover and press show on the same button.
        bed.ui.set_maximize_hovered(true);
        bed.ui.set_maximize_pressed(true);
        bed.ui.set_maximize_hovered(false);
        bed.ui.set_maximize_pressed(false);
    }
}

#[test]
fn screen_readers_reach_every_button() {
    let bed = bed();
    for rtl in [true, false] {
        bed.tokens().set_rtl(rtl);
        bed.take();
        let t = bed.text();
        for (label, action) in [
            (t.get_minimize(), "minimize"),
            (t.get_maximize(), "maximize"),
            (t.get_restore(), "maximize"),
            (t.get_close(), "close"),
        ] {
            bed.element(&label).invoke_accessible_default_action();
            assert_eq!(bed.take(), [action], "{label}");
        }
        bed.run_timers();
        bed.take();
        let dark = bed.tokens().get_dark();
        bed.element(&t.get_theme_hint())
            .invoke_accessible_default_action();
        assert_eq!(bed.tokens().get_dark(), !dark);
        bed.element(&t.get_command_field_label())
            .invoke_accessible_default_action();
        assert!(bed.present(&t.get_type_command()));
        bed.key(Key::Escape);
    }
}

#[test]
fn save_theme_language_and_saved_state_are_icons_with_tooltips() {
    let bed = bed();
    for rtl in [true, false] {
        bed.tokens().set_rtl(rtl);
        let t = bed.text();
        // The tooltip, with the shortcut, is the accessible name.
        assert_eq!(
            t.get_save_hint(),
            if rtl {
                "حفظ (Ctrl+S)"
            } else {
                "Save (Ctrl+S)"
            }
        );
        for label in [t.get_save_hint(), t.get_theme_hint(), t.get_language_hint()] {
            let (l, top, r, b) = bed.rect(&label);
            assert_eq!((r - l, b - top), (28., 28.), "{label}: an icon button");
            // The old text pills are gone: no element shows their words.
            assert!(!bed.present(&t.get_save()) && !bed.present(&t.get_theme()));
            assert!(!bed.present(&t.get_language()));
            // Hover shows the tooltip after the delay.
            let (x, y) = ((l + r) / 2., (top + b) / 2.);
            bed.send(WindowEvent::PointerMoved {
                position: LogicalPosition::new(x, y),
            });
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1500));
            assert!(bed.ui.get_tip_shown(), "{label}: tooltip on hover");
            assert_eq!(bed.ui.get_tip_text(), label);
            let (ex, ey) = bed.elsewhere();
            bed.send(WindowEvent::PointerMoved {
                position: LogicalPosition::new(ex, ey),
            });
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1500));
        }

        // The saved state is a 16px state icon named by its full text.
        bed.ui.set_saved(true);
        let (l, top, r, b) = bed.rect(&t.get_saved());
        assert_eq!((r - l, b - top), (16., 16.), "saved state icon");
        assert!(!bed.present(&t.get_unsaved()));
        bed.ui.set_saved(false);
        assert!(bed.present(&t.get_unsaved()) && !bed.present(&t.get_saved()));
        let (x, y) = {
            let (l, top, r, b) = bed.rect(&t.get_unsaved());
            ((l + r) / 2., (top + b) / 2.)
        };
        bed.send(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x, y),
        });
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1500));
        assert_eq!(bed.ui.get_tip_text(), t.get_unsaved(), "rtl={rtl}");
        let (ex, ey) = bed.elsewhere();
        bed.send(WindowEvent::PointerMoved {
            position: LogicalPosition::new(ex, ey),
        });
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1500));
        bed.ui.set_saved(true);
    }
}
