//! The Linux tray: a StatusNotifierItem on the session bus (through ksni), the freedesktop counterpart of the
//! Windows shell icon in `windows.rs`. The menu is the same one [`State::menu`](super::State::menu) builds and
//! clicks come back as `Update::Tray`, exactly as on Windows. Activating the icon raises the window with the
//! EWMH `_NET_ACTIVE_WINDOW` message, which is what the Windows binding's native restore does there.
//!
//! The service runs on its own thread (ksni's blocking API). Without a StatusNotifierWatcher on the bus the
//! spawn fails, [`Binding::new`] returns None and the runtime retries on its backoff, so the icon still
//! appears when a tray host starts after the app.

use super::{Action, State};
use crate::{branding::IconSet, net::Update};
use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{CheckmarkItem, MenuItem as TrayMenuItem, StandardItem};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::cell::RefCell;
use tokio::sync::mpsc::UnboundedSender;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ClientMessageData, ClientMessageEvent, ConnectionExt as _, EventMask, CLIENT_MESSAGE_EVENT,
};

pub(super) struct Binding {
    handle: Handle<Tray>,
}

impl Binding {
    pub(super) fn new(
        window: &gpui::Window,
        sender: UnboundedSender<Update>,
        state: State,
    ) -> Option<Self> {
        let tray = Tray {
            state,
            sender,
            window: x11_window_id(window),
            pixmap: RefCell::new(None),
        };
        let handle = tray.spawn().ok()?;
        Some(Self { handle })
    }

    pub(super) fn refresh(&self, state: State) {
        self.handle.update(|tray| tray.state = state);
    }

    /// The service ended on its own (the bus went away): the runtime drops the binding and attaches again.
    pub(super) fn is_closed(&self) -> bool {
        self.handle.is_closed()
    }
}

impl Drop for Binding {
    fn drop(&mut self) {
        self.handle.shutdown();
    }
}

/// The X11 window the tray raises, from the GPUI window's handle. None on Wayland, where the activation
/// message has no meaning and the host can only show the menu.
fn x11_window_id(window: &gpui::Window) -> Option<u32> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Xcb(handle) => Some(handle.window.get()),
        RawWindowHandle::Xlib(handle) => Some(handle.window as u32),
        _ => None,
    }
}

struct Tray {
    state: State,
    sender: UnboundedSender<Update>,
    window: Option<u32>,
    /// The icon pixmaps as last computed: decoding on every property read would repeat the same work.
    pixmap: RefCell<Option<((IconSet, super::Icon), Vec<ksni::Icon>)>>,
}

impl Tray {
    /// A menu entry was chosen. The state is rechecked here, as the Windows menu rechecks before sending: a
    /// disconnect or a server restriction can arrive while the menu is open.
    fn clicked(&mut self, action: Action) {
        if !self.state.allows(action) {
            return;
        }
        if action == Action::VoiceSettings {
            self.raise();
        }
        let _ = self.sender.send(Update::Tray(action));
    }

    /// Asks the window manager to show and focus the main window (`_NET_ACTIVE_WINDOW`, source: application).
    fn raise(&self) {
        let Some(window) = self.window else {
            return;
        };
        let Ok((connection, screen)) = x11rb::connect(None) else {
            return;
        };
        let Some(root) = connection.setup().roots.get(screen).map(|s| s.root) else {
            return;
        };
        let Ok(cookie) = connection.intern_atom(false, b"_NET_ACTIVE_WINDOW") else {
            return;
        };
        let Ok(reply) = cookie.reply() else {
            return;
        };
        let event = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window,
            type_: reply.atom,
            data: ClientMessageData::from([1, 0, 0, 0, 0]),
        };
        let _ = connection.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        );
        let _ = connection.flush();
    }

    fn pixmap(&self) -> Vec<ksni::Icon> {
        let key = (self.state.icons, self.state.icon());
        let mut cache = self.pixmap.borrow_mut();
        if let Some((cached, pixmap)) = cache.as_ref()
            && *cached == key
        {
            return pixmap.clone();
        }
        let pixmap: Vec<ksni::Icon> = [24, 32, 48]
            .into_iter()
            .filter_map(|size| {
                let (size, mut pixels) = crate::branding::tray_pixels(key.0, key.1, size)?;
                // The branding pixels are RGBA; the StatusNotifierItem pixmap is ARGB32.
                for pixel in pixels.chunks_exact_mut(4) {
                    pixel.rotate_right(1);
                }
                Some(ksni::Icon {
                    width: size as i32,
                    height: size as i32,
                    data: pixels,
                })
            })
            .collect();
        *cache = Some((key, pixmap.clone()));
        pixmap
    }
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "gravecord".to_string()
    }

    fn title(&self) -> String {
        "gravecord".to_string()
    }

    fn window_id(&self) -> i32 {
        self.window.map_or(0, |window| window as i32)
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.pixmap()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "gravecord".to_string(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.raise();
    }

    fn secondary_activate(&mut self, _x: i32, _y: i32) {
        self.raise();
    }

    fn menu(&self) -> Vec<TrayMenuItem<Self>> {
        self.state
            .menu()
            .into_iter()
            .map(|item| match item {
                None => TrayMenuItem::Separator,
                Some(item) => {
                    let label = item.label.to_string();
                    match item.action {
                        Some(action) if item.checked => {
                            TrayMenuItem::Checkmark(CheckmarkItem {
                                label,
                                enabled: item.enabled,
                                checked: true,
                                activate: Box::new(move |tray: &mut Self| tray.clicked(action)),
                                ..Default::default()
                            })
                        }
                        Some(action) => TrayMenuItem::Standard(StandardItem {
                            label,
                            enabled: item.enabled,
                            activate: Box::new(move |tray: &mut Self| tray.clicked(action)),
                            ..Default::default()
                        }),
                        None => TrayMenuItem::Standard(StandardItem {
                            label,
                            enabled: item.enabled,
                            activate: Box::new(|_| {}),
                            ..Default::default()
                        }),
                    }
                }
            })
            .collect()
    }
}
