// SPDX-License-Identifier: MPL-2.0
//! Files dragged from another program onto the window, and where they are let
//! go. The window toolkit tells which files they are but not where the pointer
//! is, so the system is asked for that.
//!
//! Works on Windows, macOS and Linux with X11. A window on Wayland is not told
//! about dragged files: keep a button that opens [`files`](crate::files) or
//! another dialog beside every place to drop on.
use slint::{ComponentHandle, LogicalPosition};
use std::path::PathBuf;

/// What happens to the dragged files.
#[derive(Clone, Debug, PartialEq)]
pub enum Drag {
    /// They are over the window, at this place in it. Told again and again
    /// while they are, also when the pointer rests.
    Over(Option<LogicalPosition>),
    /// They left the window, or the person gave up.
    Left,
    /// They were let go: all of them at once, in the order the system gives
    /// them, and the place. Folders can be among them.
    Dropped(Vec<PathBuf>, Option<LogicalPosition>),
}

/// Calls `tell` for files dragged onto the window of `ui`, never from within
/// another callback of the window. Call it once for a window: a second call
/// replaces the first, and any other filter for the events of the native
/// window.
pub fn install<C: ComponentHandle + 'static>(ui: &C, tell: impl FnMut(&C, Drag) + 'static) {
    native::install(ui, tell);
}

#[cfg(feature = "winit")]
mod native {
    use super::Drag;
    use slint::winit_030::winit::event::WindowEvent;
    use slint::winit_030::{EventResult, WinitWindowAccessor};
    use slint::{ComponentHandle, LogicalPosition, Timer, TimerMode};
    use std::cell::{Cell, RefCell};
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::time::Duration;

    /// How often the place of the pointer is told.
    const LOOK: Duration = Duration::from_millis(40);
    /// Every file is an event of its own. They come right after one another.
    const REST: Duration = Duration::from_millis(60);

    struct State {
        tell: RefCell<Box<dyn FnMut(Drag)>>,
        /// Where the pointer is in the window.
        pointer: Box<dyn Fn() -> Option<LogicalPosition>>,
        files: RefCell<Vec<PathBuf>>,
        at: Cell<Option<LogicalPosition>>,
        over: Timer,
        soon: Timer,
    }

    impl State {
        fn new(
            tell: impl FnMut(Drag) + 'static,
            pointer: impl Fn() -> Option<LogicalPosition> + 'static,
        ) -> Rc<Self> {
            Rc::new(Self {
                tell: RefCell::new(Box::new(tell)),
                pointer: Box::new(pointer),
                files: RefCell::default(),
                at: Cell::default(),
                over: Timer::default(),
                soon: Timer::default(),
            })
        }

        fn tell(&self, drag: Drag) {
            // Taken while the app is still busy with the one before.
            if let Ok(mut tell) = self.tell.try_borrow_mut() {
                tell(drag);
            }
        }

        fn run(self: &Rc<Self>, then: fn(&Self)) -> impl FnMut() + 'static {
            let state = Rc::downgrade(self);
            move || {
                if let Some(state) = state.upgrade() {
                    then(&state);
                }
            }
        }

        fn later(self: &Rc<Self>, wait: Duration, then: fn(&Self)) {
            let then = self.run(then);
            self.soon.start(TimerMode::SingleShot, wait, then);
        }

