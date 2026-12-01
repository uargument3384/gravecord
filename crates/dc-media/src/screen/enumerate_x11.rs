//! Finds displays and top-level windows with X11 calls: RandR for the displays, the EWMH client list
//! (`_NET_CLIENT_LIST`) for the windows, and `_NET_WM_ICON` for a window's icon. Nothing here captures
//! anything. The picker's filtering and naming rules are the shared ones in `sources.rs`.

use super::Source;
use super::sources::{DisplayInfo, WindowInfo, assemble};
use crate::convert::{PixelOrder, Raw, downscale_rgba};
use crate::{Error, Picture, Result};
use x11rb::connection::Connection;
use x11rb::protocol::{randr, xproto};
use x11rb::rust_connection::RustConnection;

type Conn = RustConnection;

pub(super) fn sources() -> Result<Vec<Source>> {
    let (connection, screen) = connect()?;
    let root = connection.setup().roots[screen].root;
    let atoms = Atoms::new(&connection);
    let (displays, rects) = displays(&connection, root)?;
    let windows = windows(&connection, root, &atoms, &rects);
    Ok(assemble(displays, windows, std::process::id(), |hwnd| {
        window_icon(&connection, &atoms, hwnd)
    }))
}

/// The process that owns a window (`_NET_WM_PID`), when the window says.
pub(super) fn window_pid(hwnd: u64) -> Option<u32> {
    let (connection, _) = x11rb::connect(None).ok()?;
    let atoms = Atoms::new(&connection);
    property32(&connection, hwnd as u32, atoms.pid, xproto::AtomEnum::CARDINAL.into())
        .and_then(|values| values.first().copied())
}

/// Size of what a share of this window sends: the window's own geometry, which is its client area.
pub(super) fn window_dimensions(hwnd: u64) -> Option<(u32, u32)> {
    let (connection, _) = x11rb::connect(None).ok()?;
    let geometry = xproto::get_geometry(&connection, hwnd as u32)
        .ok()?
        .reply()
        .ok()?;
    Some((u32::from(geometry.width), u32::from(geometry.height)))
}

fn connect() -> Result<(Conn, usize)> {
    x11rb::connect(None).map_err(|_| Error::unavailable("the X server could not be reached"))
}

/// A display rectangle in root coordinates, for a window's refresh rate.
struct Rect {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    refresh_hz: u32,
}

fn displays(connection: &Conn, root: u32) -> Result<(Vec<DisplayInfo>, Vec<Rect>)> {
    let resources = randr::get_screen_resources_current(connection, root)
        .map_err(|_| Error::unavailable("displays could not be enumerated"))?
        .reply()
        .map_err(|_| Error::unavailable("displays could not be enumerated"))?;
    let mut out = Vec::new();
    let mut rects = Vec::new();
    for crtc in &resources.crtcs {
        let Ok(cookie) = randr::get_crtc_info(connection, *crtc, x11rb::CURRENT_TIME) else {
            continue;
        };
        let Ok(info) = cookie.reply() else {
            continue;
        };
        if info.width == 0 || info.height == 0 {
            continue;
        }
        let name = info
            .outputs
            .first()
            .and_then(|output| randr::get_output_info(connection, *output, x11rb::CURRENT_TIME).ok())
            .and_then(|cookie| cookie.reply().ok())
            .map(|output| String::from_utf8_lossy(&output.name).into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| format!("Screen {}", out.len() + 1));
        let refresh_hz = resources
            .modes
            .iter()
            .find(|mode| mode.id == info.mode)
            .map(|mode| {
                let total = u64::from(mode.htotal) * u64::from(mode.vtotal);
                if total == 0 {
                    0
                } else {
                    (u64::from(mode.dot_clock) / total) as u32
                }
            })
            .unwrap_or(0);
        out.push(DisplayInfo {
            handle: u64::from(*crtc),
            name,
            width: u32::from(info.width),
            height: u32::from(info.height),
            refresh_hz,
        });
        rects.push(Rect {
            x: i32::from(info.x),
            y: i32::from(info.y),
            width: u32::from(info.width),
            height: u32::from(info.height),
            refresh_hz,
        });
    }
    Ok((out, rects))
}

