//! System-wide push to talk: the keybind recorded on Voice & Video keeps working while another window has the focus.
//!
//! On Windows a low-level keyboard and mouse hook (`SetWindowsHookExW`) reads what is pressed, the way the official
//! client's native input does, and reports when the whole keybind is down. On Linux an XInput2 raw-event listener
//! on the X server does the same under X11. Nothing is swallowed and nothing is logged.
//! [`matcher`] holds the platform independent part. Elsewhere [`start`] refuses and only in-window keybinds work.

pub mod idle;
pub mod matcher;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(all(not(windows), not(target_os = "linux")))]
mod unsupported;
#[cfg(windows)]
mod windows;

pub use matcher::{
    GAMEPAD_BUTTON, KEYBOARD_KEY, KEYBOARD_MODIFIER_KEY, MOUSE_BUTTON, Matcher, Part,
};
#[cfg(target_os = "linux")]
pub use linux::{Hook, MouseTap, raw_mouse_active, start, watch_mouse};
#[cfg(all(not(windows), not(target_os = "linux")))]
pub use unsupported::{Hook, MouseTap, raw_mouse_active, start, watch_mouse};
#[cfg(windows)]
pub use windows::{Hook, MouseTap, raw_mouse_active, start, watch_mouse};
