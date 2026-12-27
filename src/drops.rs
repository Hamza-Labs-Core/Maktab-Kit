// SPDX-License-Identifier: MPL-2.0
//! Files dragged from another program onto the window, and where they are let
//! go. The window toolkit tells which files they are but not where the pointer
//! is, so the system is asked for that.
//!
//! On Wayland a separate queue on the window's display supplies both the
//! local file list and the position. Keep a file chooser available as well.
//!
//! Slint keeps one filter for the native events of a
//! window, and a second one replaces the first without a word. So the app has
//! that filter, and passes every event on to its [`Listener`].
use slint::LogicalPosition;
use std::path::PathBuf;

#[cfg(feature = "winit")]
pub use native::Listener;

/// What happens to the dragged files.
#[derive(Clone, Debug, PartialEq)]
pub enum Drag {
    /// They are over the window, at this place in it. Told again and again
    /// while they are, also when the pointer rests.
    Over(Option<LogicalPosition>),
    /// They left the window, or the person gave up. Files let go just before can
    /// have been told already.
    Left,
    /// They were let go: all of them at once, in the order the system gives
    /// them, and the place. Folders can be among them.
    Dropped(Vec<PathBuf>, Option<LogicalPosition>),
}

#[cfg(feature = "winit")]
mod native {
    use super::Drag;
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::event::WindowEvent;
    use slint::{ComponentHandle, LogicalPosition, Timer, TimerMode};
    use std::cell::{Cell, RefCell};
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::time::Duration;

    /// How often the place of the pointer is told.
    const LOOK: Duration = Duration::from_millis(40);

    #[cfg(target_os = "linux")]
    mod wayland;

    struct State {
        #[cfg(target_os = "linux")]
        wayland: std::cell::OnceCell<wayland::Subscription>,
        tell: RefCell<Box<dyn FnMut(Drag)>>,
        /// Where the pointer is in the window.
        pointer: Box<dyn Fn() -> Option<LogicalPosition>>,
        files: RefCell<Vec<PathBuf>>,
        at: Cell<Option<LogicalPosition>>,
        over: Timer,
        /// One for each, so that neither takes the place of the other.
        left: Timer,
        dropped: Timer,
    }

