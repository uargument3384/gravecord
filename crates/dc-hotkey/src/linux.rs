//! The X11 counterpart of the Windows hooks: one service thread selects XInput2 raw key and button events on
//! the root window and feeds every keybind's [`Matcher`], the way the official client's native input reads the
//! X server's raw device events.
//!
//! The events are only ever read. Nothing is grabbed and nothing is swallowed, so a keybind's keys keep reaching
//! the focused application exactly as before; hiding a mouse button from other apps is a Windows hook trick with
//! no equivalent here, so [`Hook::set_hide_mouse_button`] is a no-op. What the matchers keep is which keybind
//! keys are down; no key, code or text is logged or stored.
//!
//! XInput2 raw events exist only on X11: an XWayland server sees just its own X clients' input, so [`start`]
//! refuses under a Wayland session and the caller keeps its in-window keybinds, mirroring [`crate::idle`].

use crate::matcher::Matcher;
use crate::Part;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

/// `XIAllMasterDevices`: raw events from every master device.
const XI_ALL_MASTER_DEVICES: u16 = 1;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What the service thread hands to the keybinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Input {
    /// A key event (a Windows virtual key code), with the modifiers physically down when it happened.
    Key { code: u32, down: bool, modifiers: u16 },
    /// A mouse button event, by native button number.
    Button { code: u32, down: bool },
}

/// The modifier virtual keys whose physical state is sampled with each key event, in bit order. The same list
/// the Windows hook uses, so a stale modifier means the same thing on both.
const MODIFIER_VKS: [u32; 11] = [16, 17, 18, 91, 92, 160, 161, 162, 163, 164, 165];

fn modifier_bit(vk: u32) -> Option<u16> {
    MODIFIER_VKS
        .iter()
        .position(|&modifier| modifier == vk)
        .map(|at| 1 << at)
}

fn is_modifier_vk(vk: u32) -> bool {
    matches!(vk, 16..=18 | 91 | 92 | 160..=165)
}

/// One keybind: its matcher and what to tell when it goes down or up.
struct Entry {
    state: Mutex<State>,
    on_change: Box<dyn Fn(bool) + Send + Sync>,
}

struct State {
    matcher: Matcher,
    /// The hook was stopped: events still in flight are dropped, so nothing fires after `stop` returned.
    closed: bool,
}

impl Entry {
    fn new(shortcut: Vec<Part>, on_change: Box<dyn Fn(bool) + Send + Sync>) -> Self {
        Self {
            state: Mutex::new(State {
                matcher: Matcher::new(shortcut),
                closed: false,
            }),
            on_change,
        }
    }

    fn apply(&self, change: impl FnOnce(&mut Matcher) -> Option<bool>) {
        let changed = match self.state.lock() {
            Ok(mut state) if !state.closed => change(&mut state.matcher),
            _ => None,
        };
        if let Some(held) = changed {
            (self.on_change)(held);
        }
    }

    /// Forgets what was down and never fires again; `on_change(false)` follows when something was held.
    fn close(&self) {
        let changed = match self.state.lock() {
            Ok(mut state) => {
                let changed = state.matcher.release_all();
                state.closed = true;
                changed
            }
            Err(_) => None,
        };
        if let Some(held) = changed {
            (self.on_change)(held);
        }
    }

    /// Lets go of held modifiers that are no longer physically down (`modifiers` is the sampled mask), except
    /// the key of the event itself. A raw release can be lost when the X connection hiccups; without this a
    /// modifier would stay down in the matcher forever.
    fn prune_stale_modifiers(&self, current_vk: u32, modifiers: u16) {
        self.apply(|matcher| {
            if matcher.held_keys().is_empty() {
                return None;
            }
            let stale: Vec<u32> = matcher
                .held_keys()
                .iter()
                .copied()
                .filter(|&vk| {
                    vk != current_vk
                        && is_modifier_vk(vk)
                        && modifier_bit(vk).is_none_or(|bit| modifiers & bit == 0)
                })
                .collect();
            let mut changed = None;
            for vk in stale {
                if let Some(held) = matcher.force_up(vk) {
                    changed = Some(held);
                }
            }
            changed
        });
    }