fn windows(connection: &Conn, root: u32, atoms: &Atoms, rects: &[Rect]) -> Vec<WindowInfo> {
    // The EWMH client list names the application windows themselves; the root's children would be the
    // window manager's frames instead. Without a list, fall back to the children.
    let listed = property32(connection, root, atoms.client_list, xproto::AtomEnum::WINDOW.into());
    let ids: Vec<u32> = match listed {
        Some(ids) if !ids.is_empty() => ids,
        _ => xproto::query_tree(connection, root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|tree| tree.children)
            .unwrap_or_default(),
    };
    let mut out = Vec::new();
    for window in ids {
        let Ok(attributes) = xproto::get_window_attributes(connection, window) else {
            continue;
        };
        let Ok(attributes) = attributes.reply() else {
            continue;
        };
        if attributes.override_redirect {
            continue;
        }
        let Ok(geometry) = xproto::get_geometry(connection, window) else {
            continue;
        };
        let Ok(geometry) = geometry.reply() else {
            continue;
        };
        let title = window_title(connection, window, atoms);
        let types = property32(
            connection,
            window,
            atoms.window_type,
            xproto::AtomEnum::ATOM.into(),
        )
        .unwrap_or_default();
        let tool_window = types.iter().any(|kind| atoms.tool_types.contains(kind));
        let state = property32(connection, window, atoms.state, xproto::AtomEnum::ATOM.into())
            .unwrap_or_default();
        let wm_state = property32(connection, window, atoms.wm_state, atoms.wm_state)
            .and_then(|values| values.first().copied())
            .unwrap_or(1);
        let (origin_x, origin_y) = xproto::translate_coordinates(connection, window, root, 0, 0)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| (i32::from(reply.dst_x), i32::from(reply.dst_y)))
            .unwrap_or((0, 0));
        let (center_x, center_y) = (
            origin_x + i32::from(geometry.width) / 2,
            origin_y + i32::from(geometry.height) / 2,
        );
        let refresh_hz = rects
            .iter()
            .find(|rect| {
                center_x >= rect.x
                    && center_x < rect.x + rect.width as i32
                    && center_y >= rect.y
                    && center_y < rect.y + rect.height as i32
            })
            .map(|rect| rect.refresh_hz)
            .unwrap_or(0);
        out.push(WindowInfo {
            hwnd: u64::from(window),
            title,
            class: window_class(connection, window),
            pid: property32(connection, window, atoms.pid, xproto::AtomEnum::CARDINAL.into())
                .and_then(|values| values.first().copied())
                .unwrap_or(0),
            width: u32::from(geometry.width),
            height: u32::from(geometry.height),
            visible: attributes.map_state == xproto::MapState::VIEWABLE,
            minimized: wm_state == 3 || state.contains(&atoms.state_hidden),
            cloaked: false,
            tool_window,
            refresh_hz,
        });
    }
    out
}

