// SPDX-License-Identifier: MPL-2.0
//! Windows 11 Snap Layouts on the title bar's own maximize button.
//!
//! Windows shows the snap-layout menu (on hover, and for Win+Z) only when the
//! window answers `WM_NCHITTEST` with `HTMAXBUTTON` over its maximize button.
//! A frameless window does not, so on Windows [`install`] subclasses the
//! native window and answers it from the title bar's laid-out button
//! rectangle, in either direction and at any scale. Because the button area is
//! then non-client, the subclass also handles its hover, press and click and
//! reports hover and press back to the title bar, which draws them as before.
//!
//! On other platforms [`install`] does nothing.
//!
//! ```ignore
//! maktab_kit::snap::install(&ui, maktab_kit::snap::Hooks {
//!     rect: |ui| maktab_kit::snap::ButtonRect {
//!         x: ui.get_maximize_x(), y: ui.get_maximize_y(),
//!         width: ui.get_maximize_width(), height: ui.get_maximize_height(),
//!     },
//!     state: |ui, hovered, pressed| {
//!         ui.set_maximize_hovered(hovered);
//!         ui.set_maximize_pressed(pressed);
//!     },
//!     toggle: |ui| ui.invoke_chrome("maximize".into()),
//!     covered: |_| false,
//! });
//! ```

/// The maximize button's rectangle in window coordinates, logical pixels:
/// the title bar's `maximize-x`, `maximize-y`, `maximize-width` and
/// `maximize-height`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ButtonRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// How the snap handler talks to the app's window component.
pub struct Hooks<C> {
    /// Read the maximize button's rectangle from the title bar.
    pub rect: fn(&C) -> ButtonRect,
    /// Show the button hovered and pressed (the title bar's
    /// `maximize-hovered` and `maximize-pressed`).
    pub state: fn(&C, bool, bool),
    /// Maximize or restore, through the same path as a click on the button.
    pub toggle: fn(&C),
    /// Whether something (a modal dialog) covers the button right now.
    pub covered: fn(&C) -> bool,
}

impl<C> Clone for Hooks<C> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<C> Copy for Hooks<C> {}

/// The edge-resize strip the `ResizeFrame` uses, in logical pixels. The hit
/// test leaves it to the resize frame when the window is not maximized.
pub const RESIZE_STRIP: f32 = 4.;

/// Whether a point in physical client pixels is on the maximize button.
///
/// `strip` is the top resize strip (0 when maximized, when the button reaches
/// up to the screen edge so the top pixel row still snaps), `scale` the
/// window's scale factor, `covered` true while a dialog lies over the button.
pub fn hit(rect: ButtonRect, covered: bool, strip: f32, scale: f32, x: i32, y: i32) -> bool {
    let top = if strip == 0. { 0. } else { rect.y.max(strip) };
    let (x, y) = (x as f32, y as f32);
    !covered
        && rect.width > 0.
        && x >= rect.x * scale
        && x < (rect.x + rect.width) * scale
        && y >= top * scale
        && y < (rect.y + rect.height) * scale
}

/// Install the Snap Layouts handler on the window of `ui`. Call it once,
/// before or after `show()`; it waits for the native window.
#[cfg(all(windows, feature = "winit"))]
pub fn install<C: slint::ComponentHandle + 'static>(ui: &C, hooks: Hooks<C>) {
    win::install(ui, hooks);
}

/// Snap Layouts exist only on Windows: nothing to install here.
#[cfg(not(all(windows, feature = "winit")))]
pub fn install<C: slint::ComponentHandle + 'static>(_ui: &C, _hooks: Hooks<C>) {}

