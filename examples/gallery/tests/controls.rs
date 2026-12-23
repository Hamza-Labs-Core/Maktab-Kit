// SPDX-License-Identifier: MPL-2.0
//! Drive the real icon buttons, state icons and tooltips of the gallery with
//! pointer and key events through the window event API (never the system
//! cursor), in Arabic and English, with the testing backend's mock clock.
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use maktab_kit_gallery::{Gallery, KitText, Tokens, TooltipState, wire};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, SharedString};
use std::time::Duration;

const WIDTH: f32 = 1440.;
const HEIGHT: f32 = 900.;

/// An `IconLabelButton`: wide, and below the title bar.
fn labelled(e: &ElementHandle) -> bool {
    e.absolute_position().y > 40. && e.size().width > e.size().height * 1.5
}

struct Bed {
    ui: Gallery,
}

fn bed() -> Bed {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Gallery::new().unwrap();
    wire(&ui);
    // Never start another app or a browser from a test.
    ui.on_launch(|_| {});
    ui.global::<Tokens>().set_reduced_motion(false);
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(WIDTH, HEIGHT));
    Bed { ui }
}

impl Bed {
    fn send(&self, event: WindowEvent) {
        self.ui.window().dispatch_event(event);
    }

    fn set_rtl(&self, rtl: bool) {
        self.ui.global::<Tokens>().set_rtl(rtl);
        self.away();
    }

    fn rtl(&self) -> bool {
        self.ui.global::<Tokens>().get_rtl()
    }

    fn element(&self, label: &str) -> ElementHandle {
        // Not the status line, which repeats what the last button did.
        let mut found: Vec<_> = ElementHandle::find_by_accessible_label(&self.ui, label)
            .filter(|e| e.accessible_role() != Some(AccessibleRole::Text))
            .collect();
        if found.len() > 1 {
            // An icon button and a labelled one may have the same name.
            found.retain(|e| !labelled(e));
        }
        assert_eq!(found.len(), 1, "one control labelled {label:?}");
        found.into_iter().next().unwrap()
    }

    fn center(&self, label: &str) -> (f32, f32) {
        let e = self.element(label);
        let (p, s) = (e.absolute_position(), e.size());
        (p.x + s.width / 2., p.y + s.height / 2.)
    }

