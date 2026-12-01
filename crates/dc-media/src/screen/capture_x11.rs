//! X11 screen capture over x11rb: MIT-SHM (`XShmGetImage`) with a plain `GetImage` fallback, polled at the
//! share's frame rate. The worker's `want` gate is asked before every grab, so a frame the consumer would
//! drop costs no copy, mirroring the Windows capture's readback gate. The mouse pointer is composited from
//! XFixes when the share asks for it.
//!
//! A window is captured from its own drawable: with a compositor (the usual desktop) that is the window's
//! real contents even while covered; without one, covered parts are whatever the server kept. A display is
//! a rectangle of the root window at the RandR CRTC's position.
//!
//! The [`Stale`] step logic repeats `capture.rs`'s: the two platforms must agree on when a silent source is
//! acted on, and the Windows module cannot be shared without moving code that only it uses.
#![allow(unsafe_code)]

use super::SourceId;
use crate::{Error, Result};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::{randr, shm, xfixes, xproto};
use x11rb::rust_connection::RustConnection;

type Conn = RustConnection;

/// A captured picture: tightly packed BGRA, alpha ignored.
pub(crate) struct Frame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    /// When the grab finished: its RTP timestamp, so the encode time does not jitter the viewers' playout.
    pub at: Instant,
}

/// The official `graphicsCaptureStaleFrameTimeoutMs`: how long a source may deliver nothing before the
/// capturer acts on it.
pub(crate) const GRAPHICS_CAPTURE_STALE: Duration = Duration::from_secs(5);

/// What a share does about a source that stopped delivering frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stale {
    /// Ask the shared window to paint again, so the compositor hands over a new frame.
    Repaint,
    /// Recreate the frame pool, as after a resize.
    Reset,
}

/// The step due after `since_fresh` without a new frame when `taken` steps have already been taken since
/// the last fresh one: a repaint after one timeout, then a reset after each further one.
pub(crate) fn stale_step(since_fresh: Duration, taken: u32) -> Option<Stale> {
    if since_fresh < GRAPHICS_CAPTURE_STALE.saturating_mul(taken.saturating_add(1)) {
        return None;
    }
    Some(if taken == 0 {
        Stale::Repaint
    } else {
        Stale::Reset
    })
}

/// Where frames are grabbed from, in server terms.
#[derive(Clone, Copy)]
struct Region {
    /// The root window for a display, the window itself for a window source.
    drawable: u32,
    /// The offset of the picture inside the drawable (the CRTC's position for a display, zero for a window).
    x: i16,
    y: i16,
    width: u32,
    height: u32,
    /// The picture's top-left corner in root coordinates, for placing the XFixes cursor image.
    origin_x: i32,
    origin_y: i32,
}

