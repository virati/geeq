//! Dragging files out of geeq into other apps (Wayland only).
//!
//! winit has no drag source, so this talks Wayland directly on winit's own
//! connection: a second `wl_seat` pointer catches the serial of each button
//! press (a drag needs the serial of the press that started it), and a
//! background thread serves the dropped data (`text/uri-list`, the plain
//! path, and an image's own bytes) to whichever app it lands in. The thread
//! keeps serving even while geeq gets no input and so draws no frames.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::WlDataOffer;
use wayland_client::protocol::wl_data_source::{self, WlDataSource};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};

/// A ready drag source for geeq's window.
pub struct DragOut {
    conn: Connection,
    qh: QueueHandle<State>,
    manager: WlDataDeviceManager,
    device: WlDataDevice,
    surface: WlSurface,
    /// Serial of the latest pointer button press on geeq's window.
    serial: Arc<AtomicU32>,
}

/// State owned by the serving thread.
struct State {
    pointer: Option<WlPointer>,
    serial: Arc<AtomicU32>,
    /// The offer of a drag passing over geeq, released when it leaves.
    dnd_offer: Option<WlDataOffer>,
    /// The clipboard's current offer, released when it changes.
    selection: Option<WlDataOffer>,
}

impl DragOut {
    /// Sets up dragging for the window behind `handles` (eframe's creation
    /// context). `None` off Wayland, or if the compositor lacks a piece.
    pub fn new(handles: &(impl HasWindowHandle + HasDisplayHandle)) -> Option<Self> {
        let RawDisplayHandle::Wayland(display) = handles.display_handle().ok()?.as_raw() else {
            return None;
        };
        let RawWindowHandle::Wayland(window) = handles.window_handle().ok()?.as_raw() else {
            return None;
        };
        // SAFETY: winit owns the display and surface and keeps both alive
        // for as long as the window (and so the app holding this) lives.
        let conn = Connection::from_backend(unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) });
        let surface_id = unsafe { ObjectId::from_ptr(WlSurface::interface(), window.surface.as_ptr().cast()) }.ok()?;
        let surface = WlSurface::from_id(&conn, surface_id).ok()?;

        let (globals, mut queue) = registry_queue_init::<State>(&conn).ok()?;
        let qh = queue.handle();
        let seat: WlSeat = globals.bind(&qh, 1..=7, ()).ok()?;
        let manager: WlDataDeviceManager = globals.bind(&qh, 1..=3, ()).ok()?;
        let device = manager.get_data_device(&seat, &qh, ());

        let serial = Arc::new(AtomicU32::new(0));
        let mut state = State { pointer: None, serial: serial.clone(), dnd_offer: None, selection: None };
        // Learn the seat's capabilities (and so get the pointer) before
        // handing the queue to its thread.
        queue.roundtrip(&mut state).ok()?;
        std::thread::Builder::new()
            .name("geeq-dragout".into())
            .spawn(move || while queue.blocking_dispatch(&mut state).is_ok() {})
            .ok()?;
        Some(Self { conn, qh, manager, device, surface, serial })
    }

    /// Starts dragging `paths` to other apps. Only works while the button
    /// that went down on geeq's window is still held. Whether it started.
    pub fn start(&self, paths: &[PathBuf]) -> bool {
        if paths.is_empty() {
            return false;
        }
        let serial = self.serial.load(Ordering::Relaxed);
        if serial == 0 {
            return false;
        }
        let source = self.manager.create_data_source(&self.qh, paths.to_vec());
        for mime in offered_mimes(paths) {
            source.offer(mime.to_string());
        }
        if source.version() >= 3 {
            // Copy only: a file manager must not move the user's file away.
            source.set_actions(DndAction::Copy);
        }
        self.device.start_drag(Some(&source), &self.surface, None, serial);
        self.conn.flush().is_ok()
    }
}

/// The formats dragged files are offered in: a file reference list first,
/// then paths as text, then (for a single image) the picture itself.
fn offered_mimes(paths: &[PathBuf]) -> Vec<&'static str> {
    let mut mimes = vec!["text/uri-list", "text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];
    if let [only] = paths {
        if let Some(image) = image_mime(only) {
            mimes.push(image);
        }
    }
    mimes
}

/// The image type of `path` by extension, for apps that take picture data.
fn image_mime(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        _ => return None,
    })
}

/// `file://` URI for `path`, with every byte outside the unreserved set
/// (and `/`) percent-encoded.
pub fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut uri = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri
}