    fn dispatch(&self, input: Input) {
        match input {
            Input::Key {
                code,
                down,
                modifiers,
            } => {
                self.prune_stale_modifiers(code, modifiers);
                self.apply(|matcher| matcher.key(code, down));
            }
            Input::Button { code, down } => {
                self.apply(|matcher| matcher.button(code, down));
            }
        }
    }
}

/// One global mouse listener registered by [`watch_mouse`].
struct MouseTapEntry {
    closed: AtomicBool,
    on_button: Box<dyn Fn(u32, bool) + Send + Sync>,
}

static ENTRIES: Mutex<Vec<Arc<Entry>>> = Mutex::new(Vec::new());
static MOUSE_TAPS: Mutex<Vec<Arc<MouseTapEntry>>> = Mutex::new(Vec::new());
static SERVICE: Mutex<Option<Service>> = Mutex::new(None);

/// The shared X11 service: one connection and one thread for every keybind and mouse tap in the process.
struct Service {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Service {
    /// Connects and arms the raw events before returning, so a caller learns at once when this session cannot
    /// have system-wide keybinds (no X server, a Wayland session, no XInput2).
    fn start() -> Result<Service, &'static str> {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return Err("System-wide keybinds need an X11 session");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (ready, ready_rx) = mpsc::sync_channel::<Result<(), &'static str>>(1);
        let thread = std::thread::Builder::new()
            .name("gravecord-hotkey-x11".to_string())
            .spawn({
                let stop = stop.clone();
                move || run(stop, ready)
            })
            .map_err(|_| "Could not start the keyboard hook thread")?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Service {
                stop,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err("The keyboard hook thread ended")
            }
        }
    }

    fn is_alive(&self) -> bool {
        !self.thread.as_ref().is_some_and(JoinHandle::is_finished)
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Takes the shared service, starting it when there is none — or when its thread died with the X connection,
/// in which case the keybinds registered so far simply get a fresh one.
fn ensure_service() -> Result<(), &'static str> {
    let mut service = lock(&SERVICE);
    if service.as_ref().is_some_and(Service::is_alive) {
        return Ok(());
    }
    if let Some(dead) = service.take() {
        dead.stop();
    }
    *service = Some(Service::start()?);
    Ok(())
}

/// Stops the shared service when the last keybind and mouse tap are gone.
fn stop_service_if_idle() {
    let mut service = lock(&SERVICE);
    let idle = lock(&ENTRIES).is_empty() && lock(&MOUSE_TAPS).is_empty();
    if idle && let Some(service) = service.take() {
        service.stop();
    }
}