        fn event(self: &Rc<Self>, event: &WindowEvent) {
            match event {
                // One for every file as well.
                WindowEvent::HoveredFile(_) if !self.over.running() => {
                    let look = self.run(|state| state.tell(Drag::Over((state.pointer)())));
                    self.over.start(TimerMode::Repeated, LOOK, look);
                }
                WindowEvent::HoveredFileCancelled => {
                    self.over.stop();
                    self.later(Duration::ZERO, |state| state.tell(Drag::Left));
                }
                WindowEvent::DroppedFile(path) => {
                    self.over.stop();
                    if self.files.borrow().is_empty() {
                        self.at.set((self.pointer)());
                    }
                    self.files.borrow_mut().push(path.clone());
                    self.later(REST, |state| {
                        let files = state.files.take();
                        state.tell(Drag::Dropped(files, state.at.take()));
                    });
                }
                _ => {}
            }
        }
    }

    pub fn install<C: ComponentHandle + 'static>(ui: &C, mut tell: impl FnMut(&C, Drag) + 'static) {
        let (weak, there) = (ui.as_weak(), ui.as_weak());
        let state = State::new(
            move |drag| {
                if let Some(ui) = weak.upgrade() {
                    tell(&ui, drag);
                }
            },
            move || pointer(there.upgrade()?.window()),
        );
        ui.window().on_winit_window_event(move |_, event| {
            state.event(event);
            EventResult::Propagate
        });
    }

    /// Where the pointer is in the window. While files are dragged the window
    /// gets no events of the pointer, so the system is asked.
    fn pointer(window: &slint::Window) -> Option<LogicalPosition> {
        let handle = window.with_winit_window(|window| {
            use slint::winit_030::winit::raw_window_handle::HasWindowHandle;
            window.window_handle().ok().map(|handle| handle.as_raw())
        });
        system::pointer(handle??, window.scale_factor())
    }

    #[cfg(windows)]
    mod system {
        use slint::LogicalPosition;
        use slint::winit_030::winit::raw_window_handle::RawWindowHandle;
        use windows_sys::Win32::Foundation::{HWND, POINT};
        use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

        pub fn pointer(handle: RawWindowHandle, scale: f32) -> Option<LogicalPosition> {
            let RawWindowHandle::Win32(handle) = handle else {
                return None;
            };
            let mut at = POINT { x: 0, y: 0 };
            // SAFETY: `at` is valid for both calls, which only write to it. A
            // handle of a window that is gone makes the second one fail.
            let found = unsafe {
                GetCursorPos(&mut at) != 0
                    && ScreenToClient(handle.hwnd.get() as HWND, &mut at) != 0
            };
            found.then(|| LogicalPosition::new(at.x as f32 / scale, at.y as f32 / scale))
        }
    }

    #[cfg(target_os = "macos")]
    mod system {
        use objc2_app_kit::NSView;
        use slint::LogicalPosition;
        use slint::winit_030::winit::raw_window_handle::RawWindowHandle;

        pub fn pointer(handle: RawWindowHandle, _scale: f32) -> Option<LogicalPosition> {
            let RawWindowHandle::AppKit(handle) = handle else {
                return None;
            };
            // SAFETY: the view belongs to the window that gave the handle just
            // now, and this is the main thread, where that window lives.
            let view: &NSView = unsafe { handle.ns_view.cast().as_ref() };
            let in_window = view.window()?.mouseLocationOutsideOfEventStream();
            let at = view.convertPoint_fromView(in_window, None);
            let y = if view.isFlipped() {
                at.y
            } else {
                view.bounds().size.height - at.y
            };
            Some(LogicalPosition::new(at.x as f32, y as f32))
        }
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    mod system {
        use slint::LogicalPosition;
        use slint::winit_030::winit::raw_window_handle::RawWindowHandle;
        use std::cell::OnceCell;
        use x11rb::protocol::xproto::ConnectionExt;
        use x11rb::rust_connection::RustConnection;

        thread_local! {
            static X11: OnceCell<Option<RustConnection>> = const { OnceCell::new() };
        }

        pub fn pointer(handle: RawWindowHandle, scale: f32) -> Option<LogicalPosition> {
            let window = match handle {
                RawWindowHandle::Xlib(handle) => u32::try_from(handle.window).ok()?,
                RawWindowHandle::Xcb(handle) => handle.window.get(),
                _ => return None,
            };
            X11.with(|connection| {
                let connection = connection
                    .get_or_init(|| x11rb::connect(None).ok().map(|(connection, _)| connection))
                    .as_ref()?;
                let at = connection.query_pointer(window).ok()?.reply().ok()?;
                at.same_screen
                    .then(|| LogicalPosition::new(at.win_x as f32 / scale, at.win_y as f32 / scale))
            })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use i_slint_backend_testing::mock_elapsed_time;

        #[test]
        fn files_let_go_together_come_together_with_their_place() {
            i_slint_backend_testing::init_no_event_loop();
            let told = Rc::new(RefCell::new(Vec::new()));
            let at = Rc::new(Cell::new(None));
            let (sink, place) = (told.clone(), at.clone());
            let state = State::new(
                move |drag| sink.borrow_mut().push(drag),
                move || place.get(),
            );
            let here = |x| Some(LogicalPosition::new(x, 5.));
            let (one, two) = (PathBuf::from("one.pdf"), PathBuf::from("two.pdf"));

            for file in [&one, &two] {
                state.event(&WindowEvent::HoveredFile(file.clone()));
            }
            assert!(told.borrow().is_empty(), "told from inside an event");
            for x in [1., 2.] {
                at.set(here(x));
                mock_elapsed_time(LOOK);
            }
            let over = [Drag::Over(here(1.)), Drag::Over(here(2.))];
            assert_eq!(told.take(), over);

            state.event(&WindowEvent::DroppedFile(one.clone()));
            at.set(here(9.));
            state.event(&WindowEvent::DroppedFile(two.clone()));
            mock_elapsed_time(REST * 3);
            assert_eq!(told.take(), [Drag::Dropped(vec![one, two], here(2.))]);

            state.event(&WindowEvent::HoveredFile("three.pdf".into()));
            state.event(&WindowEvent::HoveredFileCancelled);
            mock_elapsed_time(LOOK * 3);
            assert_eq!(told.take(), [Drag::Left]);
        }
    }
}

#[cfg(not(feature = "winit"))]
mod native {
    /// Without the native window nobody tells about dragged files.
    pub fn install<C: slint::ComponentHandle + 'static>(
        _ui: &C,
        _tell: impl FnMut(&C, super::Drag) + 'static,
    ) {
    }
}
