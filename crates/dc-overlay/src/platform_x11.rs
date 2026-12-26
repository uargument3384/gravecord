//! Linux (X11): the overlay window's placement and input shape, the foreground watcher, and the desktop check.
//!
//! The EWMH counterparts of the Windows module's extended styles:
//!
//! - `_NET_WM_WINDOW_TYPE_UTILITY` plus `_NET_WM_STATE_SKIP_TASKBAR`/`SKIP_PAGER`: no taskbar button.
//! - `_NET_WM_STATE_ABOVE`, and every placement also configures the window above its siblings.
//! - Click-through is the XFixes input shape: an empty region lets every click fall to the game, no region
//!   restores the window's own input. It clips input only, never what is drawn.
//! - The ICCCM input hint (`WM_HINTS.input`) stands in for `WS_EX_NOACTIVATE`: false while locked, so the
//!   window manager does not hand the window the focus when a zone takes a click.
//!
//! There is no X11 counterpart of `WDA_EXCLUDEFROMCAPTURE` (the overlay can appear in this app's own X11
//! screen share), and no event for foreground changes: the watcher polls `_NET_ACTIVE_WINDOW`, at the rate
//! the overlay re-checks the game's rectangle anyway. Exclusive fullscreen cannot be told apart from a
//! borderless window covering its monitor from outside; both are reported as borderless unless the window
//! carries `_NET_WM_STATE_FULLSCREEN`, which is what fullscreen games set.
//!
//! Nothing here reads input or another process's memory: only window positions, properties and the owning
//! process id.

use crate::decision::{Foreground, FullscreenType, Rect, Watch};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use x11rb::connection::Connection;
use x11rb::protocol::{randr, shape, xfixes, xproto};
use x11rb::rust_connection::RustConnection;

type Conn = RustConnection;

fn connect() -> Option<Conn> {
    x11rb::connect(None).ok().map(|(connection, _)| connection)
}

fn atom(connection: &Conn, name: &str) -> u32 {
    xproto::intern_atom(connection, false, name.as_bytes())
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.atom)
        .unwrap_or(0)
}

fn property32(connection: &Conn, window: u32, name: &str, kind: u32) -> Vec<u32> {
    let property = atom(connection, name);
    if property == 0 {
        return Vec::new();
    }
    xproto::get_property(connection, false, window, property, kind, 0, 64)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .and_then(|reply| reply.value32().map(|values| values.collect()))
        .unwrap_or_default()
}

fn pid_of(connection: &Conn, window: u32) -> u32 {
    property32(connection, window, "_NET_WM_PID", xproto::AtomEnum::CARDINAL.into())
        .first()
        .copied()
        .unwrap_or(0)
}

/// The name of the desktop this thread draws on. X11 has no per-thread desktops and no secure desktop to
/// stay off; the one desktop is the user's own, named as Windows names it.
pub fn desktop_name() -> Option<String> {
    Some("Default".to_string())
}

/// The client area of a window on screen, in device pixels: the window's own geometry (an X11 client
/// window is its client area) at its root position.
fn client_rect(connection: &Conn, window: u32) -> Option<Rect> {
    let geometry = xproto::get_geometry(connection, window).ok()?.reply().ok()?;
    let tree = xproto::query_tree(connection, window).ok()?.reply().ok()?;
    let origin = xproto::translate_coordinates(connection, window, tree.root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    Some(Rect {
        x: i32::from(origin.dst_x),
        y: i32::from(origin.dst_y),
        width: i32::from(geometry.width),
        height: i32::from(geometry.height),
    })
}

/// How a window is shown, from its EWMH state and how much of its monitor it covers.
fn fullscreen_type(connection: &Conn, window: u32, client: Rect) -> FullscreenType {
    let wm_state = property32(connection, window, "WM_STATE", atom(connection, "WM_STATE"));
    if wm_state.first() == Some(&3) {
        return FullscreenType::Minimized;
    }
    let state = property32(connection, window, "_NET_WM_STATE", xproto::AtomEnum::ATOM.into());
    let has = |name: &str| state.contains(&atom(connection, name));
    if has("_NET_WM_STATE_FULLSCREEN") {
        return FullscreenType::Fullscreen;
    }
    if covers_a_display(connection, client) {
        return FullscreenType::BorderlessFullscreen;
    }
    if has("_NET_WM_STATE_MAXIMIZED_HORZ") && has("_NET_WM_STATE_MAXIMIZED_VERT") {
        return FullscreenType::Maximized;
    }
    FullscreenType::Windowed
}

/// Whether `rect` is exactly one display's rectangle.
fn covers_a_display(connection: &Conn, rect: Rect) -> bool {
    let Some(root) = connection.setup().roots.first().map(|screen| screen.root) else {
        return false;
    };
    let Ok(resources) = randr::get_screen_resources_current(connection, root) else {
        return false;
    };
    let Ok(resources) = resources.reply() else {
        return false;
    };
    resources.crtcs.iter().any(|crtc| {
        randr::get_crtc_info(connection, *crtc, x11rb::CURRENT_TIME)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|info| {
                i32::from(info.x) == rect.x
                    && i32::from(info.y) == rect.y
                    && i32::from(info.width) == rect.width
                    && i32::from(info.height) == rect.height
            })
    })
}