fn window_title(connection: &Conn, window: u32, atoms: &Atoms) -> String {
    if let Some(bytes) = property(connection, window, atoms.net_wm_name, atoms.utf8_string) {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    property(
        connection,
        window,
        xproto::AtomEnum::WM_NAME.into(),
        xproto::AtomEnum::STRING.into(),
    )
    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    .unwrap_or_default()
}

fn window_class(connection: &Conn, window: u32) -> String {
    let Some(bytes) = property(
        connection,
        window,
        xproto::AtomEnum::WM_CLASS.into(),
        xproto::AtomEnum::STRING.into(),
    ) else {
        return String::new();
    };
    let parts: Vec<&[u8]> = bytes.split(|byte| *byte == 0).collect();
    let class = parts.get(1).filter(|part| !part.is_empty()).unwrap_or(&parts[0]);
    String::from_utf8_lossy(class).into_owned()
}

/// A window's icon from `_NET_WM_ICON`: the largest picture at most 64x64, else the smallest one cut down.
fn window_icon(connection: &Conn, atoms: &Atoms, hwnd: u64) -> Option<Picture> {
    let values = property32(
        connection,
        hwnd as u32,
        atoms.net_wm_icon,
        xproto::AtomEnum::CARDINAL.into(),
    )?;
    let mut groups: Vec<(u32, u32, &[u32])> = Vec::new();
    let mut at = 0;
    while at + 2 <= values.len() {
        let (width, height) = (values[at], values[at + 1]);
        let count = (width as usize).checked_mul(height as usize)?;
        let pixels = values.get(at + 2..at + 2 + count)?;
        groups.push((width, height, pixels));
        at += 2 + count;
    }
    let (width, height, pixels) = groups
        .iter()
        .filter(|(width, height, _)| *width <= 64 && *height <= 64)
        .max_by_key(|(width, height, _)| width * height)
        .or_else(|| groups.iter().min_by_key(|(width, height, _)| width * height))?;
    let mut rgba = Vec::with_capacity(pixels.len() * 4);
    for pixel in pixels.iter() {
        rgba.extend_from_slice(&[
            ((pixel >> 16) & 0xFF) as u8,
            ((pixel >> 8) & 0xFF) as u8,
            (pixel & 0xFF) as u8,
            ((pixel >> 24) & 0xFF) as u8,
        ]);
    }
    if *width <= 64 && *height <= 64 {
        return Picture::rgba(*width, *height, rgba);
    }
    downscale_rgba(
        Raw {
            width: *width as usize,
            height: *height as usize,
            stride: *width as usize * 4,
            order: PixelOrder::Rgba,
            data: &rgba,
        },
        64,
        64,
    )
    .ok()
}

/// One property's raw value bytes.
fn property(connection: &Conn, window: u32, atom: u32, kind: u32) -> Option<Vec<u8>> {
    let reply = xproto::get_property(
        connection,
        false,
        window,
        atom,
        kind,
        0,
        1 << 20,
    )
    .ok()?
    .reply()
    .ok()?;
    Some(reply.value)
}

/// One property's value as 32-bit words.
fn property32(connection: &Conn, window: u32, atom: u32, kind: u32) -> Option<Vec<u32>> {
    let reply = xproto::get_property(
        connection,
        false,
        window,
        atom,
        kind,
        0,
        1 << 20,
    )
    .ok()?
    .reply()
    .ok()?;
    reply.value32().map(|values| values.collect())
}

/// The atoms this module reads, interned once per enumeration.
struct Atoms {
    client_list: u32,
    net_wm_name: u32,
    utf8_string: u32,
    pid: u32,
    net_wm_icon: u32,
    window_type: u32,
    state: u32,
    state_hidden: u32,
    wm_state: u32,
    tool_types: Vec<u32>,
}

impl Atoms {
    fn new(connection: &Conn) -> Self {
        let intern = |name: &str| {
            xproto::intern_atom(connection, false, name.as_bytes())
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .map(|reply| reply.atom)
                .unwrap_or(0)
        };
        Self {
            client_list: intern("_NET_CLIENT_LIST"),
            net_wm_name: intern("_NET_WM_NAME"),
            utf8_string: intern("UTF8_STRING"),
            pid: intern("_NET_WM_PID"),
            net_wm_icon: intern("_NET_WM_ICON"),
            window_type: intern("_NET_WM_WINDOW_TYPE"),
            state: intern("_NET_WM_STATE"),
            state_hidden: intern("_NET_WM_STATE_HIDDEN"),
            wm_state: intern("WM_STATE"),
            tool_types: [
                "_NET_WM_WINDOW_TYPE_DESKTOP",
                "_NET_WM_WINDOW_TYPE_DOCK",
                "_NET_WM_WINDOW_TYPE_TOOLBAR",
                "_NET_WM_WINDOW_TYPE_UTILITY",
                "_NET_WM_WINDOW_TYPE_SPLASH",
                "_NET_WM_WINDOW_TYPE_NOTIFICATION",
            ]
            .iter()
            .map(|name| intern(name))
            .collect(),
        }
    }
}
