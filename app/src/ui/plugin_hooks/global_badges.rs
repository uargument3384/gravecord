//! GlobalBadges (Equicord `src/equicordplugins/globalBadges`, GPL-3.0-or-later): the badges other client mods give
//! people (`<apiUrl>/users`, fetched while the plugin is on and every 30 minutes) lead a profile's badge row
//! (`BadgePosition.START`): each 20px picture round and at 90%, its tooltip the badge's text, and a right click its
//! menu: Copy Badge Name, Copy Badge Image Link. Vencord's and Equicord's own entries are left out, and each other
//! mod's behind its Show switch. The plugin card has "Join GlobalBadges Server". Not part of the pinned client.
//!
//! GAP: the badge directory entry a click opens in the original (the client mod's BadgeAPI fills Discord's badge
//! directory with its badges), the toolbox's "Refetch Global Badges", and the "Allow Host" notice (no content
//! security policy here). The Show switches are listed one by one, where the original edits them in one multi-select.

use super::super::Root;
use crate::plugins::State;
use dc_state::Id;
use serde_json::Value;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const ID: &str = "GlobalBadges";
pub(in crate::ui) const KEY: &str = "plugin-global-badges";
const INVITE_LINK: &str = "https://discord.gg/kwHCJPxp8t";
const REFRESH: Duration = Duration::from_secs(30 * 60);

/// `blockedMods`.
const BLOCKED: &[&str] = &["vencord", "equicord"];

const CONDITIONAL_MODS: &[(&str, &str)] = &[
    ("aero", "showAero"),
    ("velocity", "showVelocity"),
    ("badgevault", "showCustom"),
    ("nekocord", "showNekocord"),
    ("reviewdb", "showReviewDB"),
    ("aliucord", "showAliucord"),
    ("raincord", "showRaincord"),
    ("enmity", "showEnmity"),
    ("paicord", "showPaicord"),
    ("bunny", "showBunny"),
    ("goosemod", "showGooseMod"),
    ("replugged", "showReplugged"),
    ("betterdiscord", "showBetterDiscord"),
    ("vendroidenhanced", "showVendroidEnhanced"),
    ("revenge", "showRevenge"),
    ("record", "showReCord"),
];

#[derive(Clone, Debug)]
struct CachedConfig {
    api_url: Option<String>,
    shown_mods: [bool; 16],
}

impl CachedConfig {
    fn from_state(state: &State) -> Option<Arc<Self>> {
        if !state.master || !state.enabled(ID) {
            return None;
        }
        let base = state.value(ID, "apiUrl");
        let base = base.as_str().unwrap_or_default();
        let api_url = (!base.is_empty()).then(|| {
            if base.ends_with('/') {
                format!("{base}users")
            } else {
                format!("{base}/users")
            }
        });
        let mut shown_mods = [false; 16];
        for (slot, &(_, key)) in shown_mods.iter_mut().zip(CONDITIONAL_MODS) {
            *slot = state.value(ID, key) == Value::Bool(true);
        }
        Some(Arc::new(Self {
            api_url,
            shown_mods,
        }))
    }

    fn module_shown(&self, module: &str) -> bool {
        if module.is_empty() || BLOCKED.contains(&module) {
            return false;
        }
        for (idx, &(name, _)) in CONDITIONAL_MODS.iter().enumerate() {
            if module == name {
                return self.shown_mods[idx];
            }
        }
        true
    }
}

fn current_cfg() -> Option<Arc<CachedConfig>> {
    if crate::plugins::bypassed() {
        return None;
    }
    thread_local! {
        static CACHE: RefCell<Option<(u64, Option<Arc<CachedConfig>>)>> = const { RefCell::new(None) };
    }
    let rev = crate::plugins::revision();
    let cfg = CACHE.with(|cell| {
        let mut guard = cell.borrow_mut();
        if let Some((cached_rev, cfg)) = guard.as_ref()
            && *cached_rev == rev
        {
            return cfg.clone();
        }
        let next = crate::plugins::with(CachedConfig::from_state);
        *guard = Some((rev, next.clone()));
        next
    });
    if cfg.is_some() {
        crate::plugins::note(ID);
    }
    cfg
}

/// A badge as the list gives it. Its texts are shared: the list repeats the same few badges for many thousands of
/// users.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::ui) struct GlobalBadge {
    pub image: gpui::SharedString,
    pub tooltip: gpui::SharedString,
    pub module: gpui::SharedString,
}

/// Packed badge store: unique `(image, tooltip, module)` tuples live once in `palette`, and users are sorted for
/// binary search with flat palette indices (avoiding one heap `Vec` and 72-byte `GlobalBadge` copy per user entry).
#[derive(Default)]
struct Badges {
    palette: Vec<GlobalBadge>,
    users: Box<[Id]>,
    /// End offset into `entries` for each user in `users`.
    ends: Box<[u32]>,
    /// Indices into `palette`.
    entries: Box<[u32]>,
}