    impl State {
        fn new(
            tell: impl FnMut(Drag) + 'static,
            pointer: impl Fn() -> Option<LogicalPosition> + 'static,
        ) -> Rc<Self> {
            Rc::new(Self {
                #[cfg(target_os = "linux")]
                wayland: Default::default(),
                tell: RefCell::new(Box::new(tell)),
                pointer: Box::new(pointer),
                files: RefCell::default(),
                at: Cell::default(),
                over: Timer::default(),
                left: Timer::default(),
                dropped: Timer::default(),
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

        /// Once the events that wait now are through.
        fn soon(self: &Rc<Self>, timer: &Timer, then: fn(&Self)) {
            timer.start(TimerMode::SingleShot, Duration::ZERO, self.run(then));
        }

        fn leave(self: &Rc<Self>) {
            if self.over.running() {
                self.over.stop();
                self.soon(&self.left, |state| state.tell(Drag::Left));
            }
        }

        fn event(self: &Rc<Self>, event: &WindowEvent) {
            match event {
                // One for every file as well.
                WindowEvent::HoveredFile(_) if !self.over.running() => {
                    let look = self.run(|state| state.tell(Drag::Over((state.pointer)())));
                    self.over.start(TimerMode::Repeated, LOOK, look);
                }
                WindowEvent::HoveredFileCancelled => self.leave(),
                // The pointer moves here only when nothing is dragged: X11 can
                // keep the end of a drag to itself. macOS always tells it, and
                // scrolling during a drag counts as a move there.
                WindowEvent::CursorMoved { .. } if !cfg!(target_os = "macos") => self.leave(),
                WindowEvent::DroppedFile(path) => {
                    self.over.stop();
                    if self.files.borrow().is_empty() {
                        self.at.set((self.pointer)());
                    }
                    self.files.borrow_mut().push(path.clone());
                    // Every file is an event of its own, right after one
                    // another. No longer wait than that: some programs delete
                    // the file as soon as they have handed it over.
                    self.soon(&self.dropped, |state| {
                        let files = state.files.take();
                        state.tell(Drag::Dropped(files, state.at.take()));
                    });
                }
                _ => {}
            }
        }
    }

    /// Hears about dragged files in the events of a native window.
    ///
    /// Give it every event in the app's own filter,
    /// `on_winit_window_event`, beside whatever else the app wants to know.
    #[must_use = "it hears nothing until the filter of the window calls `hear`"]
    pub struct Listener(Rc<State>);

    impl Listener {
        /// Calls `tell` for files dragged onto the window of `ui`, never from
        /// within another callback of the window.
        pub fn new<C: ComponentHandle + 'static>(
            ui: &C,
            mut tell: impl FnMut(&C, Drag) + 'static,
        ) -> Self {
            let (weak, there) = (ui.as_weak(), ui.as_weak());
            let state = State::new(
                move |drag| {
                    if let Some(ui) = weak.upgrade() {
                        tell(&ui, drag);
                    }
                },
                move || pointer(there.upgrade()?.window()),
            );
            #[cfg(target_os = "linux")]
            wayland::install(ui.as_weak(), Rc::downgrade(&state));
            Self(state)
        }

        /// An event of the window. It is still the app's, and Slint's, as well.
        pub fn hear(&self, event: &WindowEvent) {
            self.0.event(event);
        }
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
        use slint::winit_030::winit::event::DeviceId;

        type Told = Rc<RefCell<Vec<Drag>>>;
        type Place = Rc<Cell<Option<LogicalPosition>>>;

        fn listen() -> (Listener, Told, Place) {
            let (told, at) = (Told::default(), Place::default());
            let (sink, place) = (told.clone(), at.clone());
            let state = State::new(
                move |drag| sink.borrow_mut().push(drag),
                move || place.get(),
            );
            (Listener(state), told, at)
        }

        fn here(x: f32) -> Option<LogicalPosition> {
            Some(LogicalPosition::new(x, 5.))
        }

        #[test]
        fn files_let_go_together_come_together_with_their_place() {
            i_slint_backend_testing::init_no_event_loop();
            let (drops, told, at) = listen();
            let (one, two) = (PathBuf::from("one.pdf"), PathBuf::from("two.pdf"));

            for file in [&one, &two] {
                drops.hear(&WindowEvent::HoveredFile(file.clone()));
            }
            assert!(told.borrow().is_empty(), "told from inside an event");
            for x in [1., 2.] {
                at.set(here(x));
                mock_elapsed_time(LOOK);
            }
            let over = [Drag::Over(here(1.)), Drag::Over(here(2.))];
            assert_eq!(told.take(), over);

            drops.hear(&WindowEvent::DroppedFile(one.clone()));
            at.set(here(9.));
            drops.hear(&WindowEvent::DroppedFile(two.clone()));
            assert!(told.borrow().is_empty(), "told from inside an event");
            mock_elapsed_time(LOOK * 3);
            assert_eq!(told.take(), [Drag::Dropped(vec![one, two], here(2.))]);

            drops.hear(&WindowEvent::HoveredFile("three.pdf".into()));
            drops.hear(&WindowEvent::HoveredFileCancelled);
            mock_elapsed_time(LOOK * 3);
            assert_eq!(told.take(), [Drag::Left]);
        }

        #[test]
        fn a_drag_that_leaves_does_not_take_the_files_let_go_before() {
            i_slint_backend_testing::init_no_event_loop();
            for again in [false, true] {
                let (drops, told, at) = listen();
                let one = PathBuf::from("one.pdf");
                at.set(here(1.));
                drops.hear(&WindowEvent::HoveredFile(one.clone()));
                drops.hear(&WindowEvent::DroppedFile(one.clone()));
                if again {
                    drops.hear(&WindowEvent::HoveredFile("two.pdf".into()));
                }
                drops.hear(&WindowEvent::HoveredFileCancelled);
                mock_elapsed_time(LOOK * 5);
                let dropped = Drag::Dropped(vec![one], here(1.));
                assert!(told.borrow().contains(&dropped), "{told:?}");
                assert_eq!(told.borrow().contains(&Drag::Left), again, "{told:?}");
            }
        }

        #[test]
        fn the_pointer_moving_in_the_window_ends_a_drag() {
            i_slint_backend_testing::init_no_event_loop();
            let (drops, told, _) = listen();
            let moved = WindowEvent::CursorMoved {
                device_id: DeviceId::dummy(),
                position: (3., 4.).into(),
            };
            drops.hear(&moved);
            mock_elapsed_time(LOOK * 3);
            assert!(told.borrow().is_empty(), "nothing was dragged");
            drops.hear(&WindowEvent::HoveredFile("one.pdf".into()));
            mock_elapsed_time(LOOK);
            assert_eq!(told.take(), [Drag::Over(None)]);
            drops.hear(&moved);
            drops.hear(&moved);
            mock_elapsed_time(LOOK);
            // On macOS this is someone who scrolls while dragging.
            let then = if cfg!(target_os = "macos") {
                Drag::Over(None)
            } else {
                Drag::Left
            };
            assert_eq!(told.take(), [then]);
        }

        #[test]
        fn other_events_say_nothing_and_stop_nothing() {
            i_slint_backend_testing::init_no_event_loop();
            let (drops, told, _) = listen();
            drops.hear(&WindowEvent::HoveredFile("one.pdf".into()));
            drops.hear(&WindowEvent::Focused(false));
            drops.hear(&WindowEvent::RedrawRequested);
            mock_elapsed_time(LOOK);
            assert_eq!(told.take(), [Drag::Over(None)]);
        }
    }
}