/// The service thread: owns the X connection, drains raw events and feeds the keybinds.
fn run(stop: Arc<AtomicBool>, ready: mpsc::SyncSender<Result<(), &'static str>>) {
    let (connection, mapping) = match connect() {
        Ok(armed) => {
            let _ = ready.send(Ok(()));
            armed
        }
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    while !stop.load(Ordering::Acquire) {
        let mut batch = Vec::new();
        loop {
            match connection.poll_for_event() {
                Ok(Some(event)) => batch.push(event),
                Ok(None) => break,
                // The X connection is gone; the thread ends and the next `start` makes a fresh service.
                Err(_) => return,
            }
        }
        if batch.is_empty() {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        process(&connection, &mapping, batch);
    }
}

/// Connects to the X server, checks for XInput2 and selects the raw events on the root window.
fn connect() -> Result<(RustConnection, KeyMapping), &'static str> {
    let (connection, screen) =
        x11rb::connect(None).map_err(|_| "Could not connect to the X server")?;
    let root = connection
        .setup()
        .roots
        .get(screen)
        .map(|screen| screen.root)
        .ok_or("Could not connect to the X server")?;
    let version = connection
        .xinput_xi_query_version(2, 0)
        .map_err(|_| "The X server has no XInput2")?
        .reply()
        .map_err(|_| "The X server has no XInput2")?;
    if version.major_version < 2 {
        return Err("The X server has no XInput2");
    }
    let masks = [xinput::EventMask {
        deviceid: XI_ALL_MASTER_DEVICES,
        mask: vec![
            xinput::XIEventMask::RAW_KEY_PRESS
                | xinput::XIEventMask::RAW_KEY_RELEASE
                | xinput::XIEventMask::RAW_BUTTON_PRESS
                | xinput::XIEventMask::RAW_BUTTON_RELEASE,
        ],
    }];
    connection
        .xinput_xi_select_events(root, &masks)
        .map_err(|_| "The X server refused the raw input selection")?
        .check()
        .map_err(|_| "The X server refused the raw input selection")?;
    let mapping = KeyMapping::fetch(&connection)?;
    Ok((connection, mapping))
}

fn process(connection: &RustConnection, mapping: &KeyMapping, batch: Vec<Event>) {
    let mut at = 0;
    while at < batch.len() {
        match &batch[at] {
            Event::XinputRawKeyPress(event) => {
                dispatch_key(connection, mapping, event.detail, true);
            }
            Event::XinputRawKeyRelease(event) => {
                // Server auto-repeat reports a held key as a release and a press with the same timestamp;
                // the key never really went up, so the pair is dropped (the matcher would also just see the
                // press again, but push to talk must not flicker in between).
                let repeated = matches!(
                    batch.get(at + 1),
                    Some(Event::XinputRawKeyPress(next))
                        if next.detail == event.detail && next.time == event.time
                );
                if repeated {
                    at += 2;
                    continue;
                }
                dispatch_key(connection, mapping, event.detail, false);
            }
            Event::XinputRawButtonPress(event) => {
                if let Some(code) = native_button(event.detail) {
                    dispatch_button(code, true);
                }
            }
            Event::XinputRawButtonRelease(event) => {
                if let Some(code) = native_button(event.detail) {
                    dispatch_button(code, false);
                }
            }
            _ => {}
        }
        at += 1;
    }
}

fn dispatch_key(connection: &RustConnection, mapping: &KeyMapping, keycode: u32, down: bool) {
    let Some(code) = u8::try_from(keycode).ok().and_then(|keycode| mapping.vk(keycode)) else {
        return;
    };
    let input = Input::Key {
        code,
        down,
        modifiers: mapping.modifier_mask(connection),
    };
    for entry in lock(&ENTRIES).clone() {
        entry.dispatch(input);
    }
}

fn dispatch_button(code: u32, down: bool) {
    let input = Input::Button { code, down };
    for entry in lock(&ENTRIES).clone() {
        entry.dispatch(input);
    }
    for tap in lock(&MOUSE_TAPS).clone() {
        if !tap.closed.load(Ordering::Acquire) {
            (tap.on_button)(code, down);
        }
    }
}

/// The native button number of an X11 button, with the same numbering the Windows hook reports: the primary
/// (left) button is ignored, as the official recorder ignores it, and the others count as right 1, middle 2,
/// back 3, forward 4. X11 numbers its buttons left 1, middle 2, right 3, wheel 4–7, back 8, forward 9; the
/// wheel is not a button a keybind can hold, so it is ignored too.
fn native_button(x11_button: u32) -> Option<u32> {
    match x11_button {
        3 => Some(1),
        2 => Some(2),
        8 => Some(3),
        9 => Some(4),
        _ => None,
    }
}

/// The keyboard mapping as virtual key codes, read once when the service starts. A layout change mid-session
/// is not tracked (the Windows hook reads live state instead); restarting the app re-reads it.
struct KeyMapping {
    vk_by_keycode: [Option<u32>; 256],
}

impl KeyMapping {
    fn fetch(connection: &RustConnection) -> Result<Self, &'static str> {
        let setup = connection.setup();
        let first = setup.min_keycode;
        let count = (u16::from(setup.max_keycode) - u16::from(first) + 1).min(255) as u8;
        let reply = connection
            .get_keyboard_mapping(first, count)
            .map_err(|_| "Could not read the keyboard mapping")?
            .reply()
            .map_err(|_| "Could not read the keyboard mapping")?;
        let per = usize::from(reply.keysyms_per_keycode).max(1);
        let mut vk_by_keycode = [None; 256];
        for (index, keysyms) in reply.keysyms.chunks(per).enumerate() {
            // The first keysym that names a key wins: for a letter that is the unshifted symbol, which the
            // table maps to the same virtual key as its capital.
            vk_by_keycode[usize::from(first) + index] =
                keysyms.iter().copied().find_map(keysym_to_vk);
        }
        Ok(Self { vk_by_keycode })
    }

    fn vk(&self, keycode: u8) -> Option<u32> {
        self.vk_by_keycode[usize::from(keycode)]
    }

    /// Which of [`MODIFIER_VKS`] are physically down now, sampled from the server's key state.
    fn modifier_mask(&self, connection: &RustConnection) -> u16 {
        let Ok(cookie) = connection.query_keymap() else {
            return 0;
        };
        let Ok(reply) = cookie.reply() else {
            return 0;
        };
        let mut mask = 0u16;
        for (keycode, vk) in self.vk_by_keycode.iter().enumerate() {
            let Some(vk) = vk else { continue };
            let Some(bit) = modifier_bit(*vk) else {
                continue;
            };
            if reply.keys[keycode / 8] & (1 << (keycode % 8)) != 0 {
                mask |= bit;
            }
        }
        mask
    }
}