#[cfg(all(windows, feature = "winit"))]
mod win {
    use super::{ButtonRect, Hooks, RESIZE_STRIP, hit};
    use slint::ComponentHandle;
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::{cell::Cell, rc::Rc};
    use windows_sys::Win32::{
        Foundation::{HWND, POINT},
        Graphics::Gdi::ScreenToClient,
        System::SystemServices::MK_LBUTTON,
        UI::{
            Controls::WM_MOUSELEAVE,
            Input::KeyboardAndMouse::{
                GetCapture, ReleaseCapture, SetCapture, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT,
                TrackMouseEvent,
            },
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    };

    /// The app's window, seen from the window procedure.
    pub(super) trait Host {
        /// Whether a physical client point is on the maximize button.
        fn hit(&self, x: i32, y: i32) -> bool;
        fn show(&self, hovered: bool, pressed: bool);
        fn toggle(&self);
        fn dismiss(&self);
    }

    struct Handle<C: ComponentHandle> {
        ui: slint::Weak<C>,
        hooks: Hooks<C>,
    }

    impl<C: ComponentHandle + 'static> Host for Handle<C> {
        fn hit(&self, x: i32, y: i32) -> bool {
            self.ui.upgrade().is_some_and(|ui| {
                let window = ui.window();
                let strip = if window.is_maximized() {
                    0.
                } else {
                    RESIZE_STRIP
                };
                let rect: ButtonRect = (self.hooks.rect)(&ui);
                hit(
                    rect,
                    (self.hooks.covered)(&ui),
                    strip,
                    window.scale_factor(),
                    x,
                    y,
                )
            })
        }
        fn show(&self, hovered: bool, pressed: bool) {
            if let Some(ui) = self.ui.upgrade() {
                (self.hooks.state)(&ui, hovered, pressed);
            }
        }
        fn toggle(&self) {
            if let Some(ui) = self.ui.upgrade() {
                (self.hooks.toggle)(&ui);
            }
        }
        fn dismiss(&self) {
            if let Some(ui) = self.ui.upgrade() {
                crate::window::close_popups(ui.window());
            }
        }
    }

    fn message_point(l: isize) -> POINT {
        POINT {
            x: l as i16 as i32,
            y: (l >> 16) as i16 as i32,
        }
    }

    #[derive(Clone, Copy, Default, PartialEq, Debug)]
    pub(super) struct Button {
        pub hovered: bool,
        /// Only true while we own capture for a native maximize press.
        pub armed: bool,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(super) enum Event {
        Enter,
        Down,
        Up,
        OffButton,
        Leave,
    }

    #[derive(Debug, PartialEq)]
    pub(super) enum Request {
        TrackLeave,
        Capture,
    }

    /// What a message means for the button, and whether to swallow it.
    pub(super) fn classify(msg: u32, w: usize, armed: bool, inside: bool) -> (Option<Event>, bool) {
        let max = w == HTMAXBUTTON as usize;
        match msg {
            // winit counts every client button press and releases capture on
            // the last up. Keep overlapping clicks out of that count while we
            // own it.
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK if armed => (Some(Event::Leave), true),
            WM_RBUTTONDOWN | WM_RBUTTONUP | WM_RBUTTONDBLCLK | WM_MBUTTONDOWN | WM_MBUTTONUP
            | WM_MBUTTONDBLCLK | WM_XBUTTONDOWN | WM_XBUTTONUP | WM_XBUTTONDBLCLK
                if armed =>
            {
                (None, true)
            }
            // Captured coordinates are client-relative, even outside the
            // window. A posted leave can describe an earlier crossing.
            WM_NCMOUSELEAVE | WM_MOUSELEAVE if armed => (None, false),
            WM_MOUSEMOVE if armed => {
                let event = if w & MK_LBUTTON as usize == 0 {
                    Event::Leave
                } else if inside {
                    Event::Enter
                } else {
                    Event::OffButton
                };
                (Some(event), true)
            }
            WM_LBUTTONUP if armed => (Some(if inside { Event::Up } else { Event::Leave }), true),
            WM_NCMOUSEMOVE if armed => (None, true),
            WM_NCLBUTTONUP if armed && !max => (Some(Event::Leave), true),
            WM_NCMOUSEMOVE if max => (Some(Event::Enter), false),
            // Never pass a maximize press on: the default handler would draw
            // the legacy caption button.
            WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if max => (Some(Event::Down), true),
            WM_NCLBUTTONUP if max => (Some(Event::Up), true),
            WM_SHOWWINDOW if w == 0 => (Some(Event::Leave), false),
            WM_NCMOUSEMOVE | WM_MOUSEMOVE => (Some(Event::OffButton), false),
            WM_NCMOUSELEAVE | WM_CANCELMODE | WM_KILLFOCUS | WM_CAPTURECHANGED
            | WM_ENTERSIZEMOVE | WM_SIZE | WM_NCLBUTTONUP | WM_LBUTTONUP => {
                (Some(Event::Leave), false)
            }
            _ => (None, false),
        }
    }

    impl Button {
        pub(super) fn pressed(self) -> bool {
            self.armed && self.hovered
        }

