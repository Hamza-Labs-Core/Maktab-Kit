// SPDX-License-Identifier: MPL-2.0
//! winit reads the display socket. Dispatch only our pending events, on
//! Slint's thread, so neither a round trip nor a slow sender blocks drawing.
use super::{Drag, LOOK, State};
use slint::winit_030::{
    WinitWindowAccessor,
    winit::{
        raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle},
        window::Window,
    },
};
use slint::{ComponentHandle, LogicalPosition, Timer, TimerMode};
use std::{
    cell::RefCell,
    collections::HashMap,
    io::{self, Read},
    os::{
        fd::AsFd,
        unix::{ffi::OsStringExt, net::UnixStream},
    },
    path::PathBuf,
    rc::{Rc, Weak},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::Backend,
    protocol::{
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::{DndAction, WlDataDeviceManager},
        wl_data_offer::{self, WlDataOffer},
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
    },
};

const MIME: &str = "text/uri-list";
const MAX_BYTES: usize = 1024 * 1024;
const MAX_FILES: usize = 4096;

// A data device sees every surface on its display. Share it so another
// window cannot reject the current window's offer.
thread_local! {
    static DISPLAYS: RefCell<HashMap<usize, Weak<RefCell<Display>>>> = RefCell::default();
}

pub(super) struct Subscription {
    // Field order matters. Release the guest connection before the last
    // native window keeping winit's display alive.
    _display: Rc<RefCell<Display>>,
    _window: Arc<Window>,
}

pub(super) fn install<C: ComponentHandle + 'static>(ui: slint::Weak<C>, listener: Weak<State>) {
    let _ = slint::spawn_local(async move {
        let Some(ui) = ui.upgrade() else { return };
        let Ok(window) = ui.window().winit_window().await else {
            return;
        };
        let Some(state) = listener.upgrade() else {
            return;
        };
        let (Ok(display), Ok(surface)) = (window.display_handle(), window.window_handle()) else {
            return;
        };
        let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(surface)) =
            (display.as_raw(), surface.as_raw())
        else {
            return;
        };
        let key = display.display.as_ptr() as usize;
        let shared = DISPLAYS.with_borrow_mut(|displays| {
            displays.retain(|_, d| d.strong_count() != 0);
            if let Some(existing) = displays.get(&key).and_then(Weak::upgrade) {
                return existing;
            }
            // SAFETY: each subscription owns its winit window until after the
            // shared display is dropped. No backend clones escape the display.
            let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
            let shared = Display::start(Connection::from_backend(backend));
            displays.insert(key, Rc::downgrade(&shared));
            shared
        });
        shared
            .borrow_mut()
            .dnd
            .windows
            .insert(surface.surface.as_ptr() as usize, listener);
        let _ = state.wayland.set(Subscription {
            _display: shared,
            _window: window,
        });
    });
}

struct Display {
    connection: Connection,
    queue: EventQueue<Dnd>,
    dnd: Dnd,
    timer: Timer,
}

impl Display {
    fn start(connection: Connection) -> Rc<RefCell<Self>> {
        let queue = connection.new_event_queue();
        connection.display().get_registry(&queue.handle(), ());
        let _ = connection.flush();
        let display = Rc::new(RefCell::new(Self {
            connection,
            queue,
            dnd: Dnd::default(),
            timer: Timer::default(),
        }));
        let weak = Rc::downgrade(&display);
        display
            .borrow()
            .timer
            .start(TimerMode::Repeated, LOOK, move || {
                let Some(display) = weak.upgrade() else {
                    return;
                };
                let messages = display.borrow_mut().poll();
                drop(display);
                for (window, message) in messages {
                    if let Some(state) = window.upgrade() {
                        state.tell(message)
                    }
                }
            });
        display
    }

    fn poll(&mut self) -> Vec<(Weak<State>, Drag)> {
        self.dnd.windows.retain(|_, w| w.strong_count() != 0);
        if self
            .dnd
            .active
            .as_ref()
            .is_some_and(|drag| drag.window.strong_count() == 0)
        {
            self.dnd.active = None;
        }
        if self
            .dnd
            .transfer
            .as_ref()
            .is_some_and(|transfer| transfer.drag.window.strong_count() == 0)
        {
            self.dnd.transfer = None;
        }
        if self.queue.dispatch_pending(&mut self.dnd).is_err() {
            tracing::warn!("Wayland file drag queue stopped");
            self.timer.stop();
            self.dnd.leave();
            self.dnd.transfer = None;
        }
        if let Some(drag) = &self.dnd.active {
            self.dnd
                .messages
                .push((drag.window.clone(), Drag::Over(Some(drag.at))));
        }
        if let Some(transfer) = &mut self.dnd.transfer
            && let Some(event) = transfer.poll()
        {
            self.dnd
                .messages
                .push((transfer.drag.window.clone(), event));
            self.dnd.transfer = None;
        }
        let _ = self.connection.flush();
        std::mem::take(&mut self.dnd.messages)
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        self.dnd.active = None;
        self.dnd.transfer = None;
        self.dnd.seats.clear();
        let _ = self.connection.flush();
    }
}