pub(crate) struct Capture {
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    region: Arc<Mutex<Region>>,
    source: SourceId,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Capture {
    /// Starts capturing `source`. `want` is asked before each grab, so a frame the consumer would drop costs
    /// no copy. `deliver` runs on the capture thread for each frame that was wanted. `on_closed` fires once
    /// when the source goes away. The first grab happens here, so a source that cannot be captured at all
    /// (gone, unmapped, an unsupported visual) fails the start instead of the first frame.
    pub(crate) fn start(
        source: SourceId,
        cursor: bool,
        fps: u32,
        cancel: &AtomicBool,
        want: impl Fn() -> bool + Send + Sync + 'static,
        deliver: impl FnMut(Frame) + Send + 'static,
        on_closed: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty()) {
            return Err(Error::unavailable(
                "screen capture needs an X11 session (on Wayland only XWayland windows are visible to X11)",
            ));
        }
        if cancel.load(Ordering::Acquire) {
            return Err(Error::unavailable("screen capture was cancelled"));
        }
        let (connection, screen) = x11rb::connect(None)
            .map_err(|_| Error::unavailable("screen capture could not reach the X server"))?;
        let region = resolve(&connection, screen, source)?;
        let mut grabber = Grabber::new(connection, screen, region, cursor)?;
        // The probe grab: a source that refuses here refuses the whole share.
        grabber.grab(region).map(|_| ()).map_err(|error| match error {
            GrabError::Dead => Error::unavailable("the selected source is gone"),
            GrabError::Failed(message) => Error::failed(message),
        })?;

        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let shared_region = Arc::new(Mutex::new(region));
        let thread = {
            let stop = stop.clone();
            let alive = alive.clone();
            let region = shared_region.clone();
            let want = Arc::new(want);
            let on_closed = Arc::new(on_closed);
            let mut deliver = deliver;
            std::thread::Builder::new()
                .name("dc-media-screen-x11".into())
                .spawn(move || {
                    let interval = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
                    let mut grabs: u32 = 0;
                    loop {
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        let began = Instant::now();
                        if want() {
                            // A window can be resized or moved under the share: re-read its geometry
                            // every so often so the grab follows it (a display's CRTC is re-read on
                            // refresh instead).
                            grabs += 1;
                            if matches!(source, SourceId::Window(_)) && grabs % 30 == 1 && grabs > 1
                            {
                                if let Ok(fresh) = resolve(grabber.connection(), grabber.screen, source)
                                {
                                    *region.lock().unwrap_or_else(|e| e.into_inner()) = fresh;
                                }
                            }
                            let current = *region.lock().unwrap_or_else(|e| e.into_inner());
                            match grabber.grab(current) {
                                Ok(frame) => deliver(frame),
                                Err(GrabError::Dead) => {
                                    alive.store(false, Ordering::Release);
                                    on_closed();
                                    return;
                                }
                                Err(GrabError::Failed(_)) => {}
                            }
                        }
                        let spent = began.elapsed();
                        if spent < interval {
                            std::thread::sleep(interval - spent);
                        }
                    }
                })
                .map_err(|error| Error::failed(format!("screen capture thread: {error}")))?
        };
        Ok(Self {
            stop,
            alive,
            region: shared_region,
            source,
            thread: Some(thread),
        })
    }

    /// The X11 capture thread notices a dead source itself; there is no event queue to drain here.
    pub(crate) fn pump_events(&self) {}