impl Badges {
    fn get(&self, user: Id) -> impl Iterator<Item = &GlobalBadge> {
        let range = match self.users.binary_search(&user) {
            Ok(index) => {
                let start = index.checked_sub(1).map_or(0, |before| self.ends[before]) as usize;
                start..self.ends[index] as usize
            }
            Err(_) => 0..0,
        };
        self.entries[range]
            .iter()
            .map(|&idx| &self.palette[idx as usize])
    }
}

thread_local! {
    /// The badge whose menu is open: its text and picture link.
    static MENU: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
    static BADGES: RefCell<Badges> = RefCell::new(Badges::default());
    static LAST: RefCell<Option<Instant>> = const { RefCell::new(None) };
}

#[cfg_attr(not(test), allow(dead_code))]
fn api_url(state: &State) -> Option<String> {
    if !state.is_on(ID) {
        return None;
    }
    let key = |name: &str| state.value(ID, name);
    let base = key("apiUrl").as_str().unwrap_or_default().to_owned();
    if base.is_empty() {
        return None;
    }
    Some(if base.ends_with('/') {
        format!("{base}users")
    } else {
        format!("{base}/users")
    })
}

/// Whether badges of `module` are shown: not Vencord's or Equicord's, and its switch on (`conditionalMods`; an
/// unknown mod always).
#[cfg_attr(not(test), allow(dead_code))]
fn shown(state: &State, module: &str) -> bool {
    if module.is_empty() || BLOCKED.contains(&module) {
        return false;
    }
    let flag = |name: &str| state.value(ID, name) == Value::Bool(true);
    match module {
        "aero" => flag("showAero"),
        "velocity" => flag("showVelocity"),
        "badgevault" => flag("showCustom"),
        "nekocord" => flag("showNekocord"),
        "reviewdb" => flag("showReviewDB"),
        "aliucord" => flag("showAliucord"),
        "raincord" => flag("showRaincord"),
        "enmity" => flag("showEnmity"),
        "paicord" => flag("showPaicord"),
        "bunny" => flag("showBunny"),
        "goosemod" => flag("showGooseMod"),
        "replugged" => flag("showReplugged"),
        "betterdiscord" => flag("showBetterDiscord"),
        "vendroidenhanced" => flag("showVendroidEnhanced"),
        "revenge" => flag("showRevenge"),
        "record" => flag("showReCord"),
        _ => true,
    }
}

fn parse(body: &Value) -> Badges {
    let Some(map) = body["users"].as_object() else {
        return Badges::default();
    };
    let mut texts: std::collections::HashSet<gpui::SharedString> = Default::default();
    let mut shared = |text: &str| -> gpui::SharedString {
        if let Some(known) = texts.get(text) {
            return known.clone();
        }
        let text = gpui::SharedString::from(text.to_owned());
        texts.insert(text.clone());
        text
    };
    let mut palette: Vec<GlobalBadge> = Vec::new();
    let mut palette_ids: HashMap<(&str, &str, &str), u32> = HashMap::new();
    let mut spans: Vec<(Id, u32, u32)> = Vec::with_capacity(map.len());
    let mut raw_entries: Vec<u32> = Vec::with_capacity(map.len());

    for (id, badges) in map {
        let (Ok(user_id), Some(list)) = (id.parse::<Id>(), badges.as_array()) else {
            continue;
        };
        let Ok(start) = u32::try_from(raw_entries.len()) else {
            break;
        };
        for badge in list {
            let Some(image_str) = badge["badge"].as_str() else {
                continue;
            };
            let tooltip_str = badge["tooltip"].as_str().unwrap_or_default();
            let module_str = badge["mod"].as_str().unwrap_or_default();
            let key = (image_str, tooltip_str, module_str);
            let idx = if let Some(&idx) = palette_ids.get(&key) {
                idx
            } else {
                let Ok(idx) = u32::try_from(palette.len()) else {
                    continue;
                };
                palette.push(GlobalBadge {
                    image: shared(image_str),
                    tooltip: shared(tooltip_str),
                    module: shared(module_str),
                });
                palette_ids.insert(key, idx);
                idx
            };
            raw_entries.push(idx);
        }
        let Ok(end) = u32::try_from(raw_entries.len()) else {
            raw_entries.truncate(start as usize);
            break;
        };
        spans.push((user_id, start, end));
    }

    spans.sort_unstable_by_key(|(id, _, _)| *id);
    spans.dedup_by_key(|(id, _, _)| *id);

    let total_entries: usize = spans.iter().map(|(_, s, e)| (e - s) as usize).sum();
    let mut users = Vec::with_capacity(spans.len());
    let mut ends = Vec::with_capacity(spans.len());
    let mut entries = Vec::with_capacity(total_entries);
    for (id, start, end) in spans {
        entries.extend_from_slice(&raw_entries[start as usize..end as usize]);
        users.push(id);
        ends.push(entries.len() as u32);
    }
    palette.shrink_to_fit();
    Badges {
        palette,
        users: users.into_boxed_slice(),
        ends: ends.into_boxed_slice(),
        entries: entries.into_boxed_slice(),
    }
}