/// The bytes sent for `mime`.
fn payload(paths: &[PathBuf], mime: &str) -> std::io::Result<Vec<u8>> {
    match mime {
        "text/uri-list" => {
            let mut out = String::new();
            for p in paths {
                out.push_str(&file_uri(p));
                out.push_str("\r\n");
            }
            Ok(out.into_bytes())
        }
        m if m.starts_with("image/") => match paths {
            [only] => std::fs::read(only),
            _ => Ok(Vec::new()),
        },
        _ => {
            use std::os::unix::ffi::OsStrExt;
            let mut out = Vec::new();
            for (i, p) in paths.iter().enumerate() {
                if i > 0 {
                    out.push(b'\n');
                }
                out.extend_from_slice(p.as_os_str().as_bytes());
            }
            Ok(out)
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &WlRegistry, _: <WlRegistry as Proxy>::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WlSeat, ()> for State {
    fn event(state: &mut Self, seat: &WlSeat, event: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = event {
            let has = caps.contains(wl_seat::Capability::Pointer);
            match (has, state.pointer.is_some()) {
                (true, false) => state.pointer = Some(seat.get_pointer(qh, ())),
                (false, true) => {
                    if let Some(p) = state.pointer.take() {
                        if p.version() >= 3 {
                            p.release();
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(state: &mut Self, _: &WlPointer, event: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_pointer::Event::Button { serial, state: WEnum::Value(wl_pointer::ButtonState::Pressed), .. } = event {
            state.serial.store(serial, Ordering::Relaxed);
        }
    }
}

impl Dispatch<WlDataDeviceManager, ()> for State {
    fn event(_: &mut Self, _: &WlDataDeviceManager, _: <WlDataDeviceManager as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WlDataDevice, ()> for State {
    fn event(state: &mut Self, _: &WlDataDevice, event: wl_data_device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        // geeq takes nothing in through this device; just free the offers
        // the compositor announces so they don't pile up.
        match event {
            wl_data_device::Event::Enter { id, .. } => {
                if let Some(old) = std::mem::replace(&mut state.dnd_offer, id) {
                    old.destroy();
                }
            }
            wl_data_device::Event::Leave | wl_data_device::Event::Drop => {
                if let Some(old) = state.dnd_offer.take() {
                    old.destroy();
                }
            }
            wl_data_device::Event::Selection { id } => {
                if let Some(old) = std::mem::replace(&mut state.selection, id) {
                    old.destroy();
                }
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(State, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

impl Dispatch<WlDataOffer, ()> for State {
    fn event(_: &mut Self, _: &WlDataOffer, _: <WlDataOffer as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WlDataSource, Vec<PathBuf>> for State {
    fn event(_: &mut Self, source: &WlDataSource, event: wl_data_source::Event, paths: &Vec<PathBuf>, _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                // Write off-thread: a slow reader must not stall the queue.
                let paths = paths.clone();
                std::thread::spawn(move || {
                    if let Ok(bytes) = payload(&paths, &mime_type) {
                        let _ = std::fs::File::from(fd).write_all(&bytes);
                    }
                });
            }
            wl_data_source::Event::Cancelled | wl_data_source::Event::DndFinished => source.destroy(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_escapes_spaces_and_unicode() {
        assert_eq!(file_uri(Path::new("/a b/ü#1.jpg")), "file:///a%20b/%C3%BC%231.jpg");
    }

    #[test]
    fn images_also_offer_their_bytes() {
        let jpg = vec![PathBuf::from("/x/p.JPG")];
        let vid = vec![PathBuf::from("/x/v.mp4")];
        let png = vec![PathBuf::from("/x/p q.png")];
        assert!(offered_mimes(&jpg).contains(&"image/jpeg"));
        assert!(!offered_mimes(&vid).iter().any(|m| m.starts_with("image/")));
        assert_eq!(payload(&png, "text/uri-list").unwrap(), b"file:///x/p%20q.png\r\n");
    }

    #[test]
    fn multi_file_drag_offers_uri_list_and_newline_paths() {
        let paths = vec![PathBuf::from("/x/a 1.jpg"), PathBuf::from("/x/b.jpg")];
        assert!(!offered_mimes(&paths).iter().any(|m| m.starts_with("image/")));
        assert_eq!(
            payload(&paths, "text/uri-list").unwrap(),
            b"file:///x/a%201.jpg\r\nfile:///x/b.jpg\r\n"
        );
        assert_eq!(
            payload(&paths, "text/plain").unwrap(),
            b"/x/a 1.jpg\n/x/b.jpg"
        );
    }
}