    /// Whether the captured window or display is still alive. A minimized window still exists, so
    /// minimizing does not trigger closure.
    pub(crate) fn is_source_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Acts on a stale source (see [`stale_step`]). Returns `false` if the captured source is no longer
    /// alive. A polled capture needs no repaint nudge; a reset re-reads the source's geometry, which is
    /// what a resize or a mode change needs.
    pub(crate) fn refresh(&self, step: Stale) -> bool {
        if !self.is_source_alive() {
            return false;
        }
        match step {
            Stale::Repaint => true,
            Stale::Reset => {
                if let Ok((connection, screen)) = x11rb::connect(None)
                    && let Ok(fresh) = resolve(&connection, screen, self.source)
                {
                    *self.region.lock().unwrap_or_else(|e| e.into_inner()) = fresh;
                }
                self.is_source_alive()
            }
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Resolves a source to the rectangle grabbed for it, on a fresh query over `connection`.
fn resolve(connection: &Conn, screen: usize, source: SourceId) -> Result<Region> {
    let root = connection.setup().roots[screen].root;
    match source {
        SourceId::Display(crtc) => {
            let info = randr::get_crtc_info(connection, crtc as u32, x11rb::CURRENT_TIME)
                .map_err(|_| Error::unavailable("the selected display is gone"))?
                .reply()
                .map_err(|_| Error::unavailable("the selected display is gone"))?;
            if info.width == 0 || info.height == 0 {
                return Err(Error::unavailable("the selected display is off"));
            }
            Ok(Region {
                drawable: root,
                x: info.x,
                y: info.y,
                width: u32::from(info.width),
                height: u32::from(info.height),
                origin_x: i32::from(info.x),
                origin_y: i32::from(info.y),
            })
        }
        SourceId::Window(window) => {
            let window = window as u32;
            let geometry = xproto::get_geometry(connection, window)
                .map_err(|_| Error::unavailable("the selected window is gone"))?
                .reply()
                .map_err(|_| Error::unavailable("the selected window is gone"))?;
            let attributes = xproto::get_window_attributes(connection, window)
                .map_err(|_| Error::unavailable("the selected window is gone"))?
                .reply()
                .map_err(|_| Error::unavailable("the selected window is gone"))?;
            if attributes.map_state != xproto::MapState::VIEWABLE {
                return Err(Error::unavailable(
                    "the selected window is minimized or hidden",
                ));
            }
            let origin = xproto::translate_coordinates(
                connection,
                window,
                root,
                0,
                0,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| (i32::from(reply.dst_x), i32::from(reply.dst_y)))
            .unwrap_or((0, 0));
            Ok(Region {
                drawable: window,
                x: 0,
                y: 0,
                width: u32::from(geometry.width),
                height: u32::from(geometry.height),
                origin_x: origin.0,
                origin_y: origin.1,
            })
        }
    }
}

enum GrabError {
    /// The drawable is gone (a closed window, a removed CRTC): the share is over.
    Dead,
    /// A grab failed but the source may recover (a transient server error).
    Failed(&'static str),
}

/// The frame grabber: one connection, an MIT-SHM segment when the server offers one.
struct Grabber {
    connection: Conn,
    screen: usize,
    /// The server format's scanline pad in bits: a row's stride follows from it and the width alone.
    pad: usize,
    shm: Option<Shm>,
    cursor: bool,
}

struct Shm {
    segment: shm::Seg,
    ptr: *mut u8,
    len: usize,
}

// SAFETY: the segment is only touched by the capture thread that owns the Grabber.
unsafe impl Send for Shm {}

impl Grabber {
    fn new(connection: Conn, screen: usize, region: Region, cursor: bool) -> Result<Self> {
        let setup = connection.setup();
        let root_depth = setup.roots[screen].root_depth;
        let format = setup
            .pixmap_formats
            .iter()
            .find(|format| format.depth == root_depth)
            .ok_or_else(|| Error::unavailable("the X visual is not supported"))?;
        if format.bits_per_pixel != 32 || setup.image_byte_order != xproto::ImageOrder::LSB_FIRST {
            return Err(Error::unavailable(
                "screen capture needs a 32bpp little-endian X visual",
            ));
        }
        let visual = setup.roots[screen]
            .allowed_depths
            .iter()
            .filter(|depth| depth.depth == root_depth)
            .flat_map(|depth| depth.visuals.iter())
            .find(|visual| visual.visual_id == setup.roots[screen].root_visual)
            .ok_or_else(|| Error::unavailable("the X visual is not supported"))?;
        if visual.red_mask != 0xFF0000 || visual.green_mask != 0xFF00 || visual.blue_mask != 0xFF {
            return Err(Error::unavailable(
                "screen capture needs an RGB X visual",
            ));
        }
        let pad = format.scanline_pad as usize;
        let stride = ((region.width as usize * 32 + pad - 1) / pad) * (pad / 8);
        let bytes = stride * region.height as usize;
        let shm = Shm::attach(&connection, bytes);
        if cursor {
            // Best effort: without XFixes the share simply has no pointer in it.
            let _ = xfixes::query_version(&connection, 4, 0);
        }
        Ok(Self {
            connection,
            screen,
            pad,
            shm,
            cursor,
        })
    }

    fn connection(&self) -> &Conn {
        &self.connection
    }

    fn grab(&mut self, region: Region) -> std::result::Result<Frame, GrabError> {
        // The segment was sized for the region at start; a bigger region (a grown window, a mode change)
        // re-attaches at the new size, and a failure falls back to plain GetImage for good.
        let bytes = self.stride_for(region) * region.height as usize;
        if let Some(shm) = &self.shm
            && shm.len < bytes
        {
            self.shm = Shm::attach(&self.connection, bytes);
        }
        let mut data = if let Some(shm) = &self.shm {
            let reply = shm::get_image(
                &self.connection,
                region.drawable,
                region.x,
                region.y,
                region.width as u16,
                region.height as u16,
                !0,
                xproto::ImageFormat::Z_PIXMAP.into(),
                shm.segment,
                0,
            )
            .map_err(|_| GrabError::Failed("shm get_image"))?
            .reply()
            .map_err(|_| self.classify(region))?;
            let size = (reply.size as usize).min(shm.len);
            // SAFETY: the server wrote `size` bytes into the segment this grabber owns, and the reply
            // returning means the write is complete.
            let raw = unsafe { std::slice::from_raw_parts(shm.ptr, size) };
            pack(raw, region.width, region.height, self.stride_for(region))
        } else {
            let reply = xproto::get_image(
                &self.connection,
                xproto::ImageFormat::Z_PIXMAP,
                region.drawable,
                region.x,
                region.y,
                region.width as u16,
                region.height as u16,
                !0,
            )
            .map_err(|_| GrabError::Failed("get_image"))?
            .reply()
            .map_err(|_| self.classify(region))?;
            pack(
                &reply.data,
                region.width,
                region.height,
                self.stride_for(region),
            )
        };
        if self.cursor {
            self.composite_cursor(&mut data, region);
        }
        Ok(Frame {
            width: region.width,
            height: region.height,
            data,
            at: Instant::now(),
        })
    }

    fn stride_for(&self, region: Region) -> usize {
        ((region.width as usize * 32 + self.pad - 1) / self.pad) * (self.pad / 8)
    }

    /// A failed grab on a window that no longer exists ends the share; anything else is retried next tick.
    fn classify(&self, region: Region) -> GrabError {
        if region.drawable != self.connection.setup().roots[self.screen].root {
            let alive = xproto::get_window_attributes(&self.connection, region.drawable)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some();
            if !alive {
                return GrabError::Dead;
            }
        }
        GrabError::Failed("get_image reply")
    }

    /// Draws the XFixes pointer image over the frame at its root position.
    fn composite_cursor(&self, data: &mut [u8], region: Region) {
        let Ok(cookie) = xfixes::get_cursor_image(&self.connection) else {
            return;
        };
        let Ok(image) = cookie.reply() else {
            return;
        };
        let base_x = i32::from(image.x) - i32::from(image.xhot) - region.origin_x;
        let base_y = i32::from(image.y) - i32::from(image.yhot) - region.origin_y;
        let (width, height) = (region.width as i32, region.height as i32);
        for cy in 0..i32::from(image.height) {
            let y = base_y + cy;
            if !(0..height).contains(&y) {
                continue;
            }
            for cx in 0..i32::from(image.width) {
                let x = base_x + cx;
                if !(0..width).contains(&x) {
                    continue;
                }
                let Some(&pixel) = image
                    .cursor_image
                    .get(cy as usize * image.width as usize + cx as usize)
                else {
                    continue;
                };
                let alpha = (pixel >> 24) as u8;
                if alpha == 0 {
                    continue;
                }
                let at = (y as usize * region.width as usize + x as usize) * 4;
                // The cursor image is ARGB; the frame is BGRA, which is the same byte order in memory.
                let src = [
                    (pixel & 0xFF) as u8,
                    ((pixel >> 8) & 0xFF) as u8,
                    ((pixel >> 16) & 0xFF) as u8,
                ];
                if alpha == 255 {
                    data[at..at + 3].copy_from_slice(&src);
                } else {
                    let a = u32::from(alpha);
                    for (channel, value) in src.iter().enumerate() {
                        let dst = u32::from(data[at + channel]);
                        data[at + channel] = ((u32::from(*value) * a + dst * (255 - a)) / 255) as u8;
                    }
                }
                data[at + 3] = 255;
            }
        }
    }
}

impl Shm {
    fn attach(connection: &Conn, bytes: usize) -> Option<Self> {
        // SAFETY: a fresh private segment, marked for removal as soon as both sides hold it; the address
        // stays valid until the Drop below detaches it.
        unsafe {
            let id = libc::shmget(libc::IPC_PRIVATE, bytes.max(1), libc::IPC_CREAT | 0o600);
            if id < 0 {
                return None;
            }
            let ptr = libc::shmat(id, std::ptr::null(), 0);
            if ptr.is_null() || ptr as isize == -1 {
                libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut());
                return None;
            }
            let segment = connection.generate_id().ok()?;
            if shm::attach(connection, segment, id as u32, false)
                .ok()?
                .check()
                .is_err()
            {
                libc::shmdt(ptr);
                libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut());
                return None;
            }
            libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut());
            Some(Self {
                segment,
                ptr: ptr as *mut u8,
                len: bytes,
            })
        }
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        // SAFETY: the segment and address come from this type's own attach, detached exactly once here.
        unsafe {
            libc::shmdt(self.ptr.cast());
        }
    }
}

/// Copies a strided server image into a tightly packed BGRA buffer.
fn pack(data: &[u8], width: u32, height: u32, stride: usize) -> Vec<u8> {
    let tight = width as usize * 4;
    let mut out = Vec::with_capacity(tight * height as usize);
    for row in 0..height as usize {
        let start = row * stride;
        let Some(line) = data.get(start..start + tight) else {
            break;
        };
        out.extend_from_slice(line);
    }
    out
}