    fn move_to(&self, x: f32, y: f32) {
        self.send(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x, y),
        });
    }

    fn hover(&self, label: &str) {
        let (x, y) = self.center(label);
        self.move_to(x, y);
    }

    /// Rest the pointer on empty document space, with no tooltip.
    fn away(&self) {
        self.move_to(WIDTH / 2., HEIGHT - 60.);
        self.wait(1000);
        assert!(!self.shown(), "no tooltip on empty space");
    }

    fn tap(&self, label: &str) {
        let (x, y) = self.center(label);
        let position = LogicalPosition::new(x, y);
        self.move_to(x, y);
        self.send(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        self.send(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
    }

    fn key(&self, text: impl Into<SharedString>) {
        let text = text.into();
        self.send(WindowEvent::KeyPressed { text: text.clone() });
        self.send(WindowEvent::KeyReleased { text });
    }

    fn wait(&self, ms: u64) {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
    }

    fn shown(&self) -> bool {
        self.ui.get_tip_shown()
    }

    fn tip(&self) -> String {
        assert!(self.shown(), "a tooltip is shown");
        self.ui.get_tip_text().to_string()
    }

    fn delay(&self) -> u64 {
        self.ui.global::<TooltipState>().get_delay() as u64
    }

    /// (left, top, right, bottom) of the bubble.
    fn bubble(&self) -> (f32, f32, f32, f32) {
        let (x, y) = (self.ui.get_tip_x(), self.ui.get_tip_y());
        (
            x,
            y,
            x + self.ui.get_tip_width(),
            y + self.ui.get_tip_height(),
        )
    }

    fn assert_inside(&self, what: &str) {
        let (l, t, r, b) = self.bubble();
        assert!(
            l >= 0. && t >= 0. && r <= WIDTH && b <= HEIGHT,
            "{what}: bubble {:?} inside the window",
            self.bubble()
        );
    }

    fn status(&self) -> String {
        self.ui.get_status().to_string()
    }

    fn delete(&self) -> String {
        if self.rtl() { "حذف" } else { "Delete" }.into()
    }

    /// Press Tab until the tooltip shows `label` (focus reached it).
    fn tab_to(&self, label: &str) {
        for _ in 0..300 {
            self.key(Key::Tab);
            if self.shown() && self.ui.get_tip_text() == label {
                return;
            }
        }
        panic!("Tab never reached {label:?}");
    }
}

#[test]
fn hover_shows_the_tooltip_after_the_delay_and_leaving_hides_it() {
    let bed = bed();
    for rtl in [true, false] {
        bed.set_rtl(rtl);
        let delete = bed.delete();
        bed.hover(&delete);
        assert!(!bed.shown(), "not at once on hover, rtl={rtl}");
        bed.wait(bed.delay() - 100);
        assert!(!bed.shown(), "not before the delay, rtl={rtl}");
        bed.wait(150);
        assert_eq!(bed.tip(), delete, "after the delay, rtl={rtl}");
        bed.assert_inside("delete");
        // The bubble sits next to the button: below it, lined up with its
        // start edge (left in English, right in Arabic).
        let (x, y) = bed.center(&delete);
        let (l, t, r, _) = bed.bubble();
        assert!(t >= y + 14., "below the button, rtl={rtl}");
        if rtl {
            assert!((r - (x + 14.)).abs() < 0.5, "right edges line up: {r} {x}");
        } else {
            assert!((l - (x - 14.)).abs() < 0.5, "left edges line up: {l} {x}");
        }
        // Leaving hides it at once.
        bed.move_to(WIDTH / 2., HEIGHT - 60.);
        assert!(!bed.shown(), "leaving hides it, rtl={rtl}");
        // A press hides it too, until the pointer comes back.
        bed.hover(&delete);
        bed.wait(bed.delay() + 50);
        assert!(bed.shown());
        bed.tap(&delete);
        assert!(!bed.shown(), "a press hides it, rtl={rtl}");
        bed.away();
    }
}

#[test]
fn keyboard_focus_shows_it_at_once_and_esc_hides_it() {
    let bed = bed();
    for rtl in [true, false] {
        bed.set_rtl(rtl);
        let delete = bed.delete();
        bed.tab_to(&delete);
        // No time has passed: focus shows the tooltip at once.
        assert_eq!(bed.tip(), delete, "rtl={rtl}");
        bed.assert_inside("focused delete");
        bed.key(Key::Escape);
        assert!(!bed.shown(), "Esc hides it, rtl={rtl}");
        // Return and Space press the focused button.
        bed.ui.set_status("".into());
        bed.key(Key::Return);
        assert_eq!(bed.status(), delete, "Return, rtl={rtl}");
        bed.ui.set_status("".into());
        bed.key(" ");
        assert_eq!(bed.status(), delete, "Space, rtl={rtl}");
        // Tab on: the next control's tooltip replaces it; only one shows.
        bed.key(Key::Tab);
        assert!(bed.shown() && bed.tip() != delete, "rtl={rtl}");
        // Esc with a hover tooltip and focus elsewhere hides it too.
        bed.key(Key::Escape);
        bed.hover(&delete);
        bed.wait(bed.delay() + 50);
        assert_eq!(bed.tip(), delete);
        bed.key(Key::Escape);
        assert!(!bed.shown(), "Esc hides a hover tooltip, rtl={rtl}");
        bed.away();
    }
}

#[test]
fn exactly_one_tooltip_shows_and_moving_between_buttons_needs_no_new_delay() {
    let bed = bed();
    for rtl in [true, false] {
        bed.set_rtl(rtl);
        let delete = bed.delete();
        let new = if rtl { "جديد" } else { "New" };
        bed.hover(new);
        bed.wait(bed.delay() + 50);
        assert_eq!(bed.tip(), new);
        // Straight onto the next button: it takes over the one bubble.
        bed.hover(&delete);
        bed.wait(bed.delay() + 50);
        assert_eq!(bed.tip(), delete, "rtl={rtl}");
        // Focus elsewhere takes over from hover; there is still one bubble.
        bed.tab_to(new);
        assert_eq!(bed.tip(), new);
        bed.key(Key::Escape);
        bed.away();
    }
}

#[test]
fn every_icon_button_is_named_by_its_tooltip_and_a_click_hits_it() {
    let bed = bed();
    for rtl in [true, false] {
        bed.set_rtl(rtl);
        let field = bed.ui.global::<KitText>().get_command_field_label();
        let buttons: Vec<ElementHandle> = ElementQuery::from_root(&bed.ui)
            .match_accessible_role(AccessibleRole::Button)
            .find_all();
        let mut checked = 0;
        for button in buttons {
            let label = button.accessible_label().unwrap_or_default().to_string();
            // The command field and the labelled buttons show their text
            // (checked below).
            if label == field.as_str() || labelled(&button) {
                continue;
            }
            let (p, s) = (button.absolute_position(), button.size());
            bed.move_to(p.x + s.width / 2., p.y + s.height / 2.);
            bed.wait(bed.delay() + 50);
            assert!(!label.is_empty(), "every button has a name");
            assert!(
                bed.shown(),
                "a tooltip for {label:?} at {p:?} {s:?}, rtl={rtl}"
            );
            assert_eq!(bed.tip(), label, "tooltip = accessible name, rtl={rtl}");
            bed.assert_inside(&label);
            bed.move_to(WIDTH / 2., HEIGHT - 60.);
            checked += 1;
        }
        // 83 gallery icons, 10 sample buttons, 4 corners, 7 title-bar buttons.
        assert!(checked >= 100, "{checked} icon buttons, rtl={rtl}");

        // Clicks land on the button, not on its focus element.
        bed.ui.set_status("".into());
        bed.tap(&bed.delete());
        assert_eq!(bed.status(), bed.delete(), "click, rtl={rtl}");
        // A toggle flips with each click and says so.
        let bold = if rtl { "غامق" } else { "Bold" };
        let before = bed.element(bold).accessible_checked();
        assert_eq!(before, Some(true));
        assert_eq!(bed.element(bold).accessible_checkable(), Some(true));
        bed.tap(bold);
        assert_eq!(bed.element(bold).accessible_checked(), Some(false));
        bed.tap(bold);
        assert_eq!(bed.element(bold).accessible_checked(), Some(true));
        // A disabled button ignores the click but still explains itself.
        let refresh = if rtl {
            "تحديث (غير متاح الآن)"
        } else {
            "Refresh (not available now)"
        };
        assert_eq!(bed.element(refresh).accessible_enabled(), Some(false));
        bed.ui.set_status("".into());
        bed.tap(refresh);
        assert_eq!(bed.status(), "");
        bed.move_to(WIDTH / 2., HEIGHT - 60.);
        bed.hover(refresh);
        bed.wait(bed.delay() + 50);
        assert_eq!(bed.tip(), refresh);
        // Screen readers press it through the default action.
        bed.ui.set_status("".into());
        bed.element(&bed.delete())
            .invoke_accessible_default_action();
        assert_eq!(bed.status(), bed.delete());
        bed.away();
    }
}

#[test]
fn icon_label_buttons_keep_their_label_and_tell_screen_readers_the_shortcut() {
    let bed = bed();
    for rtl in [true, false] {
        bed.set_rtl(rtl);
        let (present, tip) = if rtl {
            ("عرض", "عرض الشرائح من البداية")
        } else {
            ("Present", "Present from the first slide")
        };
        let button = bed.element(present);
        assert_eq!(
            button.accessible_description().unwrap(),
            format!("{tip} (F5)")
        );
        bed.hover(present);
        bed.wait(bed.delay() + 50);
        assert_eq!(bed.tip(), tip);
        bed.tap(present);
        assert_eq!(bed.status(), present, "click, rtl={rtl}");
        // The label is the name: no tooltip repeats it.
        let new = if rtl { "جديد" } else { "New" };
        let found: Vec<_> = ElementHandle::find_by_accessible_label(&bed.ui, new)
            .filter(labelled)
            .collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].accessible_description().unwrap(), "Ctrl+N");
        let (p, s) = (found[0].absolute_position(), found[0].size());
        bed.move_to(p.x + s.width / 2., p.y + s.height / 2.);
        bed.wait(bed.delay() + 50);
        assert!(!bed.shown(), "rtl={rtl}");
        // An icon button tells it too; its tooltip is the name alone.
        assert_eq!(
            bed.element(&bed.delete()).accessible_description().unwrap(),
            "Del"
        );
        bed.away();
    }
}

