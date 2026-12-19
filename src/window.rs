// SPDX-License-Identifier: MPL-2.0
//! Window behaviour behind the frameless title bar: move, resize, minimize,
//! maximize/restore and close.
//!
//! Forward the title bar's `chrome` callback (and the `ResizeFrame`'s) here:
//!
//! ```ignore
//! let weak = ui.as_weak();
//! ui.on_chrome(move |action| maktab_kit::window::act(&weak.unwrap(), &action));
//! ```
use slint::ComponentHandle;
use std::cell::RefCell;
use std::time::{Duration, Instant};

/// Two clicks on the empty title bar within this time maximize or restore.
pub const DOUBLE_CLICK: Duration = Duration::from_millis(500);

/// Pairs plain clicks on the empty title bar into double-clicks.
///
/// Slint's own double-click count restarts when the click before landed on
/// another element, so the first double-click after clicking the document
/// would be lost. The title bar reports every plain click instead and this
/// pairs them by time, per window.
#[derive(Debug, Default)]
pub struct ClickPairer {
    last: Option<(usize, Instant)>,
}

impl ClickPairer {
    /// Record a click on window `window` at `now`; true when it completes a
    /// double-click. A third quick click starts a new pair.
    pub fn click(&mut self, window: usize, now: Instant) -> bool {
        let double = self.last.is_some_and(|(w, t)| {
            w == window
                && now
                    .checked_duration_since(t)
                    .is_some_and(|d| d < DOUBLE_CLICK)
        });
        self.last = if double { None } else { Some((window, now)) };
        double
    }

    /// Forget a pending first click, e.g. after the window moved.
    pub fn reset(&mut self) {
        self.last = None;
    }
}

thread_local! {
    static PAIRER: RefCell<ClickPairer> = RefCell::new(ClickPairer::default());
}

fn window_key(window: &slint::Window) -> usize {
    window as *const slint::Window as usize
}

/// Maximize or restore. Popups (the switcher, the palette, the app's own
/// menus) close first, as they would on a native caption click.
pub fn toggle_maximize(window: &slint::Window) {
    close_popups(window);
    window.set_maximized(!window.is_maximized());
}

/// Close every open popup of the window.
pub fn close_popups(window: &slint::Window) {
    // Slint 1.19 has no public call for this. The kit pins that exact version,
    // so the internal call stays in one place until a public one exists.
    slint::private_unstable_api::re_exports::WindowInner::from_pub(window).close_all_popups();
}

/// Run one title-bar action:
///
/// - `click`: a plain click on empty bar space; two within [`DOUBLE_CLICK`]
///   maximize or restore.
/// - `drag`: move the window with the system's own move loop.
/// - `minimize`, `maximize` (toggles restore), `close`.
/// - `resize0`..`resize7`: resize from N, S, W, E, NW, NE, SW, SE.
///
/// `close` goes through the window's close request, so the app's
/// `on_close_requested` (and any unsaved-changes prompt in it) still runs.
pub fn act<C: ComponentHandle + 'static>(ui: &C, action: &str) {
    let window = ui.window();
    match action {
        "click" => {
            let double = PAIRER.with(|p| p.borrow_mut().click(window_key(window), Instant::now()));
            if double {
                toggle_maximize(window);
            }
        }
        "minimize" => window.set_minimized(true),
        "maximize" => toggle_maximize(window),
        "close" => request_close(ui),
        "drag" => {
            PAIRER.with(|p| p.borrow_mut().reset());
            native::drag(ui, None);
        }
        _ => {
            if let Some(edge) = action
                .strip_prefix("resize")
                .and_then(|n| n.parse::<usize>().ok())
                .filter(|&n| n < 8)
            {
                native::drag(ui, Some(edge));
            }
        }
    }
}

/// Ask the window to close, as the system close button would. Runs after the
/// current event handler returns: the app's close handler may open a dialog.
pub fn request_close<C: ComponentHandle + 'static>(ui: &C) {
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let Some(ui) = weak.upgrade() {
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::CloseRequested);
        }
    });
}

#[cfg(feature = "winit")]
mod native {
    use slint::winit_030::{WinitWindowAccessor, winit::window::ResizeDirection};
    use slint::{
        ComponentHandle, LogicalPosition, Timer,
        platform::{PointerEventButton, WindowEvent},
    };
    use std::time::Duration;

    /// Start the system move (`None`) or resize loop from the pressed button.
    pub fn drag<C: ComponentHandle + 'static>(ui: &C, edge: Option<usize>) {
        use ResizeDirection::*;
        let directions = [
            North, South, West, East, NorthWest, NorthEast, SouthWest, SouthEast,
        ];
        let started = ui.window().with_winit_window(|w| match edge {
            None => w.drag_window().is_ok(),
            Some(i) => w.drag_resize_window(directions[i]).is_ok(),
        });
        if started == Some(true) {
            // The system loop consumes the button release. End the press
            // here, or the title bar keeps the pointer grab.
            let weak = ui.as_weak();
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(ui) = weak.upgrade() {
                    ui.window().dispatch_event(WindowEvent::PointerReleased {
                        position: LogicalPosition::new(-1., -1.),
                        button: PointerEventButton::Left,
                    });
                }
            });
        }
    }
}

#[cfg(not(feature = "winit"))]
mod native {
    /// Without the native window there is no system move or resize loop.
    pub fn drag<C: slint::ComponentHandle + 'static>(_ui: &C, _edge: Option<usize>) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_quick_clicks_make_one_double_click() {
        let mut p = ClickPairer::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert!(!p.click(1, at(0)));
        assert!(p.click(1, at(200)));
        // A third click starts a new pair.
        assert!(!p.click(1, at(300)));
        // Too slow: the second click becomes the first of a new pair.
        assert!(!p.click(1, at(900)));
        assert!(p.click(1, at(1000)));
        // Exactly the limit is too slow.
        assert!(!p.click(1, at(2000)));
        assert!(!p.click(1, at(2500)));
    }

    #[test]
    fn clicks_on_different_windows_never_pair() {
        let mut p = ClickPairer::default();
        let start = Instant::now();
        assert!(!p.click(1, start));
        assert!(!p.click(2, start + Duration::from_millis(100)));
        assert!(p.click(2, start + Duration::from_millis(200)));
    }

    #[test]
    fn a_drag_between_clicks_breaks_the_pair() {
        let mut p = ClickPairer::default();
        let start = Instant::now();
        assert!(!p.click(1, start));
        p.reset();
        assert!(!p.click(1, start + Duration::from_millis(100)));
    }

    #[test]
    fn clock_going_backwards_is_not_a_double_click() {
        let mut p = ClickPairer::default();
        let start = Instant::now() + Duration::from_secs(1);
        assert!(!p.click(1, start));
        assert!(!p.click(1, start - Duration::from_millis(100)));
    }
}
