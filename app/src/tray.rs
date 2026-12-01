//! SystemTrayManager state (596339) and the Windows menu from desktop-core 1275.
use crate::{branding::IconSet, net::Update};
use tokio::sync::mpsc::UnboundedSender;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux::Binding;
#[cfg(windows)]
use windows::Binding;

/// Whether this platform has a tray icon. Without one the window is never hidden to it: closing the main window quits
/// and `--start-minimized` opens the window as usual.
pub const AVAILABLE: bool = cfg!(any(windows, target_os = "linux"));

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Voice {
    pub connected: bool,
    pub camera: bool,
    pub speaking: bool,
    pub self_mute: bool,
    pub server_mute: bool,
    pub suppressed: bool,
    pub self_deaf: bool,
    pub server_deaf: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    pub voice: Voice,
    pub unread: bool,
    pub icons: IconSet,
    pub close_to_tray: bool,
    /// The icon never changes from the plain one (the NoSystemBadge plugin's `setSystemTrayIcon(){}`).
    pub still_icon: bool,
}
impl Default for State {
    fn default() -> Self {
        Self {
            voice: Voice::default(),
            unread: false,
            icons: IconSet::default(),
            close_to_tray: true,
            still_icon: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Default,
    Unread,
    Connected,
    Speaking,
    Muted,
    Deafened,
}
impl Icon {
    pub fn file(self) -> &'static str {
        match self {
            Self::Default => "tray",
            Self::Unread => "tray-unread",
            Self::Connected => "tray-connected",
            Self::Speaking => "tray-speaking",
            Self::Muted => "tray-muted",
            Self::Deafened => "tray-deafened",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Action {
    Mute = 1,
    Deafen = 2,
    VoiceSettings = 3,
    Acknowledgements = 4,
    Quit = 5,
    CheckUpdates = 6,
    Camera = 7,
    Disconnect = 8,
}

#[derive(Debug, PartialEq, Eq)]
pub struct MenuItem {
    pub label: &'static str,
    pub action: Option<Action>,
    pub checked: bool,
    pub enabled: bool,
}
impl MenuItem {
    fn action(label: &'static str, action: Action) -> Self {
        Self {
            label,
            action: Some(action),
            checked: false,
            enabled: true,
        }
    }
    fn disabled(label: &'static str) -> Self {
        Self {
            label,
            action: None,
            checked: false,
            enabled: false,
        }
    }
}

impl State {
    pub fn icon(self) -> Icon {
        if self.still_icon {
            return Icon::Default;
        }
        let v = self.voice;
        if !v.connected {
            return if self.unread {
                Icon::Unread
            } else {
                Icon::Default
            };
        }
        if v.self_deaf || v.server_deaf {
            Icon::Deafened
        } else if v.self_mute || v.server_mute || v.suppressed {
            Icon::Muted
        } else if v.speaking {
            Icon::Speaking
        } else {
            Icon::Connected
        }
    }

    pub fn hide_on_close(self, available: bool) -> bool {
        self.close_to_tray && available
    }

    /// None is a separator (desktop-core 1275).
    pub fn menu(self) -> Vec<Option<MenuItem>> {
        let mut items = vec![Some(MenuItem::disabled("gravecord"))];
        let v = self.voice;
        if v.connected {
            let mut mute = MenuItem::action("Mute", Action::Mute);
            mute.checked = v.self_mute || v.server_mute || v.suppressed;
            if v.suppressed || v.server_mute {
                mute.label = if v.suppressed {
                    "Suppressed"
                } else {
                    "Server Muted"
                };
                mute.enabled = false;
            }
            let mut deaf = MenuItem::action("Deafen", Action::Deafen);
            deaf.checked = v.self_deaf || v.server_deaf;
            if v.server_deaf {
                deaf.label = "Server Deafened";
                deaf.enabled = false;
            }
            items.extend([
                None,
                Some(mute),
                Some(deaf),
                Some(MenuItem::action(
                    "Open Voice && Video Settings",
                    Action::VoiceSettings,
                )),
            ]);
        }
        items.extend([
            None,
            Some(MenuItem::action(
                "Check For Updates...",
                Action::CheckUpdates,
            )),
            Some(MenuItem::action(
                "Acknowledgements",
                Action::Acknowledgements,
            )),
            None,
            Some(MenuItem::action("Quit gravecord", Action::Quit)),
        ]);
        items
    }

    pub fn allows(self, action: Action) -> bool {
        if matches!(action, Action::Camera | Action::Disconnect) {
            return self.voice.connected;
        }
        self.menu()
            .into_iter()
            .flatten()
            .any(|item| item.enabled && item.action == Some(action))
    }
}

/// Wait before attaching again after the window could not be hooked.
#[cfg(any(windows, target_os = "linux"))]
const ATTACH_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

pub struct Runtime {
    capture: bool,
    state: State,
    observed: Option<State>,
    #[cfg(any(windows, target_os = "linux"))]
    binding: Option<Binding>,
    /// When a failed attach may be tried again; `attach` is called from render and must not retry every frame.
    #[cfg(any(windows, target_os = "linux"))]
    attach_after: Option<std::time::Instant>,
    #[cfg(any(windows, target_os = "linux"))]
    sender: UnboundedSender<Update>,
    /// Linux close-to-tray: the state and tray presence the window's should-close callback reads, mirrored from
    /// `state` and `binding` because the callback outlives any one render.
    #[cfg(target_os = "linux")]
    close_mirror: std::rc::Rc<std::cell::Cell<(State, bool)>>,
    #[cfg(target_os = "linux")]
    close_hooked: bool,
}
impl Runtime {
    pub fn new(sender: UnboundedSender<Update>) -> Self {
        #[cfg(not(any(windows, target_os = "linux")))]
        let _ = sender;
        Self {
            capture: crate::storage::is_capture_run(),
            state: State::default(),
            observed: None,
            #[cfg(any(windows, target_os = "linux"))]
            binding: None,
            #[cfg(any(windows, target_os = "linux"))]
            attach_after: None,
            #[cfg(any(windows, target_os = "linux"))]
            sender,
            #[cfg(target_os = "linux")]
            close_mirror: std::rc::Rc::new(std::cell::Cell::new((State::default(), false))),
            #[cfg(target_os = "linux")]
            close_hooked: false,
        }
    }
    pub fn attach(&mut self, window: &gpui::Window) {
        if self.capture {
            return;
        }
        #[cfg(any(windows, target_os = "linux"))]
        if self.binding.is_none()
            && self
                .attach_after
                .is_none_or(|after| std::time::Instant::now() >= after)
        {
            self.binding = Binding::new(window, self.sender.clone(), self.state);
            self.attach_after = self
                .binding
                .is_none()
                .then(|| std::time::Instant::now() + ATTACH_RETRY);
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        let _ = window;
        #[cfg(target_os = "linux")]
        self.close_mirror
            .set((self.state, self.binding.is_some()));
    }

    /// Linux: closing the main window minimizes it into the tray while the state says to hide on close, the
    /// counterpart of the Windows binding intercepting `WM_CLOSE` in its subclass. Registered once; the
    /// callback reads the mirrored state, so a settings change applies without re-registering.
    #[cfg(target_os = "linux")]
    pub fn hook_close(&mut self, window: &gpui::Window, cx: &gpui::App) {
        if self.close_hooked || self.capture {
            return;
        }
        self.close_hooked = true;
        let mirror = self.close_mirror.clone();
        window.on_window_should_close(cx, move |window, _cx| {
            let (state, present) = mirror.get();
            if state.hide_on_close(present) {
                window.minimize_window();
                false
            } else {
                true
            }
        });
    }
    #[cfg(not(target_os = "linux"))]
    pub fn hook_close(&mut self, _window: &gpui::Window, _cx: &gpui::App) {}

    #[cfg_attr(not(any(windows, target_os = "linux")), allow(clippy::needless_return))]
    pub fn refresh(&mut self, state: State) {
        self.state = state;
        if self.capture {
            if self.observed != Some(state) {
                tracing::info!(icon=?state.icon(), set=state.icons.name(), "tray state (capture no-op)");
                self.observed = Some(state);
            }
            return;
        }
        #[cfg(target_os = "linux")]
        {
            // A service that ended on its own (the session bus went away) is dropped here; `attach` retries
            // it on the backoff instead of refreshing a dead icon forever.
            if self.binding.as_ref().is_some_and(Binding::is_closed) {
                self.binding = None;
                self.attach_after = Some(std::time::Instant::now() + ATTACH_RETRY);
            }
            self.close_mirror.set((state, self.binding.is_some()));
        }
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(binding) = &self.binding {
            binding.refresh(state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn connected_voice_overrides_unread_with_deaf_mute_speaking_priority() {
        let mut state = State {
            unread: true,
            ..State::default()
        };
        assert_eq!(state.icon(), Icon::Unread);
        state.voice.connected = true;
        assert_eq!(state.icon(), Icon::Connected);
        state.voice.speaking = true;
        assert_eq!(state.icon(), Icon::Speaking);
        state.voice.suppressed = true;
        assert_eq!(state.icon(), Icon::Muted);
        state.voice.server_deaf = true;
        assert_eq!(state.icon(), Icon::Deafened);
        state.still_icon = true;
        assert_eq!(state.icon(), Icon::Default);
        state.still_icon = false;
        state.voice.connected = false;
        assert_eq!(state.icon(), Icon::Unread);
        state.unread = false;
        assert_eq!(state.icon(), Icon::Default);
    }
    #[test]
    fn update_check_is_enabled_in_idle_and_voice_menus() {
        for connected in [false, true] {
            let state = State {
                voice: Voice {
                    connected,
                    ..Voice::default()
                },
                ..State::default()
            };
            assert!(state.allows(Action::CheckUpdates));
            let items: Vec<_> = state.menu().into_iter().flatten().collect();
            let update = items
                .iter()
                .position(|item| item.action == Some(Action::CheckUpdates))
                .unwrap();
            assert_eq!(items[update].label, "Check For Updates...");
            assert_eq!(items[update + 1].action, Some(Action::Acknowledgements));
            assert_eq!(items.last().unwrap().action, Some(Action::Quit));
        }
    }

    #[test]
    fn server_voice_restrictions_disable_menu_actions_and_disconnect_removes_them() {
        let mut state = State::default();
        assert!(!state.allows(Action::Mute));
        assert!(!state.allows(Action::Camera));
        assert!(!state.allows(Action::Disconnect));
        state.voice.connected = true;
        assert!(state.allows(Action::Camera));
        assert!(state.allows(Action::Disconnect));
        assert!(state.allows(Action::Mute));
        assert!(state.allows(Action::Deafen));
        state.voice.server_mute = true;
        state.voice.server_deaf = true;
        assert!(!state.allows(Action::Mute));
        assert!(!state.allows(Action::Deafen));
        let items: Vec<_> = state.menu().into_iter().flatten().collect();
        assert!(
            items
                .iter()
                .any(|item| item.label == "Server Muted" && item.checked)
        );
        assert!(
            items
                .iter()
                .any(|item| item.label == "Server Deafened" && item.checked)
        );
        state.voice.suppressed = true;
        assert!(
            state
                .menu()
                .into_iter()
                .flatten()
                .any(|item| item.label == "Suppressed")
        );
        assert!(state.allows(Action::Quit));
        assert!(!state.hide_on_close(false));
        assert!(state.hide_on_close(true));
        state.close_to_tray = false;
        assert!(!state.hide_on_close(true));
    }
}