/// A keysym as the Windows virtual key code the keybind format stores. Letters and digits are their ASCII
/// codes, the function keys count from 112, and the modifiers use the left/right codes the matcher pairs up.
fn keysym_to_vk(keysym: u32) -> Option<u32> {
    Some(match keysym {
        // Letters and digits: the virtual key is the capital's ASCII code.
        0x61..=0x7A => keysym - 0x20,
        0x41..=0x5A | 0x30..=0x39 => keysym,
        // Punctuation, by the unshifted symbol.
        0x3B => 186, // ;
        0x3D => 187, // =
        0x2C => 188, // ,
        0x2D => 189, // -
        0x2E => 190, // .
        0x2F => 191, // /
        0x60 => 192, // `
        0x5B => 219, // [
        0x5C => 220, // backslash
        0x5D => 221, // ]
        0x27 => 222, // '
        0x20 => 32,  // space
        // Modifiers, left and right.
        0xFFE1 => 160, // Shift_L
        0xFFE2 => 161, // Shift_R
        0xFFE3 => 162, // Control_L
        0xFFE4 => 163, // Control_R
        0xFFE9 => 164, // Alt_L
        0xFFEA => 165, // Alt_R
        0xFFE7 => 164, // Meta_L, which most layouts put where Alt sits
        0xFFE8 => 165, // Meta_R
        0xFFEB => 91,  // Super_L
        0xFFEC => 92,  // Super_R
        0xFFE5 => 20,  // Caps_Lock
        0xFF7F => 144, // Num_Lock
        0xFF14 => 145, // Scroll_Lock
        // Editing and navigation.
        0xFF08 => 8,   // BackSpace
        0xFF09 => 9,   // Tab
        0xFF0D => 13,  // Return
        0xFF13 => 19,  // Pause
        0xFF1B => 27,  // Escape
        0xFF61 => 44,  // Print
        0xFF63 => 45,  // Insert
        0xFFFF => 46,  // Delete
        0xFF50 => 36,  // Home
        0xFF57 => 35,  // End
        0xFF55 => 33,  // Prior (Page Up)
        0xFF56 => 34,  // Next (Page Down)
        0xFF51 => 37,  // Left
        0xFF52 => 38,  // Up
        0xFF53 => 39,  // Right
        0xFF54 => 40,  // Down
        0xFF67 => 93,  // Menu
        // Function keys F1–F24.
        0xFFBE..=0xFFD5 => keysym - 0xFFBE + 112,
        // The numeric keypad.
        0xFFB0..=0xFFB9 => keysym - 0xFFB0 + 96,
        0xFFAA => 106, // KP_Multiply
        0xFFAB => 107, // KP_Add
        0xFFAD => 109, // KP_Subtract
        0xFFAE => 110, // KP_Decimal
        0xFFAF => 111, // KP_Divide
        0xFF8D => 13,  // KP_Enter
        _ => return None,
    })
}

/// A running keybind. Dropping it, or [`Hook::stop`], takes it off the service and lets go of push to talk.
pub struct Hook {
    entry: Arc<Entry>,
    stopped: bool,
}

/// Registers a keybind with the shared X11 service, starting it if it is the first. `on_change(true)` is
/// called when the whole keybind goes down and `on_change(false)` when it is no longer down, including when
/// the hook stops with it held.
pub fn start(
    shortcut: Vec<Part>,
    on_change: impl Fn(bool) + Send + Sync + 'static,
) -> Result<Hook, &'static str> {
    let entry = Arc::new(Entry::new(shortcut, Box::new(on_change)));
    ensure_service()?;
    lock(&ENTRIES).push(entry.clone());
    Ok(Hook {
        entry,
        stopped: false,
    })
}