fn describe(connection: &Conn, window: u32) -> Option<Foreground> {
    if window == 0 {
        return None;
    }
    let pid = pid_of(connection, window);
    if pid == 0 {
        return None;
    }
    let client = client_rect(connection, window)?;
    Some(Foreground {
        hwnd: window as isize,
        pid,
        client,
        fullscreen: fullscreen_type(connection, window, client),
        kind: crate::decision::window_kind(&window_class(connection, window), false),
        root: root_ancestor(connection, window) as isize,
    })
}

/// The WM_CLASS of a window (its class part), for [`crate::decision::window_kind`]. WM_CLASS is
/// "instance\0class\0"; X11 has no Alt+Tab query, so `alt_tab` is always false on this side.
fn window_class(connection: &Conn, window: u32) -> String {
    let property = atom(connection, "WM_CLASS");
    if property == 0 {
        return String::new();
    }
    let bytes = xproto::get_property(
        connection,
        false,
        window,
        property,
        u32::from(xproto::AtomEnum::STRING),
        0,
        64,
    )
    .ok()
    .and_then(|cookie| cookie.reply().ok())
    .map(|reply| reply.value.to_vec())
    .unwrap_or_default();
    let mut parts = bytes.split(|byte| *byte == 0);
    let _instance = parts.next();
    parts
        .next()
        .map(|class| String::from_utf8_lossy(class).into_owned())
        .unwrap_or_default()
}

/// The top-level ancestor of a window: the child of the screen root it belongs to. This is the X11
/// counterpart of `GetAncestor(hwnd, GA_ROOT)` on the Windows side, which the overlay uses to
/// recognise its own window.
fn root_ancestor(connection: &Conn, window: u32) -> u32 {
    let root = connection
        .setup()
        .roots
        .first()
        .map(|screen| screen.root)
        .unwrap_or(0);
    let mut current = window;
    for _ in 0..16 {
        let Some(tree) = xproto::query_tree(connection, current)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        else {
            break;
        };
        if tree.parent == root || tree.parent == 0 {
            break;
        }
        current = tree.parent;
    }
    current
}

fn foreground_on(connection: &Conn) -> Option<Foreground> {
    let root = connection.setup().roots.first()?.root;
    let active = property32(
        connection,
        root,
        "_NET_ACTIVE_WINDOW",
        xproto::AtomEnum::WINDOW.into(),
    );
    let window = active.first().copied().unwrap_or(0);
    if window != 0 {
        return describe(connection, window);
    }
    // No EWMH window manager: fall back to the keyboard focus.
    let focus = xproto::get_input_focus(connection).ok()?.reply().ok()?;
    describe(connection, focus.focus)
}

/// The foreground window now.
pub fn foreground() -> Option<Foreground> {
    foreground_on(&connect()?)
}