        pub(super) fn request(self, event: Event) -> Option<Request> {
            match event {
                Event::Down if !self.armed => Some(Request::Capture),
                Event::Enter if !self.armed && !self.hovered => Some(Request::TrackLeave),
                _ => None,
            }
        }

        /// Apply an event; true when it completes a click on the button.
        pub(super) fn update(&mut self, event: Event, acquired: bool) -> bool {
            if !acquired {
                *self = Self::default();
                return false;
            }
            let toggle = event == Event::Up && self.armed;
            match event {
                Event::Enter => self.hovered = true,
                Event::Down => {
                    *self = Self {
                        hovered: true,
                        armed: true,
                    }
                }
                Event::OffButton => self.hovered = false,
                Event::Up | Event::Leave => *self = Self::default(),
            }
            toggle
        }
    }

    pub(super) struct State {
        pub host: Rc<dyn Host>,
        pub button: Cell<Button>,
        // A timer may outlive the HWND and its boxed subclass state.
        pub dismissal_pending: Rc<Cell<bool>>,
    }

    impl State {
        pub(super) fn new(host: Rc<dyn Host>) -> Self {
            Self {
                host,
                button: Cell::default(),
                dismissal_pending: Rc::default(),
            }
        }

        /// Run the toggle, or close popups, after the window procedure
        /// returns: both can re-enter it. Returns whether a timer was queued.
        /// Popup dismissals coalesce; maximize clicks never do.
        pub(super) fn defer_action(&self, msg: u32, w: usize, event: Event, toggle: bool) -> bool {
            let resized = msg == WM_SIZE && matches!(w as u32, SIZE_MAXIMIZED | SIZE_RESTORED);
            if !toggle && !resized && msg != WM_ENTERSIZEMOVE && event != Event::Down {
                return false;
            }
            if !toggle && self.dismissal_pending.replace(true) {
                return false;
            }
            let pending = self.dismissal_pending.clone();
            let host = self.host.clone();
            slint::Timer::single_shot(std::time::Duration::ZERO, move || {
                if toggle {
                    host.toggle();
                } else {
                    pending.set(false);
                    host.dismiss();
                }
            });
            true
        }
    }

    pub(super) fn install<C: ComponentHandle + 'static>(ui: &C, hooks: Hooks<C>) {
        let weak = ui.as_weak();
        // The native window may only exist once the event loop runs.
        let _ = slint::spawn_local(async move {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(window) = ui.window().winit_window().await else {
                return;
            };
            let Ok(handle) = window.window_handle() else {
                return;
            };
            let RawWindowHandle::Win32(handle) = handle.as_raw() else {
                return;
            };
            let hwnd = handle.hwnd.get() as HWND;
            let host: Rc<dyn Host> = Rc::new(Handle { ui: weak, hooks });
            let ptr = Box::into_raw(Box::new(State::new(host)));
            // SAFETY: `ptr` is a live allocation handed to the subclass, which
            // frees it on WM_NCDESTROY; on failure we free it here.
            unsafe {
                if SetWindowSubclass(hwnd, Some(callback), 1, ptr as usize) == 0 {
                    drop(Box::from_raw(ptr));
                }
            }
        });
    }