/// The image cache key and URL of a badge's picture.
fn picture_source(badge: &GlobalBadge) -> (String, String) {
    (
        format!("global-badge:{}", badge.image),
        badge.image.to_string(),
    )
}

/// `getGlobalBadges`: the badges shown for `user` (none while the plugin is off).
pub(in crate::ui) fn global_badges(user: Id) -> Vec<GlobalBadge> {
    let Some(cfg) = current_cfg() else {
        return Vec::new();
    };
    BADGES.with(|badges| {
        badges
            .borrow()
            .get(user)
            .filter(|badge| cfg.module_shown(&badge.module))
            .cloned()
            .collect()
    })
}

impl Root {
    /// `start` and the 30 minute interval: the list is fetched while the plugin is on.
    pub(in crate::ui) fn global_badges_prepare(&mut self) {
        let Some(cfg) = current_cfg() else {
            LAST.with(|last| *last.borrow_mut() = None);
            return;
        };
        let Some(url) = cfg.api_url.clone() else {
            LAST.with(|last| *last.borrow_mut() = None);
            return;
        };
        let due = LAST.with(|last| last.borrow().is_none_or(|at| at.elapsed() >= REFRESH));
        if !due {
            return;
        }
        LAST.with(|last| *last.borrow_mut() = Some(Instant::now()));
        let _ = self.requests.send(crate::net::Request::FetchPublicJson {
            key: KEY.to_owned(),
            url,
        });
    }

    /// The list arrived. True when the key was ours. No picture is asked for here: the list names every badge of
    /// every user the mods know (thousands), and the original's `<img>` loads a badge's picture only once a profile
    /// shows it (`global_badge_elements`).
    pub(in crate::ui) fn global_badges_fetched(
        &mut self,
        key: &str,
        body: &Value,
        cx: &mut gpui::Context<Self>,
    ) -> bool {
        if key != KEY {
            return false;
        }
        if body.is_object() {
            let parsed = parse(body);
            BADGES.with(|badges| *badges.borrow_mut() = parsed);
            cx.notify();
        }
        true
    }

    /// `BadgeContextMenu` at the pointer.
    fn global_badge_menu(
        &mut self,
        at: gpui::Point<gpui::Pixels>,
        name: String,
        link: String,
        _window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        MENU.with(|menu| *menu.borrow_mut() = Some((name, link)));
        self.open_context_menu(super::super::context_menu::Target::PluginBadge, at, cx);
    }

    /// The menu's rows: Copy Badge Name (when it has a text), Copy Badge Image Link.
    pub(in crate::ui) fn global_badge_items(&self) -> Vec<super::super::context_menu::Entry> {
        use super::super::context_menu::{Act, Entry, Row};
        let Some((name, link)) = MENU.with(|menu| menu.borrow().clone()) else {
            return Vec::new();
        };
        let mut items = Vec::new();
        if !name.is_empty() {
            items.push(Entry::Row(
                Row::new(Act::PluginCopyBadgeName, "Copy Badge Name").icon("menu_copy_text"),
            ));
        }
        if !link.is_empty() {
            items.push(Entry::Row(
                Row::new(Act::PluginCopyBadgeLink, "Copy Badge Image Link")
                    .icon("menu_copy_message_link"),
            ));
        }
        items
    }