#[derive(Default)]
struct Dnd {
    windows: HashMap<usize, Weak<State>>,
    manager: Option<WlDataDeviceManager>,
    seats: HashMap<u32, Seat>,
    active: Option<Hover>,
    transfer: Option<Transfer>,
    messages: Vec<(Weak<State>, Drag)>,
}

struct Seat {
    seat: WlSeat,
    device: Option<WlDataDevice>,
}

impl Drop for Seat {
    fn drop(&mut self) {
        if let Some(device) = &self.device
            && device.version() >= 2
        {
            device.release()
        }
        if self.seat.version() >= 5 {
            self.seat.release()
        }
    }
}

wayland_client::delegate_noop!(Dnd: ignore WlSeat);
wayland_client::delegate_noop!(Dnd: ignore WlDataDeviceManager);

impl Dispatch<WlRegistry, ()> for Dnd {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        q: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_data_device_manager" => {
                    state.manager = Some(registry.bind(name, version.min(3), q, ()))
                }
                "wl_seat" => {
                    state.seats.insert(
                        name,
                        Seat {
                            seat: registry.bind(name, version.min(5), q, ()),
                            device: None,
                        },
                    );
                }
                _ => return,
            },
            wl_registry::Event::GlobalRemove { name } => {
                state.seats.remove(&name);
                if state.active.as_ref().is_some_and(|drag| drag.seat == name) {
                    state.leave()
                }
                return;
            }
            _ => return,
        }
        if let Some(manager) = &state.manager {
            for (&name, seat) in &mut state.seats {
                seat.device
                    .get_or_insert_with(|| manager.get_data_device(&seat.seat, q, name));
            }
        }
    }
}

#[derive(Default)]
struct Offered {
    files: AtomicBool,
    copy: AtomicBool,
}

impl Dispatch<WlDataOffer, Offered> for Dnd {
    fn event(
        _: &mut Self,
        _: &WlDataOffer,
        event: wl_data_offer::Event,
        data: &Offered,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_offer::Event::Offer { mime_type } if mime_type == MIME => {
                data.files.store(true, Ordering::Relaxed)
            }
            wl_data_offer::Event::Action { dnd_action } => data.copy.store(
                dnd_action == WEnum::Value(DndAction::Copy),
                Ordering::Relaxed,
            ),
            _ => {}
        }
    }
}

struct Hover {
    seat: u32,
    window: Weak<State>,
    offer: WlDataOffer,
    at: LogicalPosition,
}

impl Drop for Hover {
    fn drop(&mut self) {
        self.offer.destroy()
    }
}

impl Dnd {
    fn leave(&mut self) {
        if let Some(drag) = self.active.take() {
            self.messages.push((drag.window.clone(), Drag::Left));
        }
    }
}

impl Dispatch<WlDataDevice, u32> for Dnd {
    wayland_client::event_created_child!(Dnd, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, Offered::default()),
    ]);

    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        &seat: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_data_device::Event;
        match event {
            Event::Selection { id: Some(offer) } => offer.destroy(),
            Event::Enter {
                serial,
                surface,
                x,
                y,
                id: Some(offer),
            } => {
                let target = state.windows.get(&(surface.id().as_ptr() as usize));
                let Some(window) = target
                    .filter(|_| {
                        offer
                            .data::<Offered>()
                            .is_some_and(|data| data.files.load(Ordering::Relaxed))
                    })
                    .cloned()
                else {
                    offer.destroy();
                    return;
                };
                state.leave();
                if offer.version() >= 3 {
                    offer.set_actions(DndAction::Copy, DndAction::Copy)
                }
                offer.accept(serial, Some(MIME.into()));
                // Surface coordinates are already logical, including on HiDPI.
                state.active = Some(Hover {
                    seat,
                    window,
                    offer,
                    at: LogicalPosition::new(x as f32, y as f32),
                });
            }
            _ if state.active.as_ref().is_none_or(|drag| drag.seat != seat) => {}
            Event::Motion { x, y, .. } => {
                if let Some(drag) = &mut state.active {
                    drag.at = LogicalPosition::new(x as f32, y as f32)
                }
            }
            Event::Leave => state.leave(),
            Event::Drop => {
                if let Some(drag) = state.active.take() {
                    let window = drag.window.clone();
                    if state.transfer.is_none()
                        && let Ok(transfer) = Transfer::start(drag)
                    {
                        state.transfer = Some(transfer);
                    } else {
                        tracing::debug!("Wayland file transfer unavailable");
                        state.messages.push((window, Drag::Left));
                    }
                }
            }
            _ => {}
        }
    }
}