#[test]
fn tooltips_flip_to_stay_inside_the_window_in_both_directions() {
    let bed = bed();
    for rtl in [true, false] {
        bed.set_rtl(rtl);
        for top in [true, false] {
            for start in [true, false] {
                let label = if rtl {
                    format!(
                        "{}{}: تلميح عند حافة النافذة",
                        if top {
                            "الزاوية العليا "
                        } else {
                            "الزاوية السفلى "
                        },
                        if start {
                            "عند البداية"
                        } else {
                            "عند النهاية"
                        }
                    )
                } else {
                    format!(
                        "{} {} corner: a tooltip at the window edge",
                        if top { "Top" } else { "Bottom" },
                        if start { "start" } else { "end" }
                    )
                };
                let (x, y) = bed.center(&label);
                // The start corner is on the left in English, the right in Arabic.
                assert_eq!(x < WIDTH / 2., start != rtl, "{label}");
                bed.hover(&label);
                bed.wait(bed.delay() + 50);
                assert_eq!(bed.tip(), label);
                bed.assert_inside(&label);
                let (l, t, r, b) = bed.bubble();
                // Below at the top; flipped above at the bottom.
                assert_eq!(bed.ui.get_tip_below(), top, "{label}");
                if top {
                    assert!(t > y, "{label}: below");
                } else {
                    assert!(b < y, "{label}: above");
                }
                // Lined up with the start edge, or flipped to the end edge
                // where the start would run out of the window.
                assert_eq!(bed.ui.get_tip_at_start(), start, "{label}");
                if x < WIDTH / 2. {
                    assert!((l - (x - 14.)).abs() < 0.5, "{label}: left edges");
                } else {
                    assert!((r - (x + 14.)).abs() < 0.5, "{label}: right edges");
                }
                bed.move_to(WIDTH / 2., HEIGHT - 60.);
            }
        }
        // The close button at the top window edge: below, flipped to its end.
        let close = bed.ui.global::<KitText>().get_close();
        bed.hover(&close);
        bed.wait(bed.delay() + 50);
        assert_eq!(bed.tip(), close.as_str());
        assert!(bed.ui.get_tip_below());
        bed.assert_inside("close");
        bed.away();
    }
}