    /// `copyWithToast`.
    pub(in crate::ui) fn global_badge_copy(&mut self, link: bool, cx: &mut gpui::Context<Self>) {
        let Some((name, url)) = MENU.with(|menu| menu.borrow().clone()) else {
            return;
        };
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(if link {
            url
        } else {
            name
        }));
        self.show_success_toast("Copied to clipboard!".to_owned(), cx);
    }

    /// The plugin card's "Join GlobalBadges Server".
    pub(in crate::ui) fn global_badges_settings(
        &self,
        cx: &mut gpui::Context<Self>,
    ) -> gpui::AnyElement {
        use super::super::{color, icon};
        use gpui::{
            InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
            div, px,
        };
        div()
            .id("global-badges-join")
            .w_full()
            .h(px(50.))
            .rounded(px(8.))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(4.))
            .cursor_pointer()
            .border_1()
            .border_color(color("--control-secondary-border-default"))
            .bg(color("--control-secondary-background-default"))
            .text_color(color("--control-secondary-text-default"))
            .text_size(px(16.))
            .child("Join GlobalBadges Server")
            .child(icon(
                "link_external_small",
                16.,
                "--control-secondary-text-default",
            ))
            .on_click(cx.listener(|this, _, _, cx| {
                this.follow_link(INVITE_LINK, "Join GlobalBadges Server", cx)
            }))
            .into_any_element()
    }

    /// The badges before Discord's in a profile's row (`place` keeps each tooltip's key apart).
    pub(in crate::ui) fn global_badge_elements(
        &self,
        place: &'static str,
        user: Id,
        cx: &mut gpui::Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        use super::super::tooltip::{Side, Tip};
        use gpui::{InteractiveElement, IntoElement, ParentElement, Styled, div, img, px};
        global_badges(user)
            .into_iter()
            .enumerate()
            .map(|(index, badge)| {
                let (key, url) = picture_source(&badge);
                let picture = self.images.get(&key).cloned();
                if picture.is_none() {
                    self.want_image(key, url, cx);
                }
                let (name, link) = (badge.tooltip.to_string(), badge.image.to_string());
                let target = div()
                    .id(gpui::SharedString::from(format!(
                        "{place}-global-badge-{user}-{index}"
                    )))
                    .size(px(20.))
                    .rounded_full()
                    .overflow_hidden()
                    .children(picture.map(|picture| img(picture).size(px(20.)).rounded_full()))
                    .paint_scale(0.9, gpui::point(0.5, 0.5))
                    .on_mouse_up(
                        gpui::MouseButton::Right,
                        cx.listener(move |this, event: &gpui::MouseUpEvent, window, cx| {
                            cx.stop_propagation();
                            this.global_badge_menu(
                                event.position,
                                name.clone(),
                                link.clone(),
                                window,
                                cx,
                            );
                        }),
                    );
                self.with_tip(
                    format!("{place}-global-badge-tip-{user}-{index}"),
                    Tip::body(super::super::tooltip::Body::Text(badge.tooltip), Side::Top),
                    target,
                    cx,
                )
                .into_any_element()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    impl Badges {
        fn badges_of(&self, user: Id) -> Vec<GlobalBadge> {
            self.get(user).cloned().collect()
        }
    }

    #[test]
    fn badges_follow_the_switches_and_blocked_mods() {
        let parsed = parse(&json!({"users": {"5": [
            {"badge": "https://b/1.png", "tooltip": "One", "mod": "aero"},
            {"badge": "https://b/2.png", "tooltip": "Two", "mod": "vencord"},
            {"badge": "https://b/3.png", "tooltip": "Three", "mod": "other"}
        ]}}));
        assert_eq!(parsed.badges_of(5).len(), 3);
        let mut state = State::default();
        state.set_enabled(ID, true);
        assert!(shown(&state, "aero") && !shown(&state, "vencord") && shown(&state, "other"));
        state.set_value(ID, "showAero", &Value::Bool(false));
        assert!(!shown(&state, "aero"));
        assert_eq!(
            api_url(&state).as_deref(),
            Some("https://badges.equicord.org/users")
        );
    }

    #[test]
    fn users_with_the_same_badge_share_its_texts() {
        let badge = json!({"badge": "https://badges.example/a-long-badge-name.png", "tooltip": "A badge that many thousands of users share", "mod": "aero"});
        let parsed =
            parse(&json!({"users": {"9": [badge.clone()], "5": [badge.clone()], "6": [badge]}}));
        assert_eq!(parsed.palette.len(), 1);
        let (five, six, nine) = (
            &parsed.badges_of(5)[0],
            &parsed.badges_of(6)[0],
            &parsed.badges_of(9)[0],
        );
        assert_eq!(five, six);
        assert_eq!(five, nine);
        assert!(parsed.badges_of(7).is_empty());
        // Short texts are stored inline; long ones are one shared allocation.
        assert!(std::ptr::eq(five.image.as_ref(), six.image.as_ref()));
        assert!(std::ptr::eq(five.tooltip.as_ref(), six.tooltip.as_ref()));
    }

    #[test]
    fn a_drawn_badge_asks_for_its_own_picture_under_one_key() {
        let parsed = parse(&json!({"users": {"5": [
            {"badge": "https://b/1.png", "tooltip": "One", "mod": "aero"}
        ]}}));
        assert_eq!(
            picture_source(&parsed.badges_of(5)[0]),
            (
                "global-badge:https://b/1.png".to_owned(),
                "https://b/1.png".to_owned()
            )
        );
    }
}