struct Transfer {
    drag: Hover,
    reader: UnixStream,
    started: Instant,
    bytes: Vec<u8>,
}

impl Transfer {
    fn start(drag: Hover) -> io::Result<Self> {
        let (reader, writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        drag.offer.receive(MIME.into(), writer.as_fd());
        Ok(Self {
            drag,
            reader,
            started: Instant::now(),
            bytes: Vec::new(),
        })
    }

    fn poll(&mut self) -> Option<Drag> {
        let mut buf = [0; 8192];
        while self.started.elapsed() < Duration::from_secs(10) {
            match self.reader.read(&mut buf) {
                Ok(0) => {
                    let files = paths(&self.bytes);
                    if files.is_empty() {
                        break;
                    }
                    if self.drag.offer.version() >= 3
                        && self
                            .drag
                            .offer
                            .data::<Offered>()
                            .is_some_and(|data| data.copy.load(Ordering::Relaxed))
                    {
                        self.drag.offer.finish();
                    }
                    tracing::debug!(count = files.len(), "Wayland files received");
                    return Some(Drag::Dropped(files, Some(self.drag.at)));
                }
                Ok(n) if self.bytes.len() + n <= MAX_BYTES => {
                    self.bytes.extend_from_slice(&buf[..n])
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return None,
                _ => break,
            }
        }
        tracing::debug!("Wayland file transfer empty, invalid, too large or timed out");
        Some(Drag::Left)
    }
}

fn paths(bytes: &[u8]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for line in bytes.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(path) = local_path(line) {
            if files.len() == MAX_FILES {
                return Vec::new();
            }
            files.push(path);
        }
    }
    files
}

fn local_path(line: &[u8]) -> Option<PathBuf> {
    let (scheme, rest) = line.split_at_checked(5)?;
    if !scheme.eq_ignore_ascii_case(b"file:") {
        return None;
    }
    let path = if let Some(rest) = rest.strip_prefix(b"//") {
        let (host, path) = rest.split_at(rest.iter().position(|&b| b == b'/')?);
        if !host.is_empty() && !host.eq_ignore_ascii_case(b"localhost") {
            return None;
        }
        path
    } else {
        rest
    };
    if !path.starts_with(b"/") {
        return None;
    }
    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.iter().copied();
    while let Some(b) = bytes.next() {
        let b = match b {
            b'%' => {
                let hi = char::from(bytes.next()?).to_digit(16)?;
                let lo = char::from(bytes.next()?).to_digit(16)?;
                (hi * 16 + lo) as u8
            }
            b'?' | b'#' | b'\r' => return None,
            _ => b,
        };
        if b == 0 {
            return None;
        }
        decoded.push(b);
    }
    Some(std::ffi::OsString::from_vec(decoded).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_files_in_order() {
        let data = b"# ignored\r\nfile:///tmp/%D9%83%D8%AA%D8%A7%D8%A8%20%231.pdf\r\nFILE://LOCALHOST/a+b%25\nfile:/last";
        assert_eq!(
            paths(data),
            [
                PathBuf::from("/tmp/كتاب #1.pdf"),
                PathBuf::from("/a+b%"),
                PathBuf::from("/last")
            ]
        );
    }

    #[test]
    fn reject_remote_malformed_and_excess_files() {
        assert!(paths(b"https://a/b\nfile://server/tmp/a\nfile:relative\nfile:///a%\nfile:///a%xy\nfile:///a%00\nfile:///a?b\nfile:///a#b").is_empty());
        assert!(paths(&b"file:///a\n".repeat(MAX_FILES + 1)).is_empty());
    }
}