#[test]
fn long_tooltips_wrap_at_the_maximum_width() {
    let bed = bed();
    for rtl in [true, false] {
        bed.set_rtl(rtl);
        let long = if rtl {
            "تلميح طويل: يلتف النص الطويل على عدة أسطر بعرض أقصى ثابت، ويبقى داخل النافذة دائمًا."
        } else {
            "A long tooltip: long text wraps onto several lines at a fixed maximum width and always stays inside the window."
        };
        bed.hover(long);
        bed.wait(bed.delay() + 50);
        assert_eq!(bed.tip(), long);
        assert!(bed.ui.get_tip_width() <= 280.5, "max width");
        assert!(bed.ui.get_tip_height() >= 40., "several lines");
        bed.assert_inside("long");
        bed.away();
    }
}

#[test]
fn state_icons_show_their_state_as_tooltip_and_name() {
    let bed = bed();
    for rtl in [true, false] {
        bed.set_rtl(rtl);
        let t = bed.ui.global::<KitText>();
        let defaults = [
            t.get_state_enabled(),
            t.get_state_disabled(),
            t.get_state_loading(),
            t.get_state_warning(),
            t.get_state_needs_permission(),
            t.get_state_reconnect(),
            t.get_state_conflict(),
            t.get_state_unsupported(),
            t.get_state_synced(),
            t.get_state_syncing(),
            t.get_state_offline(),
            t.get_state_saved(),
            t.get_state_locked(),
            t.get_state_signed(),
        ];
        let custom = if rtl {
            ["تعذّر الاتصال بالخادم", "لم تُحفظ التغييرات بعد", "حالة مخصّصة"]
        } else {
            [
                "Could not reach the server",
                "Changes not saved yet",
                "A custom state",
            ]
        };
        for label in defaults
            .iter()
            .map(|s| s.to_string())
            .chain(custom.iter().map(|s| s.to_string()))
        {
            let icon = bed.element(&label);
            assert_eq!(icon.accessible_role(), Some(AccessibleRole::Image));
            bed.hover(&label);
            bed.wait(bed.delay() + 50);
            assert_eq!(bed.tip(), label, "rtl={rtl}");
            bed.move_to(WIDTH / 2., HEIGHT - 60.);
        }
        // Focusable state icons show their tooltip on Tab, too.
        bed.tab_to(&t.get_state_offline());
        bed.key(Key::Escape);
        assert!(!bed.shown());
        bed.away();
    }
}