    unsafe extern "system" fn callback(
        hwnd: HWND,
        msg: u32,
        w: usize,
        l: isize,
        id: usize,
        data: usize,
    ) -> isize {
        // SAFETY: the subclass owns this allocation on the UI thread until
        // WM_NCDESTROY, and every call below runs on that thread.
        unsafe {
            let ptr = data as *mut State;
            if msg == WM_NCDESTROY {
                RemoveWindowSubclass(hwnd, Some(callback), id);
                drop(Box::from_raw(ptr));
                return DefSubclassProc(hwnd, msg, w, l);
            }
            let state = &*ptr;
            if msg == WM_NCHITTEST {
                let mut point = message_point(l);
                if ScreenToClient(hwnd, &mut point) != 0 && state.host.hit(point.x, point.y) {
                    return HTMAXBUTTON as isize;
                }
                return DefSubclassProc(hwnd, msg, w, l);
            }
            if msg == WM_CAPTURECHANGED && l as HWND == hwnd {
                return DefSubclassProc(hwnd, msg, w, l);
            }
            let previous = state.button.get();
            let inside = previous.armed && matches!(msg, WM_MOUSEMOVE | WM_LBUTTONUP) && {
                let p = message_point(l);
                state.host.hit(p.x, p.y)
            };
            let (event, swallow) = classify(msg, w, previous.armed, inside);
            if let Some(event) = event {
                let mut button = previous;
                let acquired = match previous.request(event) {
                    Some(Request::Capture) => {
                        // Never take over a client drag already owned by winit.
                        GetCapture().is_null() && {
                            SetCapture(hwnd);
                            GetCapture() == hwnd
                        }
                    }
                    Some(Request::TrackLeave) => {
                        TrackMouseEvent(&mut TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_NONCLIENT | TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        }) != 0
                    }
                    None => true,
                };
                let toggle = button.update(event, acquired);
                state.defer_action(msg, w, event, toggle);
                if previous != button {
                    state.button.set(button);
                    state.host.show(button.hovered, button.pressed());
                    // ReleaseCapture sends WM_CAPTURECHANGED right away. Clear
                    // our state first and always forward that message.
                    if previous.armed
                        && !button.armed
                        && msg != WM_CAPTURECHANGED
                        && GetCapture() == hwnd
                    {
                        ReleaseCapture();
                    }
                }
            }
            if swallow {
                // Handled X-button messages require TRUE.
                return matches!(msg, WM_XBUTTONDOWN | WM_XBUTTONUP | WM_XBUTTONDBLCLK) as isize;
            }
            DefSubclassProc(hwnd, msg, w, l)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const MAX: usize = HTMAXBUTTON as usize;
        const HELD: usize = MK_LBUTTON as usize;

        /// Feed a message with successful tracking and capture; returns
        /// (toggle, swallow).
        fn send(button: &mut Button, msg: u32, w: usize, inside: bool) -> (bool, bool) {
            let (event, swallow) = classify(msg, w, button.armed, inside);
            let toggle = event.is_some_and(|e| button.update(e, true));
            (toggle, swallow)
        }

        #[test]
        fn signed_screen_coordinates_on_secondary_monitors() {
            // The test screen sits at negative X.
            let point = message_point(0xffce_f060_u32 as isize);
            assert_eq!((point.x, point.y), (-4000, -50));
        }

        #[test]
        fn only_maximize_clicks_are_consumed_without_capture() {
            let plain = |msg, w| classify(msg, w, false, false);
            let caption = HTCAPTION as usize;
            for msg in [WM_NCLBUTTONDOWN, WM_NCLBUTTONDBLCLK] {
                assert_eq!(plain(msg, MAX), (Some(Event::Down), true));
                assert_eq!(plain(msg, caption), (None, false));
            }
            assert_eq!(plain(WM_NCLBUTTONUP, MAX), (Some(Event::Up), true));
            assert_eq!(plain(WM_NCLBUTTONUP, caption), (Some(Event::Leave), false));
            assert_eq!(plain(WM_NCMOUSEMOVE, MAX), (Some(Event::Enter), false));
            assert_eq!(
                plain(WM_NCMOUSEMOVE, caption),
                (Some(Event::OffButton), false)
            );
            assert_eq!(plain(WM_MOUSEMOVE, 0), (Some(Event::OffButton), false));
            assert_eq!(plain(WM_LBUTTONUP, 0), (Some(Event::Leave), false));
            assert_eq!(plain(WM_SHOWWINDOW, 1), (None, false));
        }

        #[test]
        fn hover_press_and_release_toggle_once() {
            let mut button = Button::default();
            assert_eq!(button.request(Event::Enter), Some(Request::TrackLeave));
            send(&mut button, WM_NCMOUSEMOVE, MAX, true);
            assert!(button.hovered && !button.pressed());
            assert_eq!(
                send(&mut button, WM_NCLBUTTONDOWN, MAX, true),
                (false, true)
            );
            assert!(button.pressed());
            // With capture, the release arrives as a client message.
            assert_eq!(send(&mut button, WM_LBUTTONUP, 0, true), (true, true));
            assert!(!button.armed && !button.hovered);
            send(&mut button, WM_NCMOUSEMOVE, MAX, true);
            send(&mut button, WM_NCMOUSELEAVE, 0, false);
            assert!(!button.hovered);
        }

        #[test]
        fn overlapping_client_clicks_do_not_release_maximize_capture() {
            for (down, double, up) in [
                (WM_RBUTTONDOWN, WM_RBUTTONDBLCLK, WM_RBUTTONUP),
                (WM_MBUTTONDOWN, WM_MBUTTONDBLCLK, WM_MBUTTONUP),
                (WM_XBUTTONDOWN, WM_XBUTTONDBLCLK, WM_XBUTTONUP),
            ] {
                let mut button = Button::default();
                send(&mut button, WM_NCLBUTTONDOWN, MAX, true);
                for msg in [down, up, double, up] {
                    assert_eq!(send(&mut button, msg, HELD, true), (false, true));
                    assert!(button.pressed());
                }
                assert_eq!(send(&mut button, WM_LBUTTONUP, 0, true), (true, true));
                for msg in [down, up, double] {
                    assert_eq!(send(&mut button, msg, 0, false), (false, false));
                }
            }
        }

        #[test]
        fn stray_client_left_press_is_consumed_and_cancels_maximize() {
            for msg in [WM_LBUTTONDOWN, WM_LBUTTONDBLCLK] {
                let mut button = Button::default();
                send(&mut button, WM_NCLBUTTONDOWN, MAX, true);
                assert_eq!(send(&mut button, msg, HELD, true), (false, true));
                assert!(!button.armed && !button.hovered);
                assert_eq!(send(&mut button, WM_LBUTTONUP, 0, true), (false, false));
            }
        }

        #[test]
        fn capture_loss_and_window_changes_cancel_without_consuming_messages() {
            for msg in [
                WM_CAPTURECHANGED,
                WM_SIZE,
                WM_SHOWWINDOW,
                WM_CANCELMODE,
                WM_KILLFOCUS,
            ] {
                let mut button = Button::default();
                send(&mut button, WM_NCLBUTTONDOWN, MAX, true);
                assert_eq!(send(&mut button, msg, 0, false), (false, false));
                assert!(!button.armed && !button.hovered);
                assert_eq!(send(&mut button, WM_LBUTTONUP, 0, true), (false, false));
            }
        }

        #[test]
        fn dragging_off_and_back_toggles_once_on_return() {
            for down in [WM_NCLBUTTONDOWN, WM_NCLBUTTONDBLCLK] {
                let mut button = Button::default();
                send(&mut button, WM_NCMOUSEMOVE, MAX, true);
                assert_eq!(send(&mut button, down, MAX, true), (false, true));
                assert_eq!(send(&mut button, WM_MOUSEMOVE, HELD, false), (false, true));
                assert!(!button.pressed() && button.armed);
                assert_eq!(send(&mut button, WM_MOUSEMOVE, HELD, true), (false, true));
                send(&mut button, WM_NCMOUSELEAVE, 0, false);
                send(&mut button, WM_MOUSELEAVE, 0, false);
                assert!(button.pressed());
                assert_eq!(send(&mut button, WM_LBUTTONUP, 0, true), (true, true));
                assert_eq!(send(&mut button, WM_NCLBUTTONUP, MAX, true), (false, true));
            }
        }

        #[test]
        fn releasing_outside_cancels() {
            let mut button = Button::default();
            send(&mut button, WM_NCLBUTTONDOWN, MAX, true);
            assert_eq!(send(&mut button, WM_LBUTTONUP, 0, false), (false, true));
            assert!(!button.armed);
            send(&mut button, WM_NCLBUTTONDOWN, MAX, true);
            // A move without the button held means the release was missed.
            assert_eq!(send(&mut button, WM_MOUSEMOVE, 0, true), (false, true));
            assert!(!button.armed && !button.hovered);
        }

        #[test]
        fn tracking_or_capture_failure_never_arms_the_button() {
            let mut button = Button::default();
            assert_eq!(button.request(Event::Down), Some(Request::Capture));
            for event in [Event::Enter, Event::Down] {
                button.update(event, false);
                assert!(!button.hovered && !button.armed);
            }
            button.update(Event::Down, true);
            button.update(Event::OffButton, true);
            assert_eq!(button.request(Event::Enter), None);
        }

        #[derive(Default)]
        struct Probe {
            toggles: Cell<u32>,
            dismissals: Cell<u32>,
        }
        impl Host for Probe {
            fn hit(&self, _: i32, _: i32) -> bool {
                false
            }
            fn show(&self, _: bool, _: bool) {}
            fn toggle(&self) {
                self.toggles.set(self.toggles.get() + 1);
            }
            fn dismiss(&self) {
                self.dismissals.set(self.dismissals.get() + 1);
            }
        }

        #[test]
        fn resize_bursts_queue_one_dismissal_per_turn_without_losing_clicks() {
            i_slint_backend_testing::init_no_event_loop();
            let probe = Rc::new(Probe::default());
            let state = State::new(probe.clone());
            for turn in 1..=2 {
                assert!(state.defer_action(WM_ENTERSIZEMOVE, 0, Event::Leave, false));
                for _ in 0..50 {
                    assert!(!state.defer_action(
                        WM_SIZE,
                        SIZE_RESTORED as usize,
                        Event::Leave,
                        false
                    ));
                }
                assert!(state.defer_action(WM_LBUTTONUP, 0, Event::Up, true));
                assert!(state.dismissal_pending.get());
                i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(1));
                assert!(!state.dismissal_pending.get());
                assert_eq!(probe.toggles.get(), turn);
                assert_eq!(probe.dismissals.get(), turn);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The maximize button at 32×28 in a 1440px bar: 6px from the left edge
    /// plus the minimize button in Arabic, mirrored in English.
    fn rects() -> [(&'static str, ButtonRect); 2] {
        [
            (
                "rtl",
                ButtonRect {
                    x: 46.,
                    y: 6.,
                    width: 32.,
                    height: 28.,
                },
            ),
            (
                "ltr",
                ButtonRect {
                    x: 1362.,
                    y: 6.,
                    width: 32.,
                    height: 28.,
                },
            ),
        ]
    }

    #[test]
    fn edges_at_each_scale_and_direction() {
        for scale in [1.0_f32, 1.5, 2.0] {
            for (dir, rect) in rects() {
                let at = |x: i32, y: i32| hit(rect, false, RESIZE_STRIP, scale, x, y);
                let left = (rect.x * scale).ceil() as i32;
                let top = (rect.y * scale).ceil() as i32;
                let right = ((rect.x + rect.width) * scale).ceil() as i32;
                let bottom = ((rect.y + rect.height) * scale).ceil() as i32;
                assert!(
                    at(left, top) && at(right - 1, bottom - 1),
                    "{dir} at {scale}"
                );
                assert!(!at(left - 1, top) && !at(right, top), "{dir} at {scale}");
                assert!(!at(left, top - 1) && !at(left, bottom), "{dir} at {scale}");
                // The center hits; the empty bar a button away does not.
                let cx = ((rect.x + rect.width / 2.) * scale) as i32;
                let cy = ((rect.y + rect.height / 2.) * scale) as i32;
                assert!(at(cx, cy), "{dir} at {scale}");
                assert!(!at((700. * scale) as i32, cy), "{dir} at {scale}");
            }
        }
    }

    #[test]
    fn rtl_and_ltr_buttons_sit_at_opposite_ends() {
        let [(_, rtl), (_, ltr)] = rects();
        assert!(hit(rtl, false, RESIZE_STRIP, 1., 60, 20));
        assert!(!hit(ltr, false, RESIZE_STRIP, 1., 60, 20));
        assert!(hit(ltr, false, RESIZE_STRIP, 1., 1378, 20));
        assert!(!hit(rtl, false, RESIZE_STRIP, 1., 1378, 20));
    }

    #[test]
    fn maximized_reaches_the_screen_top_and_restored_leaves_the_resize_strip() {
        for scale in [1.0_f32, 1.5, 2.0] {
            let rect = ButtonRect {
                x: 46.,
                y: 2.,
                width: 32.,
                height: 28.,
            };
            let x = (60. * scale) as i32;
            // Restored: the top strip belongs to the resize frame.
            assert!(!hit(rect, false, RESIZE_STRIP, scale, x, 0));
            assert!(!hit(
                rect,
                false,
                RESIZE_STRIP,
                scale,
                x,
                (3.9 * scale) as i32
            ));
            assert!(hit(
                rect,
                false,
                RESIZE_STRIP,
                scale,
                x,
                (4. * scale).ceil() as i32
            ));
            // Maximized: the very top pixel row snaps too.
            assert!(hit(rect, false, 0., scale, x, 0));
            assert!(!hit(rect, false, 0., scale, x, -1));
        }
    }

    #[test]
    fn covered_or_unlaid_buttons_never_hit() {
        let [(_, rect), _] = rects();
        assert!(!hit(rect, true, RESIZE_STRIP, 1., 60, 20));
        assert!(!hit(ButtonRect::default(), false, 0., 1., 0, 0));
    }
}