impl Hook {
    /// The keybind changed on the settings page.
    pub fn set_shortcut(&self, shortcut: Vec<Part>) {
        self.entry.apply(|matcher| matcher.set_shortcut(shortcut));
    }

    /// No-op on X11: raw events cannot be kept from other clients, so a lone mouse button keybind stays
    /// visible to other apps whatever this is set to. Kept for parity with the Windows hook.
    pub fn set_hide_mouse_button(&self, _hide: bool) {}

    /// Removes the keybind and releases push to talk.
    pub fn stop(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        if std::mem::replace(&mut self.stopped, true) {
            return;
        }
        lock(&ENTRIES).retain(|entry| !Arc::ptr_eq(entry, &self.entry));
        stop_service_if_idle();
        // Whatever was down is forgotten, and a held push to talk ends.
        self.entry.close();
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        self.finish();
    }
}

/// An active listener for global raw mouse button transitions (`(native_button_code, down)`).
pub struct MouseTap {
    entry: Arc<MouseTapEntry>,
    stopped: bool,
}

/// Whether the raw mouse listener is live: the XInput2 service is running, so button transitions
/// (including the navigation buttons GPUI can miss) reach the taps `watch_mouse` registered. The
/// listener is passive — it never swallows a button — so unlike the Windows hook this only reports
/// liveness, which is all the recorder's `raw_handled` check asks.
pub fn raw_mouse_active() -> bool {
    lock(&SERVICE).is_some()
}

/// Starts listening for global mouse buttons, for recording a keybind while another window has the focus.
pub fn watch_mouse(
    on_button: impl Fn(u32, bool) + Send + Sync + 'static,
) -> Result<MouseTap, &'static str> {
    let entry = Arc::new(MouseTapEntry {
        closed: AtomicBool::new(false),
        on_button: Box::new(on_button),
    });
    ensure_service()?;
    lock(&MOUSE_TAPS).push(entry.clone());
    Ok(MouseTap {
        entry,
        stopped: false,
    })
}

impl MouseTap {
    pub fn stop(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        if std::mem::replace(&mut self.stopped, true) {
            return;
        }
        self.entry.closed.store(true, Ordering::Release);
        lock(&MOUSE_TAPS).retain(|tap| !Arc::ptr_eq(tap, &self.entry));
        stop_service_if_idle();
    }
}

impl Drop for MouseTap {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_buttons_take_the_native_numbers() {
        assert_eq!(native_button(3), Some(1), "right");
        assert_eq!(native_button(2), Some(2), "middle");
        assert_eq!(native_button(8), Some(3), "back");
        assert_eq!(native_button(9), Some(4), "forward");
        assert_eq!(native_button(1), None, "the primary button is ignored");
        assert_eq!(native_button(4), None, "wheel up is not a holdable button");
        assert_eq!(native_button(5), None, "wheel down is not a holdable button");
    }

    #[test]
    fn keysyms_take_the_virtual_key_codes() {
        assert_eq!(keysym_to_vk(0x61), Some(65), "a");
        assert_eq!(keysym_to_vk(0x41), Some(65), "A");
        assert_eq!(keysym_to_vk(0x39), Some(57), "9");
        assert_eq!(keysym_to_vk(0xFFE3), Some(162), "Control_L");
        assert_eq!(keysym_to_vk(0xFFE4), Some(163), "Control_R");
        assert_eq!(keysym_to_vk(0xFFE9), Some(164), "Alt_L");
        assert_eq!(keysym_to_vk(0xFFEB), Some(91), "Super_L");
        assert_eq!(keysym_to_vk(0xFFBE), Some(112), "F1");
        assert_eq!(keysym_to_vk(0xFFC9), Some(123), "F12");
        assert_eq!(keysym_to_vk(0xFF0D), Some(13), "Return");
        assert_eq!(keysym_to_vk(0x20), Some(32), "space");
        assert_eq!(keysym_to_vk(0xFFB5), Some(101), "KP_5");
        assert_eq!(keysym_to_vk(0x0), None, "NoSymbol");
    }
}