#[test]
fn the_spinner_turns_unless_the_system_asks_for_less_motion() {
    let bed = bed();
    let tokens = bed.ui.global::<Tokens>();
    assert!(bed.ui.get_loading_spins());
    let arc = bed.ui.get_loading_arc();
    bed.wait(200);
    assert_ne!(bed.ui.get_loading_arc(), arc, "the arc moves with time");
    tokens.set_reduced_motion(true);
    assert!(!bed.ui.get_loading_spins(), "it stands still");
    tokens.set_reduced_motion(false);
}

#[test]
fn only_directional_icons_mirror_and_only_in_arabic() {
    let bed = bed();
    bed.set_rtl(false);
    let (previous, next, gear) = (
        bed.ui.get_previous_drawn(),
        bed.ui.get_next_drawn(),
        bed.ui.get_settings_drawn(),
    );
    assert_ne!(previous, next);
    bed.set_rtl(true);
    assert_eq!(
        bed.ui.get_previous_drawn(),
        next,
        "previous points right in Arabic"
    );
    assert_eq!(
        bed.ui.get_next_drawn(),
        previous,
        "next points left in Arabic"
    );
    assert_eq!(bed.ui.get_settings_drawn(), gear, "the gear never mirrors");
}

#[test]
fn document_chrome_contrast_and_light_pixels() {
    use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
    use maktab_kit_gallery::Accents;
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: true,
        threading: false,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    let ui = Gallery::new().unwrap();
    wire(&ui);
    ui.window().set_size(LogicalSize::new(WIDTH, HEIGHT));
    ui.show().unwrap();
    let t = ui.global::<Tokens>();
    let a = ui.global::<Accents>();
    let luminance = |c: slint::Color| {
        let linear = |x: u8| {
            let v = f64::from(x) / 255.;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(c.red()) + 0.7152 * linear(c.green()) + 0.0722 * linear(c.blue())
    };
    let ratio = |fg, bg| {
        let (x, y) = (luminance(fg), luminance(bg));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    };
    // `tint` at `alpha` over `bg`, as a checked button is drawn.
    let over = |tint: slint::Color, alpha: f64, bg: slint::Color| {
        let mix = |t: u8, b: u8| (f64::from(t) * alpha + f64::from(b) * (1. - alpha)).round() as u8;
        slint::Color::from_rgb_u8(
            mix(tint.red(), bg.red()),
            mix(tint.green(), bg.green()),
            mix(tint.blue(), bg.blue()),
        )
    };
    for rtl in [false, true] {
        t.set_rtl(rtl);
        t.set_dark(false);
        // An accent that is no document app's looks the same either way.
        t.set_accent(a.get_maktab());
        t.set_document_chrome(false);
        let before = ui.window().take_snapshot().unwrap();
        t.set_document_chrome(true);
        let after = ui.window().take_snapshot().unwrap();
        assert!(before.as_bytes() == after.as_bytes());
        for accent in [
            a.get_nosos(),
            a.get_jadawel(),
            a.get_rosoom(),
            a.get_shara2e7(),
            a.get_wathaeq(),
        ] {
            t.set_accent(accent);
            for bg in [accent, t.get_accent_hover()] {
                assert!(ratio(t.get_primary_ink(), bg) >= 4.5);
            }
            // Plain, checked (12%), checked and hovered (28%), toolbar (30%).
            for bg in [t.get_panel(), t.get_surface(), t.get_control()] {
                for alpha in [0., 0.12, 0.28, 0.3] {
                    assert!(ratio(t.get_accent_ink(), over(accent, alpha, bg)) >= 4.5);
                }
            }
            assert!(ratio(t.get_ink(), t.get_toolbar_hover()) >= 4.5);
            // Only document windows change.
            t.set_document_chrome(false);
            assert_eq!(
                t.get_primary_ink(),
                slint::Color::from_rgb_u8(255, 255, 255)
            );
            assert_eq!(t.get_accent_ink(), accent.darker(0.25));
            t.set_document_chrome(true);
        }
        assert!(
            ratio(t.get_toolbar_hover(), t.get_surface()) > ratio(t.get_control(), t.get_surface())
        );
        t.set_dark(true);
        for accent in [
            a.get_nosos(),
            a.get_jadawel(),
            a.get_rosoom(),
            a.get_shara2e7(),
            a.get_wathaeq(),
        ] {
            t.set_accent(accent);
            assert!(ratio(t.get_primary_ink(), accent) >= 4.5);
            for bg in [t.get_panel(), t.get_popover(), t.get_control()] {
                for ink in [t.get_ink_body(), t.get_ink_muted(), t.get_accent_ink()] {
                    assert!(ratio(ink, bg) >= 4.5);
                }
                assert!(ratio(t.get_border_strong(), bg) >= 3.);
                assert!(ratio(t.get_focus(), bg) >= 3.);
            }
        }
    }
}

#[test]
fn paper_is_opt_in_and_light_always_uses_the_source() {
    use maktab_kit_gallery::PageView;
    let bed = bed();
    let ui = &bed.ui;
    let page = ui.global::<PageView>();
    assert!(!page.get_available());
    maktab_kit::install_page_view!(ui, Nosos, maktab_kit_gallery);
    page.on_remember(|_| {});
    // An Arabic keyboard in Arabic, an English one in English, whatever this
    // computer has.
    page.on_is_nine(|text, rtl| text == if rtl { ")" } else { "(" });
    page.set_choice(-1);
    let tokens = ui.global::<Tokens>();
    for rtl in [false, true] {
        tokens.set_rtl(rtl);
        tokens.set_dark(true);
        for id in 1..=3 {
            page.invoke_choose(id);
            assert_eq!(page.get_active(), id);
            for key in [Key::Control, Key::Shift] {
                bed.send(WindowEvent::KeyPressed { text: key.into() });
            }
            // The 0 of the same keyboard is another shortcut.
            bed.key(if rtl { "(" } else { ")" });
            assert_eq!(page.get_active(), id);
            bed.key(if rtl { ")" } else { "(" });
            for key in [Key::Shift, Key::Control] {
                bed.send(WindowEvent::KeyReleased { text: key.into() });
            }
            assert_eq!(page.get_active(), 0);
            page.invoke_choose(0);
            assert_eq!(page.get_active(), id);
            tokens.set_dark(false);
            assert!(!page.get_available());
            assert_eq!(page.get_active(), 0);
            tokens.set_dark(true);
            assert_eq!(page.get_active(), id);
        }
    }
}

/// WCAG contrast of two opaque colours.
fn contrast(a: slint::Color, b: slint::Color) -> f64 {
    let luminance = |c: slint::Color| {
        let linear = |x: u8| {
            let v = f64::from(x) / 255.;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(c.red()) + 0.7152 * linear(c.green()) + 0.0722 * linear(c.blue())
    };
    let (x, y) = (luminance(a), luminance(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

#[test]
fn words_on_the_accent_and_selected_words_are_readable_in_every_app() {
    let bed = bed();
    let t = bed.ui.global::<Tokens>();
    let a = bed.ui.global::<maktab_kit_gallery::Accents>();
    for (dark, document) in [(true, true), (true, false), (false, true), (false, false)] {
        t.set_dark(dark);
        t.set_document_chrome(document);
        for accent in [
            a.get_maktab(),
            a.get_nosos(),
            a.get_jadawel(),
            a.get_shara2e7(),
            a.get_wathaeq(),
            a.get_rosoom(),
            a.get_bareed(),
        ] {
            t.set_accent(accent);
            for bg in [accent, t.get_accent_hover()] {
                let ratio = contrast(t.get_on_accent(), bg);
                assert!(ratio >= 4.5, "{accent:?} on {bg:?}: {ratio:.2}");
            }
        }
        let selected = t.get_selection_background();
        let ratio = contrast(t.get_selection_ink(), selected);
        assert!(ratio >= 4.5, "selected text, dark {dark}: {ratio:.2}");
        // The words before and after the selection look different from it.
        for bg in [t.get_base(), t.get_surface(), t.get_popover()] {
            assert!(contrast(selected, bg) >= 1.3, "the selection shows");
        }
    }
}

/// A bare `TextInput` takes the colours of a selection from the widget style,
/// which can be white on light blue.
#[test]
fn every_input_of_the_kit_is_a_field() {
    let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ui");
    for file in std::fs::read_dir(folder).unwrap() {
        let path = file.unwrap().path();
        if path.extension().is_some_and(|e| e == "slint") {
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(!text.contains(": TextInput {"), "{}", path.display());
            assert!(!text.contains(":= TextInput"), "{}", path.display());
        }
    }
}