/// The running watcher. Dropping it stops the thread.
pub struct Watcher {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// Starts watching the foreground window on a thread of its own: `on_change` gets the new foreground (or
/// none) each time it or its state changes, and once at the start. X11 has no foreground event, so the
/// watcher polls `_NET_ACTIVE_WINDOW` and the foreground's own state; the overlay's rectangle check runs
/// at the same rate, so nothing it acts on is seen later than it would check anyway.
pub fn watch(
    on_change: impl Fn(Watch) + Send + Sync + 'static,
) -> Result<Watcher, &'static str> {
    let connection = connect().ok_or("Could not reach the X server")?;
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("dc-overlay-focus".into())
            .spawn(move || {
                let mut connection = connection;
                let last: Mutex<Option<Foreground>> = Mutex::new(None);
                loop {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    let now = foreground_on(&connection).or_else(|| {
                        // A dead connection is replaced once; a session without an X server simply
                        // reports no foreground from here on.
                        connection = connect()?;
                        foreground_on(&connection)
                    });
                    let changed = match last.lock() {
                        Ok(mut last) if *last != now => {
                            *last = now;
                            true
                        }
                        _ => false,
                    };
                    if changed {
                        // X11 has no move/size events: only foreground changes are reported; the
                        // overlay's own poll re-checks the game's rectangle meanwhile.
                        on_change(Watch::Front(now));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            })
            .map_err(|_| "Could not start the foreground watcher thread")?
    };
    Ok(Watcher {
        stop,
        thread: Some(thread),
    })
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// There are no extended style bits to compute on X11; [`style`] applies the EWMH properties directly.
pub fn overlay_styles(current: isize, _locked: bool, _limited: bool) -> isize {
    current
}

/// Gives the window the overlay's properties for the lock state: a utility window above the others, out of
/// the taskbar, and (while locked, or in Limited Interaction) asking the window manager not to focus it.
pub fn style(window: isize, locked: bool, limited: bool) {
    let window = window as u32;
    let Some(connection) = connect() else {
        return;
    };
    let Some(root) = connection.setup().roots.first().map(|screen| screen.root) else {
        return;
    };
    let utility = atom(&connection, "_NET_WM_WINDOW_TYPE_UTILITY");
    let type_atom = atom(&connection, "_NET_WM_WINDOW_TYPE");
    if utility != 0 && type_atom != 0 {
        let _ = xproto::change_property(
            &connection,
            xproto::PropMode::REPLACE,
            window,
            type_atom,
            xproto::AtomEnum::ATOM,
            32,
            1,
            &utility.to_ne_bytes(),
        );
    }
    for name in [
        "_NET_WM_STATE_ABOVE",
        "_NET_WM_STATE_SKIP_TASKBAR",
        "_NET_WM_STATE_SKIP_PAGER",
    ] {
        send_state(&connection, root, window, name, 1);
    }
    // The ICCCM input hint: false asks the window manager never to give this window the keyboard focus.
    if let Ok(cookie) = x11rb::properties::WmHints::get(&connection, window) {
        let mut hints = cookie.reply().ok().flatten().unwrap_or_default();
        hints.input = Some(!locked && !limited);
        let _ = hints.set(&connection, window);
    }
    let _ = connection.flush();
}

/// Sends one `_NET_WM_STATE` client message (action: 0 remove, 1 add, 2 toggle) to the root window.
fn send_state(connection: &Conn, root: u32, window: u32, name: &str, action: u32) {
    let message = atom(connection, "_NET_WM_STATE");
    let property = atom(connection, name);
    if message == 0 || property == 0 {
        return;
    }
    let event = xproto::ClientMessageEvent {
        response_type: xproto::CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window,
        type_: message,
        data: xproto::ClientMessageData::from([action, property, 0, 1, 0]),
    };
    let _ = xproto::send_event(
        connection,
        false,
        root,
        xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
        event,
    );
}

/// The window rectangle whose client area is `client`, for a window whose frame adds `frame` (left, top,
/// right, bottom) around its client area.
pub fn outer_rect(client: Rect, frame: (i32, i32, i32, i32)) -> Rect {
    Rect {
        x: client.x - frame.0,
        y: client.y - frame.1,
        width: client.width + frame.0 + frame.2,
        height: client.height + frame.1 + frame.3,
    }
}

/// The window to configure to move the client area, and what its frame adds: a reparenting window manager
/// frames the client with a parent window; an unframed window is configured directly.
fn frame_of(connection: &Conn, window: u32) -> Option<(u32, (i32, i32, i32, i32))> {
    let tree = xproto::query_tree(connection, window).ok()?.reply().ok()?;
    let client = client_rect(connection, window)?;
    if tree.parent == tree.root || tree.parent == 0 {
        return Some((window, (0, 0, 0, 0)));
    }
    let frame = xproto::get_geometry(connection, tree.parent).ok()?.reply().ok()?;
    let frame_origin = xproto::translate_coordinates(connection, tree.parent, tree.root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    let left = client.x - i32::from(frame_origin.dst_x);
    let top = client.y - i32::from(frame_origin.dst_y);
    Some((
        tree.parent,
        (
            left,
            top,
            i32::from(frame.width) - left - client.width,
            i32::from(frame.height) - top - client.height,
        ),
    ))
}

/// Shows the window with its client area over `rect` (the game's client area), above every other, without
/// activating it.
pub fn place(window: isize, rect: Rect) {
    let window = window as u32;
    let Some(connection) = connect() else {
        return;
    };
    let Some((target, frame)) = frame_of(&connection, window) else {
        return;
    };
    let outer = outer_rect(rect, frame);
    let values = xproto::ConfigureWindowAux::new()
        .x(outer.x)
        .y(outer.y)
        .width(outer.width as u32)
        .height(outer.height as u32)
        .stack_mode(xproto::StackMode::ABOVE);
    let _ = xproto::configure_window(&connection, target, &values);
    if let Ok(attributes) = xproto::get_window_attributes(&connection, window)
        && let Ok(attributes) = attributes.reply()
        && attributes.map_state != xproto::MapState::VIEWABLE
    {
        let _ = xproto::map_window(&connection, window);
    }
    let _ = connection.flush();
}

/// [`place`], then the window's client area read back: a window manager may move or resize it on the way,
/// so it is placed again, at most three times. Returns whether the client area covers `rect`.
pub fn place_checked(window: isize, rect: Rect) -> bool {
    for _ in 0..3 {
        place(window, rect);
        if client_rect_of(window) == Some(rect) {
            return true;
        }
    }
    client_rect_of(window) == Some(rect)
}

/// The client area of a window on screen, in device pixels.
pub fn client_rect_of(window: isize) -> Option<Rect> {
    client_rect(&connect()?, window as u32)
}

/// The window still exists (a game that quit leaves a stale handle).
pub fn window_alive(window: isize) -> bool {
    if window == 0 {
        return false;
    }
    let Some(connection) = connect() else {
        return false;
    };
    xproto::get_window_attributes(&connection, window as u32)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some()
}

/// What the window's frame adds around its client area now: nothing once [`style`] took the frame off.
pub fn frame_of_window(window: isize) -> (i32, i32, i32, i32) {
    let Some(connection) = connect() else {
        return (0, 0, 0, 0);
    };
    frame_of(&connection, window as u32)
        .map(|(_, frame)| frame)
        .unwrap_or((0, 0, 0, 0))
}

/// Whether another application's ordinary window lies over the middle of `target`'s client area: a
/// window above it in the stacking order, of another process, mapped, neither a dock nor a desktop
/// window, whose rectangle holds that point. The X11 counterpart of the Windows module's
/// `ChildWindowFromPointEx` probe at the same point; only top-level windows are walked, so a
/// covering child window is seen through its top-level parent.
pub fn covered(target: isize) -> bool {
    let target = target as u32;
    let Some(connection) = connect() else {
        return false;
    };
    let Some(client) = client_rect(&connection, target) else {
        return false;
    };
    let middle = (
        client.x + client.width / 2,
        client.y + client.height / 2,
    );
    let pid = pid_of(&connection, target);
    let root = connection
        .setup()
        .roots
        .first()
        .map(|screen| screen.root)
        .unwrap_or(0);
    let Some(tree) = xproto::query_tree(&connection, root)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
    else {
        return false;
    };
    // Children come bottom-to-top: walk from the topmost down to the target.
    for window in tree.children.iter().rev() {
        let window = *window;
        if window == target {
            return false;
        }
        if covers_point(&connection, window, pid, middle) {
            return true;
        }
    }
    false
}

/// Whether `window` lies over `middle` and counts as another application's window: mapped, of a
/// process other than `target_pid`, not a dock or desktop window.
fn covers_point(connection: &Conn, window: u32, target_pid: u32, middle: (i32, i32)) -> bool {
    let Some(attrs) = xproto::get_window_attributes(connection, window)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
    else {
        return false;
    };
    if attrs.map_state != xproto::MapState::VIEWABLE {
        return false;
    }
    if target_pid != 0 && pid_of(connection, window) == target_pid {
        return false;
    }
    let kinds = property32(
        connection,
        window,
        "_NET_WM_WINDOW_TYPE",
        xproto::AtomEnum::ATOM.into(),
    );
    let dock = atom(connection, "_NET_WM_WINDOW_TYPE_DOCK");
    let desktop = atom(connection, "_NET_WM_WINDOW_TYPE_DESKTOP");
    if (dock != 0 && kinds.contains(&dock)) || (desktop != 0 && kinds.contains(&desktop)) {
        return false;
    }
    let Some(geometry) = xproto::get_geometry(connection, window)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
    else {
        return false;
    };
    let root = connection
        .setup()
        .roots
        .first()
        .map(|screen| screen.root)
        .unwrap_or(0);
    let Some(origin) = xproto::translate_coordinates(connection, window, root, 0, 0)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
    else {
        return false;
    };
    let x = i32::from(origin.dst_x);
    let y = i32::from(origin.dst_y);
    middle.0 >= x
        && middle.0 < x + i32::from(geometry.width)
        && middle.1 >= y
        && middle.1 < y + i32::from(geometry.height)
}

/// Puts the window back on top of every other (the native module does it on each tick of its timer).
pub fn raise(window: isize) {
    let Some(connection) = connect() else {
        return;
    };
    let values = xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE);
    let _ = xproto::configure_window(&connection, window as u32, &values);
    let _ = connection.flush();
}

pub fn hide(window: isize) {
    let window = window as u32;
    let Some(connection) = connect() else {
        return;
    };
    let _ = xproto::unmap_window(&connection, window);
    let _ = connection.flush();
}

/// Whether the cursor is the user's to point with. X11 has no equivalent of
/// Windows' GetCursorInfo/GetClipCursor query for a hidden or pinned cursor,
/// so the cursor is treated as free and the click zones alone decide
/// click-through, as they did before the Windows check existed.
pub fn cursor_free() -> bool {
    true
}

/// The cursor in the window's client area with the area's size, both in device pixels.
pub fn cursor(window: isize) -> Option<((f32, f32), (f32, f32))> {
    let window = window as u32;
    let connection = connect()?;
    let pointer = xproto::query_pointer(&connection, window).ok()?.reply().ok()?;
    if !pointer.same_screen {
        return None;
    }
    let geometry = xproto::get_geometry(&connection, window).ok()?.reply().ok()?;
    Some((
        (f32::from(pointer.win_x), f32::from(pointer.win_y)),
        (f32::from(geometry.width), f32::from(geometry.height)),
    ))
}

/// There are no extended style bits to compute on X11; [`set_click_through`] sets the input shape directly.
pub fn click_through_styles(current: isize, _through: bool) -> isize {
    current
}

/// Turns click-through on or off for a locked window, through its XFixes input shape: an empty shape lets
/// every click fall through to the game; no shape gives the window its input back. The drawn picture is
/// never clipped by the input shape.
pub fn set_click_through(window: isize, through: bool) {
    let window = window as u32;
    let Some(connection) = connect() else {
        return;
    };
    if through {
        let Ok(region) = connection.generate_id() else {
            return;
        };
        if xfixes::create_region(&connection, region, &[])
            .ok()
            .and_then(|cookie| cookie.check().ok())
            .is_some()
        {
            let _ = xfixes::set_window_shape_region(
                &connection,
                window,
                shape::SK::INPUT,
                0,
                0,
                region,
            );
            let _ = xfixes::destroy_region(&connection, region);
        }
    } else {
        let _ = xfixes::set_window_shape_region(
            &connection,
            window,
            shape::SK::INPUT,
            0,
            0,
            x11rb::NONE,
        );
    }
    let _ = connection.flush();
}

/// Hands the keyboard to a window: the overlay when it unlocks, the game when it locks again.
pub fn focus(window: isize) {
    let window = window as u32;
    let Some(connection) = connect() else {
        return;
    };
    let Some(root) = connection.setup().roots.first().map(|screen| screen.root) else {
        return;
    };
    let values = xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE);
    let _ = xproto::configure_window(&connection, window, &values);
    let message = atom(&connection, "_NET_ACTIVE_WINDOW");
    if message != 0 {
        let event = xproto::ClientMessageEvent {
            response_type: xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window,
            type_: message,
            data: xproto::ClientMessageData::from([1, 0, 0, 0, 0]),
        };
        let _ = xproto::send_event(
            &connection,
            false,
            root,
            xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        );
    }
    let _ = connection.flush();
}
