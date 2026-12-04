//! The expression picker's GIFs tab, measured in `design/dom/pickers/gif-darker-cozy.json` (categories) and
//! `gif-trending-darker-cozy.json` (a result list). Data from module 497685: `GET /gifs/trending` gives the category
//! tiles, `GET /gifs/trending-gifs` and `GET /gifs/search?q=` the results (Klipy, `media_format=webm`). Picking a GIF
//! posts `POST /gifs/select {id, q}` and sends its page URL as the message, as recorded in `TRAFFIC/gif-send.json`.
//! gpui cannot play webm, so tiles show the provider's still/animated `gif_src` image.

use super::{Root, color, editor_style, icon};
use crate::editor::{Editor, EditorEvent};
use crate::net::Request;
use crate::parity::Parity;
use gpui::{
    AnyElement, Context, Entity, FontWeight, IntoElement, SharedString, Subscription, Window, div,
    prelude::*, px,
};
use serde_json::{Value, json};

const TRENDING_KEY: &str = "gifs:trending";
const TRENDING_GIFS_KEY: &str = "gifs:trending-gifs";
const SEARCH_PREFIX: &str = "gifs:search:";
/// The Favorites tile's picture when nothing is favourited yet (the capture's `categoryFadeBlurple` tile).
const FAVORITES_PICTURE: &str = "https://media.giphy.com/media/1TOSaJsWtnhe0/giphy.gif";
const GAP: f32 = 12.;
/// `GIF_PICKER_QUERY` asks for 50 results.
const SEARCH_LIMIT: u32 = 50;
/// `debounce(y, 250)` of module 497685: a search goes out once the typing has rested this long.
const SEARCH_DEBOUNCE_MS: u64 = 250;
/// How far beyond the list's view tiles ask for their pictures: one view above and below, as the masonry list keeps
/// a chunk of items mounted around what shows.
const LOAD_AHEAD: f32 = 1.;
/// Capture only: when the picker's view last changed, for the harness's `gif wait`.
#[cfg(feature = "capture")]
static VIEW_CHANGED: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum GifView {
    Categories,
    Favorites,
    Trending,
    Search(String),
    Collection(String),
}

pub(crate) struct Gifs {
    pub view: GifView,
    pub search: Entity<Editor>,
    /// "Search Favorites" in the Favorites header (module 649529 `renderHeaderContent`, shown while any are kept).
    pub favorites_search: Entity<Editor>,
    _events: Subscription,
    _favorites_events: Subscription,
    /// The scroll of the result list: only the tiles in or near its view ask for their pictures.
    pub results_scroll: gpui::ScrollHandle,
    /// Counts the search field's edits: a search goes out once the typing has rested (`debounce(y, 250)`).
    pub search_edits: u64,
    /// The last search whose answer arrived: its tiles stay while the next query is on its way
    /// (`GIF_PICKER_QUERY_SUCCESS` sets the items; `GIF_PICKER_QUERY` keeps them).
    pub shown_search: Option<String>,
    /// The pictures the panel drew in its last render (the view open now): kept in memory while the GIF tab is open
    /// (`memory_trim`).
    pub shown: std::cell::RefCell<std::collections::HashSet<String>>,
}

/// The filter of module 649529 for the Favorites view: the query lower-cased without `-`, `_` and spaces, found in
/// the favourite's address lower-cased without `-` and `_`.
pub(crate) fn favorites_matching(
    favorites: Vec<dc_proto::frecency::FavoriteGif>,
    query: &str,
) -> Vec<dc_proto::frecency::FavoriteGif> {
    if query.is_empty() {
        return favorites;
    }
    let wanted: String = query
        .to_lowercase()
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | ' '))
        .collect();
    favorites
        .into_iter()
        .filter(|favorite| {
            let url: String = favorite
                .url
                .to_lowercase()
                .chars()
                .filter(|c| !matches!(c, '-' | '_'))
                .collect();
            url.contains(&wanted)
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Gif {
    pub id: String,
    pub url: String,
    pub picture: String,
    pub width: f32,
    pub height: f32,
}

/// Target payload for the official GIF Favorite Star button (`439401` / `343552`).
/// `format`: `1` = `GIF_TYPE_IMAGE` (animated GIF/WebP), `2` = `GIF_TYPE_VIDEO` (GIFV embed).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FavoriteTarget {
    pub url: String,
    pub src: String,
    pub width: u32,
    pub height: u32,
    pub format: u32,
}

/// One result of `/gifs/search` or `/gifs/trending-gifs`.
pub(crate) fn gifs_of(body: &Value) -> Vec<Gif> {
    body.as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some(Gif {
                id: entry["id"].as_str()?.to_owned(),
                url: entry["url"].as_str()?.to_owned(),
                picture: entry["gif_src"]
                    .as_str()
                    .or_else(|| entry["src"].as_str())?
                    .to_owned(),
                width: entry["width"].as_f64().unwrap_or(1.) as f32,
                height: entry["height"].as_f64().unwrap_or(1.) as f32,
            })
        })
        .collect()
}

/// A query string value, percent-encoded byte by byte outside the unreserved set.
pub(super) fn encode_query(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            b' ' => "+".to_owned(),
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// Rewrites Tenor/Giphy full-resolution media URLs to compact preview assets so picker tiles load fast.
pub(crate) fn preview_gif_url(src: &str) -> String {
    let (base, suffix) = match src.find(['?', '#']) {
        Some(index) => (&src[..index], &src[index..]),
        None => (src, ""),
    };
    // A favourite saved from a chat GIFV names Discord's media proxy (`images-ext-N.discordapp.net/external/<sig>/
    // https/media.tenor.com/...mp4`). The proxy's signature covers the address, so the preview is asked of the
    // provider itself; the proxy's own query (its size) belongs to the proxy and is dropped.
    if let Some((_, rest)) = base.split_once(".discordapp.net/external/")
        && let Some((_, target)) = rest.split_once("/https/")
        && (target.starts_with("media.tenor.com/")
            || target.starts_with("c.tenor.com/")
            || target.starts_with("media1.tenor.com/")
            || target.contains(".giphy.com/media/"))
    {
        let direct = format!("https://{target}");
        let preview = preview_gif_url(&direct);
        if preview != direct {
            return preview;
        }
    }
    if (base.contains("//media.tenor.com/")
        || base.contains("//c.tenor.com/")
        || base.contains("//media1.tenor.com/"))
        && let Some((dir, file)) = base.rsplit_once('/')
        && let Some((prefix, id_seg)) = dir.rsplit_once('/')
        && id_seg.len() > 5
        && matches!(&id_seg[id_seg.len() - 5..], "AAAAC" | "AAAPo" | "AAAPs")
    {
        let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
        if !stem.is_empty() {
            return format!(
                "{prefix}/{}AAAAM/{stem}.gif{suffix}",
                &id_seg[..id_seg.len() - 5]
            );
        }
    }
    if base.contains(".giphy.com/media/") {
        for tail in ["/giphy.gif", "/giphy.mp4", "/giphy.webp"] {
            if let Some(prefix) = base.strip_suffix(tail) {
                return format!("{prefix}/200w.gif{suffix}");
            }
        }
    }
    src.to_owned()
}

/// Whether a tile's picture address names an MP4 (a GIFV favourite whose source has no GIF preview, such as a
/// Discord media proxy address). Its image is only the first frame, so the tile plays the clip over it.
pub(crate) fn is_mp4_picture(url: &str) -> bool {
    url.split(['?', '#'])
        .next()
        .is_some_and(|path| path.to_ascii_lowercase().ends_with(".mp4"))
}

fn runtime_gif_url(src: &str) -> String {
    if super::start_cache::enabled() {
        preview_gif_url(src)
    } else {
        src.to_owned()
    }
}

/// Two 230px columns: each GIF goes under the shorter one, scaled to the column width, 12px apart.
/// Module 884037 `render`: the line in place of an empty list, by view. Favorites with nothing matching the search
/// read `ZH4o6l`; a search answered with nothing reads `5dX4UM`; Trending, or a search still on its way, shows none.
pub(crate) fn no_results_key(
    empty: bool,
    view: Option<&GifView>,
    answered: impl Fn(&str) -> bool,
) -> Option<&'static str> {
    if !empty {
        return None;
    }
    match view? {
        GifView::Favorites => Some("ZH4o6l"),
        GifView::Search(query) if answered(query) => Some("5dX4UM"),
        _ => None,
    }
}

/// The tiles to ask for this frame, given each tile's place when its picture is missing (`None`: it has it): those in
/// or within `LOAD_AHEAD` views of the list's view, the ones in view first, then by distance from it.
fn request_order(tiles: &[Option<(f32, f32)>], scroll_top: f32, view: f32) -> Vec<usize> {
    // Before the list's first frame its view is not measured: as `tile_near_view`, a panel's height.
    let view = if view > 0. { view } else { 400. };
    let distance = |top: f32, height: f32| {
        if top + height < scroll_top {
            scroll_top - (top + height)
        } else if top > scroll_top + view {
            top - (scroll_top + view)
        } else {
            0.
        }
    };
    let mut near: Vec<(usize, f32)> = tiles
        .iter()
        .enumerate()
        .filter_map(|(index, tile)| {
            let (top, height) = (*tile)?;
            tile_near_view(top, height, scroll_top, view).then(|| (index, distance(top, height)))
        })
        .collect();
    // A stable sort: tiles as far from the view keep the list's order.
    near.sort_by(|a, b| a.1.total_cmp(&b.1));
    near.into_iter().map(|(index, _)| index).collect()
}

/// Whether a tile `top`..`top + height` of the list is in its view or within `LOAD_AHEAD` views of it, with the list
/// scrolled to `scroll_top` and `view` tall (before the first frame, when the view is not known yet, 400).
pub(crate) fn tile_near_view(top: f32, height: f32, scroll_top: f32, view: f32) -> bool {
    let view = if view > 0. { view } else { 400. };
    top + height >= scroll_top - LOAD_AHEAD * view && top <= scroll_top + (1. + LOAD_AHEAD) * view
}

pub(crate) fn masonry(gifs: &[Gif], count: usize, width: f32) -> Vec<(usize, f32, f32)> {
    let mut columns = vec![0f32; count];
    gifs.iter()
        .map(|gif| {
            let column = (0..count)
                .min_by(|&a, &b| columns[a].total_cmp(&columns[b]))
                .unwrap_or(0);
            let height = width * gif.height / gif.width.max(1.);
            let top = columns[column];
            columns[column] += height + GAP;
            (column, top, height)
        })
        .collect()
}

impl Root {
    pub(super) fn ensure_gifs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(gifs) = self.gifs.as_mut() {
            gifs.view = GifView::Categories;
            gifs.search_edits += 1;
            gifs.shown_search = None;
            gifs.results_scroll = gpui::ScrollHandle::new();
            gifs.search.update(cx, |editor, _| editor.set_text(""));
            gifs.favorites_search
                .update(cx, |editor, _| editor.set_text(""));
        }
        if self.gifs.is_none() {
            let search = cx.new(|cx| {
                let mut editor = Editor::new(editor_style(), cx);
                // `GIF_PICKER_QUERY` follows every change of the field, deleting included: a shortened query searches
                // again, and an emptied one returns to the front page.
                editor.set_reports_all_edits(true);
                // Not in the pinned client: GifProviderSwitcher's provider (`plugin_hooks/gif_provider_switcher.rs`).
                editor.set_placeholder(
                    super::plugin_hooks::gif_provider_placeholder()
                        .unwrap_or_else(|| "Search Klipy".to_owned()),
                );
                editor
            });
            let events = cx.subscribe(&search, |this, editor, event: &EditorEvent, cx| {
                match event {
                    EditorEvent::Edited => {
                        let query = editor.read(cx).text().trim().to_owned();
                        if query.is_empty() {
                            this.show_gif_view(GifView::Categories, cx);
                        } else {
                            this.type_gif_search(query, cx);
                        }
                    }
                    EditorEvent::Submit(text) => {
                        editor.update(cx, |editor, _| editor.set_text(text));
                    }
                    EditorEvent::Cancel => this.picker = None,
                }
                cx.notify();
            });
            let favorites_search = cx.new(|cx| {
                let mut editor = Editor::new(editor_style(), cx);
                editor.set_placeholder("Search Favorites".to_owned());
                editor
            });
            let favorites_events = cx.subscribe(
                &favorites_search,
                |this, editor, event: &EditorEvent, cx| {
                    match event {
                        EditorEvent::Submit(text) => {
                            editor.update(cx, |editor, _| editor.set_text(text));
                        }
                        // `backToFrontPage`: Escape leaves a result view for the front page.
                        EditorEvent::Cancel => this.show_gif_view(GifView::Categories, cx),
                        EditorEvent::Edited => {}
                    }
                    cx.notify();
                },
            );
            self.gifs = Some(Gifs {
                view: GifView::Categories,
                search,
                favorites_search,
                _events: events,
                _favorites_events: favorites_events,
                results_scroll: gpui::ScrollHandle::new(),
                search_edits: 0,
                shown_search: None,
                shown: Default::default(),
            });
        }
        if !self.fetched.contains_key(TRENDING_KEY) {
            self.gif_fetch(
                TRENDING_KEY.to_owned(),
                "/gifs/trending?locale=en-US&media_format=webm".to_owned(),
                crate::plugins::gif_provider::Ask::Categories,
            );
        }
        self.request_image(
            "gif:favorites".to_owned(),
            runtime_gif_url(FAVORITES_PICTURE),
        );
        if let Some(favorite) = self.favorite_gif_list().last() {
            self.request_image(
                format!("gif:{}", favorite.url),
                runtime_gif_url(&favorite.src),
            );
        }
        // Not in the pinned client: BetterGifPicker (Vencord `src/plugins/betterGifPicker`) opens the picker on
        // Favorites (`state={resultType:"Favorites"}`) instead of the front page.
        if crate::plugin_on!("BetterGifPicker")
            && self
                .gifs
                .as_ref()
                .is_some_and(|gifs| gifs.view == GifView::Categories)
        {
            self.show_gif_view(GifView::Favorites, cx);
        }
        if let Some(gifs) = self.gifs.as_ref() {
            window.focus(&gpui::Focusable::focus_handle(gifs.search.read(cx), cx), cx);
        }
    }

    /// The favourite GIFs: this session's list once it changed, else the account's settings as fetched.
    pub(super) fn favorite_gif_list(&self) -> Vec<dc_proto::frecency::FavoriteGif> {
        if let Some(list) = self.favorite_gifs.as_ref() {
            return list.clone();
        }
        self.fetched
            .get(super::actions::FRECENCY_KEY)
            .and_then(|body| body["settings"].as_str())
            .map(dc_proto::frecency::favorite_gifs)
            .unwrap_or_default()
    }

    #[cfg(feature = "capture")]
    pub(crate) fn seed_gif_favorite(
        &mut self,
        url: &str,
        width: u32,
        height: u32,
        cx: &mut Context<Self>,
    ) {
        self.seed_gif_favorite_as(url, url, 1, (width, height), true, cx);
    }

    /// A favourite as the account would store it: the page or file `url` it is keyed by, the `src` drawn, and the
    /// format (1 picture, 2 video), `size` its width and height. Memory only.
    #[cfg(feature = "capture")]
    pub(crate) fn seed_gif_favorite_as(
        &mut self,
        url: &str,
        src: &str,
        format: u32,
        (width, height): (u32, u32),
        request: bool,
        cx: &mut Context<Self>,
    ) {
        let list = self.favorite_gifs.get_or_insert_with(Vec::new);
        list.push(dc_proto::frecency::FavoriteGif {
            url: url.to_owned(),
            src: src.to_owned(),
            format,
            width,
            height,
            order: list.len() as u32,
        });
        // `request` false: the list changed the way the account's settings arriving would, with nothing asked.
        if request {
            self.request_image(format!("gif:{url}"), runtime_gif_url(src));
        }
        cx.notify();
    }

    /// Each frame: when the favourites list differs from the one last seen (the account's settings arrived after
    /// the picker opened, another device changed them, the cache's list was replaced), the pictures it needs are
    /// asked for. Before, they were asked only when the Favorites view opened, so a list that arrived later stayed
    /// blank until something else requested them.
    pub(super) fn prepare_gif_favorites(&mut self) {
        if self.gifs.is_none() {
            return;
        }
        let list = self.favorite_gif_list();
        let stamp: Vec<(String, String)> = list
            .iter()
            .map(|favorite| (favorite.url.clone(), favorite.src.clone()))
            .collect();
        if !super::changed(&mut self.prepared.gif_favorites, stamp) {
            return;
        }
        for favorite in &list {
            self.request_image(
                format!("gif:{}", favorite.url),
                runtime_gif_url(&favorite.src),
            );
        }
    }

    /// Whether the account's frecency settings (favourite GIFs and stickers) have arrived. Their writers send a
    /// whole list that replaces the account's, so a list built before the fetch answered (or after it failed)
    /// would erase every favourite the account holds.
    pub(super) fn frecency_arrived(&self) -> bool {
        self.fetched
            .get(super::actions::FRECENCY_KEY)
            .is_some_and(|body| body["settings"].is_string())
    }

    /// The Favorites view's tiles: the favourites that match "Search Favorites".
    fn favorites_shown(&self, cx: &gpui::App) -> Vec<Gif> {
        let query = self
            .gifs
            .as_ref()
            .map(|gifs| gifs.favorites_search.read(cx).text().to_owned())
            .unwrap_or_default();
        let kept: std::collections::HashSet<String> =
            favorites_matching(self.favorite_gif_list(), &query)
                .into_iter()
                .map(|favorite| favorite.url)
                .collect();
        self.favorites_as_gifs()
            .into_iter()
            .filter(|gif| kept.contains(&gif.url))
            .collect()
    }

    fn favorites_as_gifs(&self) -> Vec<Gif> {
        self.favorite_gif_list()
            .into_iter()
            .rev()
            .map(|favorite| Gif {
                id: favorite.url.clone(),
                url: favorite.url,
                picture: favorite.src,
                width: favorite.width.max(1) as f32,
                height: favorite.height.max(1) as f32,
            })
            .collect()
    }

    /// Whether `url` is currently in the account's favorite GIFs (`439401` / `497685`).
    pub(super) fn is_favorite_gif(&self, url: &str) -> bool {
        self.favorite_gif_list().iter().any(|item| item.url == url)
    }

    /// Toggles a chat/lightbox GIF or GIFV in the account's favorite GIFs (`439401` / `497685`),
    /// persisting through `PATCH /users/@me/settings-proto/2`.
    pub(super) fn toggle_favorite_gif_target(
        &mut self,
        target: &FavoriteTarget,
        cx: &mut Context<Self>,
    ) {
        if self.favorite_gifs.is_none() && !self.frecency_arrived() {
            return;
        }
        let favorite = dc_proto::frecency::FavoriteGif {
            url: target.url.clone(),
            format: target.format,
            src: target.src.clone(),
            width: target.width.max(1),
            height: target.height.max(1),
            order: 0,
        };
        let list = dc_proto::frecency::toggle_favorite_gif(self.favorite_gif_list(), favorite);
        if !crate::storage::settings_writes_blocked() {
            let hide_tooltip = self
                .fetched
                .get(super::actions::FRECENCY_KEY)
                .and_then(|body| body["settings"].as_str())
                .is_some_and(dc_proto::frecency::favorite_gifs_hide_tooltip);
            let patch = dc_proto::frecency::favorite_gifs_patch(&list, hide_tooltip);
            let _ = self.requests.send(Request::Rest {
                key: None,
                method: reqwest::Method::PATCH,
                route: "/users/@me/settings-proto/2".to_owned(),
                body: Some(json!({"settings": patch})),
            });
        }
        self.favorite_gifs = Some(list);
        cx.notify();
    }

    /// Official chat/media GIF Favorite Star overlay button (module 439401 `GifFavoriteButton`,
    /// module 343552, CSS `gifFavoriteButton_cT9zhv` / `gifFavoriteButton_YUQhib`).
    pub(super) fn gif_favorite_button(
        &self,
        id: String,
        media_group: SharedString,
        target: FavoriteTarget,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let favorite = self.is_favorite_gif(&target.url);
        let tip_text = if favorite {
            dc_intl::t!("5/NS74")
        } else {
            dc_intl::t!("nIH0v8")
        };
        let button_group = SharedString::from(format!("{id}-btn"));
        let tip_key = format!("{id}-tip");
        let button = div()
            .id(SharedString::from(id))
            .parity("gif-favorite-button")
            .group(button_group.clone())
            .p(px(6.))
            .rounded(px(5.))
            .bg(color("--background-base-low"))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .opacity(0.)
            .group_hover(media_group, |style| style.opacity(1.))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_favorite_gif_target(&target, cx);
                cx.stop_propagation();
            }))
            .child(
                icon(
                    if favorite {
                        "gif_favorite_filled"
                    } else {
                        "gif_favorite"
                    },
                    20.,
                    if favorite {
                        "--yellow-300"
                    } else {
                        "--icon-strong"
                    },
                )
                .group_hover(button_group, |style| {
                    style.text_color(color("--yellow-300"))
                }),
            );
        div()
            .absolute()
            .top(px(8.))
            .right(px(8.))
            .child(self.with_tip(
                tip_key,
                super::tooltip::Tip::text(tip_text, super::tooltip::Side::Top),
                button,
                cx,
            ))
            .into_any_element()
    }

    /// `toggle` in module 497685: the GIF joins the favourites or leaves them, and the whole message goes to the
    /// account's frecency settings (the server replaces `favorite_gifs` as one).
    fn toggle_favorite_gif(&mut self, gif: &Gif, cx: &mut Context<Self>) {
        let video = gif.picture.contains(".mp4") || gif.picture.contains(".webm");
        let target = FavoriteTarget {
            url: gif.url.clone(),
            src: gif.picture.clone(),
            width: gif.width.round() as u32,
            height: gif.height.round() as u32,
            format: if video { 2 } else { 1 },
        };
        self.toggle_favorite_gif_target(&target, cx);
    }

    /// Pictures for a GIF answer that just arrived: category tiles and the trending preview, or result tiles.
    pub(super) fn request_gif_images(&mut self, key: &str) {
        let Some(body) = self.fetched.get(key).cloned() else {
            return;
        };
        let mut wanted: Vec<(String, String)> = Vec::new();
        if key == TRENDING_KEY {
            for entry in body["categories"].as_array().into_iter().flatten() {
                if let (Some(name), Some(src)) = (entry["name"].as_str(), entry["src"].as_str()) {
                    wanted.push((format!("gif-category:{name}"), runtime_gif_url(src)));
                }
            }
            for gif in gifs_of(&json!([body["gifs"][0].clone()])) {
                wanted.push((format!("gif:{}", gif.id), runtime_gif_url(&gif.picture)));
            }
        } else if let Some(query) = key.strip_prefix(SEARCH_PREFIX)
            && let Some(gifs) = self.gifs.as_mut()
            && gifs.view == GifView::Search(query.to_owned())
        {
            // The result tiles ask for their own pictures as they come into view (`gif_results`).
            gifs.shown_search = Some(query.to_owned());
        }
        for (image, url) in wanted {
            self.request_image(image, url);
        }
    }

    /// Capture only: how each favourite of the account is stored and whether its picture arrived (hosts and file
    /// kinds only, no full addresses).
    #[cfg(feature = "capture")]
    pub(crate) fn gif_favorites_report(&self) -> String {
        let shape = |url: &str| {
            let parsed = reqwest::Url::parse(url).ok();
            let host = parsed
                .as_ref()
                .and_then(|url| url.host_str().map(str::to_owned))
                .unwrap_or_else(|| "?".to_owned());
            let ext = parsed
                .as_ref()
                .and_then(|url| url.path().rsplit('.').next().map(str::to_owned))
                .unwrap_or_default();
            format!("{host} .{ext}")
        };
        let arrived = self.frecency_arrived();
        let list = self.favorite_gif_list();
        let rows: Vec<String> = list
            .iter()
            .enumerate()
            .map(|(index, favorite)| {
                let picture = self
                    .images
                    .get(&format!("gif:{}", favorite.url))
                    .map(|image| format!("{:?} {} bytes", image.format, image.bytes().len()))
                    .unwrap_or_else(|| "no picture".to_owned());
                format!(
                    "#{index} format {} {}x{} src {} url {} -> {picture}",
                    favorite.format,
                    favorite.width,
                    favorite.height,
                    shape(&favorite.src),
                    shape(&favorite.url)
                )
            })
            .collect();
        format!(
            "frecency arrived {arrived}; {} favourites | {}",
            list.len(),
            rows.join(" | ")
        )
    }

    /// What the GIF answers and pictures are, for the capture log: the media each entry names, and for every picture
    /// held its format, size and whether it carries animation.
    #[cfg(feature = "capture")]
    pub(crate) fn gif_report(&self) -> String {
        let mut out = String::new();
        let ext = |url: &str| {
            url.split(['?', '#'])
                .next()
                .and_then(|path| path.rsplit('.').next())
                .unwrap_or("?")
                .to_owned()
        };
        if let Some(body) = self.fetched.get(TRENDING_KEY) {
            let first = &body["categories"][0];
            out += &format!(
                "category src={} preview src={} gif_src={}; ",
                ext(first["src"].as_str().unwrap_or("")),
                ext(body["gifs"][0]["src"].as_str().unwrap_or("")),
                ext(body["gifs"][0]["gif_src"].as_str().unwrap_or("")),
            );
        }
        for key in [TRENDING_GIFS_KEY] {
            if let Some(body) = self.fetched.get(key) {
                let first = &body[0];
                out += &format!(
                    "results src={} gif_src={}; ",
                    ext(first["src"].as_str().unwrap_or("")),
                    ext(first["gif_src"].as_str().unwrap_or("")),
                );
            }
        }
        let mut pictures: Vec<_> = self
            .images
            .iter()
            .filter(|(key, _)| key.starts_with("gif:") || key.starts_with("gif-category:"))
            .collect();
        pictures.sort_by_key(|(key, _)| key.as_str());
        for (key, image) in pictures.into_iter().take(8) {
            let bytes = image.bytes();
            let animated = bytes.windows(4).take(400).any(|w| w == b"ANIM")
                || (bytes.starts_with(b"GIF8") && bytes.windows(11).any(|w| w == b"NETSCAPE2.0"));
            out += &format!(
                "{key}: {:?} {} bytes animated={animated}; ",
                image.format(),
                bytes.len()
            );
        }
        out
    }

    /// Writes the GIF pictures held to `dir`, for looking at them outside the app.
    #[cfg(feature = "capture")]
    pub(crate) fn gif_dump(&self, dir: &std::path::Path) -> usize {
        let mut count = 0;
        for (key, image) in &self.images {
            if key.starts_with("gif:") || key.starts_with("gif-category:") {
                let name = key.replace([':', '/'], "_");
                if std::fs::write(dir.join(format!("{name}.webp")), image.bytes()).is_ok() {
                    count += 1;
                }
            }
        }
        count
    }

    /// Capture only: the tiles of the view shown that have a picture drawn, the tiles in it, and when the view last
    /// changed.
    #[cfg(feature = "capture")]
    pub(crate) fn gif_tiles_drawn(
        &self,
        cx: &gpui::App,
    ) -> (usize, usize, Option<std::time::Instant>) {
        let (_, list) = self.current_gifs(cx);
        // The last query's tiles kept while this one is on its way are not this query's.
        let list = match self.gifs.as_ref().map(|gifs| &gifs.view) {
            Some(GifView::Search(query))
                if !self
                    .fetched
                    .contains_key(&format!("{SEARCH_PREFIX}{query}")) =>
            {
                Vec::new()
            }
            _ => list,
        };
        let drawn = list
            .iter()
            .filter(|gif| {
                self.images
                    .get(&format!("gif:{}", gif.id))
                    .is_some_and(|image| {
                        !super::gif_tiles::animated(image.bytes())
                            || self
                                .gif_tiles
                                .borrow()
                                .has_frame(&format!("gif-result:{}", gif.id))
                    })
            })
            .count();
        let since = VIEW_CHANGED.lock().ok().and_then(|at| *at);
        (drawn, list.len(), since)
    }

    /// A search typed (module 497685 `$P`): `GIF_PICKER_QUERY` at once (the view names the query, the last answer's
    /// tiles stay), the request once the typing has rested for 250 ms (`debounce(y, 250)`), so the words on the way
    /// to the query are never asked for.
    fn type_gif_search(&mut self, query: String, cx: &mut Context<Self>) {
        #[cfg(feature = "capture")]
        if let Ok(mut at) = VIEW_CHANGED.lock() {
            *at = Some(std::time::Instant::now());
        }
        if super::plugin_hooks::equi_tweaks::gif_picker_typing() {
            self.notify_typing();
        }
        let Some(gifs) = self.gifs.as_mut() else {
            return;
        };
        gifs.search_edits += 1;
        let edit = gifs.search_edits;
        gifs.view = GifView::Search(query.clone());
        gifs.results_scroll.set_offset(gpui::point(px(0.), px(0.)));
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(SEARCH_DEBOUNCE_MS))
                .await;
            let _ = this.update(cx, |this, cx| {
                let current = this.gifs.as_ref().is_some_and(|gifs| {
                    gifs.search_edits == edit && gifs.view == GifView::Search(query.clone())
                });
                if current {
                    this.show_gif_view(GifView::Search(query), cx);
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn show_gif_view(&mut self, view: GifView, cx: &mut Context<Self>) {
        #[cfg(feature = "capture")]
        if let Ok(mut at) = VIEW_CHANGED.lock() {
            *at = Some(std::time::Instant::now());
        }
        // `GIF_PICKER_QUERY` with an empty query clears the results: the next search starts from none.
        if view == GifView::Categories
            && let Some(gifs) = self.gifs.as_mut()
        {
            gifs.shown_search = None;
        }
        match &view {
            GifView::Trending if !self.fetched.contains_key(TRENDING_GIFS_KEY) => {
                self.gif_fetch(
                    TRENDING_GIFS_KEY.to_owned(),
                    format!(
                        "/gifs/trending-gifs?media_format=webm&locale=en-US&limit={SEARCH_LIMIT}"
                    ),
                    crate::plugins::gif_provider::Ask::Trending,
                );
            }
            GifView::Search(query)
                if !self
                    .fetched
                    .contains_key(&format!("{SEARCH_PREFIX}{query}")) =>
            {
                let encoded = encode_query(query);
                self.gif_fetch(
                    format!("{SEARCH_PREFIX}{query}"),
                    format!("/gifs/search?q={encoded}&media_format=webm&locale=en-US&limit={SEARCH_LIMIT}"),
                    crate::plugins::gif_provider::Ask::Search(query.clone()),
                );
            }
            _ => {}
        }
        if let Some(gifs) = self.gifs.as_mut() {
            gifs.view = view;
        }
        cx.notify();
    }

    fn current_gifs(&self, cx: &gpui::App) -> (String, Vec<Gif>) {
        match self.gifs.as_ref().map(|gifs| gifs.view.clone()) {
            Some(GifView::Favorites) => (String::new(), self.favorites_shown(cx)),
            Some(GifView::Trending) => (
                String::new(),
                self.fetched
                    .get(TRENDING_GIFS_KEY)
                    .map(gifs_of)
                    .unwrap_or_default(),
            ),
            Some(GifView::Search(query)) => {
                let list = self
                    .fetched
                    .get(&format!("{SEARCH_PREFIX}{query}"))
                    .or_else(|| {
                        let shown = self.gifs.as_ref()?.shown_search.as_ref()?;
                        self.fetched.get(&format!("{SEARCH_PREFIX}{shown}"))
                    })
                    .map(gifs_of)
                    .unwrap_or_default();
                (query, list)
            }
            Some(GifView::Collection(name)) => {
                let query = self
                    .gifs
                    .as_ref()
                    .map(|gifs| gifs.favorites_search.read(cx).text().to_owned())
                    .unwrap_or_default();
                let list = self
                    .gif_collection_entries(&name, &query)
                    .into_iter()
                    .map(|(id, url, src, w, h)| Gif {
                        id,
                        url,
                        picture: src,
                        width: w as f32,
                        height: h as f32,
                    })
                    .collect();
                (String::new(), list)
            }
            _ => (String::new(), Vec::new()),
        }
    }

    /// A GIF answer asked of Discord, or of GifProviderSwitcher's provider while it is on
    /// (`plugin_hooks/gif_provider_switcher.rs`).
    fn gif_fetch(&mut self, key: String, route: String, ask: crate::plugins::gif_provider::Ask) {
        match super::plugin_hooks::gif_provider() {
            Some(provider) => {
                let _ = self.requests.send(Request::GifProvider {
                    key,
                    provider,
                    ask,
                    limit: SEARCH_LIMIT,
                });
            }
            None => {
                let _ = self.requests.send(Request::Fetch { key, route });
            }
        }
    }

    /// `selectGIF`: analytics-side `POST /gifs/select`, then the GIF's page URL as a message.
    fn send_gif(&mut self, gif: &Gif, query: &str, cx: &mut Context<Self>) {
        let Some(channel) = self.channel else {
            return;
        };
        // Not in the pinned client: the GifPaste plugin (Vencord `src/plugins/gifPaste`) puts the GIF's link and a
        // space in the composer instead of sending it, and closes the picker.
        if crate::plugin_on!("GifPaste") {
            let text = format!("{} ", gif.url);
            self.composer
                .update(cx, |composer, cx| composer.insert(&text, cx));
            self.picker = None;
            cx.notify();
            return;
        }
        // Not in the pinned client: GifProviderSwitcher shares with its provider instead
        // (`plugin_hooks/gif_provider_switcher.rs`).
        if let Some(provider) = super::plugin_hooks::gif_provider() {
            let _ = self.requests.send(Request::GifProvider {
                key: String::new(),
                provider,
                ask: crate::plugins::gif_provider::Ask::Share {
                    id: gif.id.clone(),
                    query: query.to_owned(),
                },
                limit: 0,
            });
        } else {
            let _ = self.requests.send(Request::Rest {
                key: None,
                method: reqwest::Method::POST,
                route: "/gifs/select".to_owned(),
                body: Some(json!({"id": gif.id, "q": query})),
            });
        }
        self.start_local_gif(channel, gif.url.clone());
        self.picker = None;
        cx.notify();
    }

    fn gif_grid(&self) -> (usize, f32) {
        let width = self
            .picker
            .as_ref()
            .map_or(super::picker::PICKER_WIDTH, |picker| picker.width);
        let space = (width - 26.).max(1.);
        let columns = (((space + GAP) / 200.).floor() as usize).max(1);
        // Round down so flex wrapping keeps the final column on the same row.
        let tile = ((space - (columns - 1) as f32 * GAP) / columns as f32).floor().max(1.);
        (columns, tile)
    }

    fn gif_tile(
        &self,
        id: String,
        label: String,
        picture: Option<(String, std::sync::Arc<gpui::Image>)>,
        (blurple, trending): (bool, bool),
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        if let Some((key, _)) = &picture {
            self.note_gif_shown(key);
        }
        let (_, tile_width) = self.gif_grid();
        div()
            .id(SharedString::from(id))
            .relative()
            .w(px(tile_width))
            .h(px(110.))
            .rounded(px(5.))
            .overflow_hidden()
            .cursor_pointer()
            .bg(color("--background-mod-subtle"))
            .children(
                picture
                    .map(|(key, image)| self.gif_art(&key, image, (tile_width, 110.), window, cx)),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(4.))
                    // `categoryFadeBlurple`: brand at 0.8; `categoryFade`: black at 0.72.
                    .bg(if blurple {
                        gpui::rgba(0x5865f2cc)
                    } else {
                        gpui::rgba(0x000000b8)
                    })
                    .hover(|style| style.opacity(0.6)),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(4.))
                    .when(trending, |this| {
                        this.child(icon("gif_trending", 20., "--white"))
                    })
                    .child(
                        div()
                            .text_size(px(16.))
                            .line_height(px(16.))
                            .font_weight(FontWeight(600.))
                            .text_color(color("--white"))
                            .child(label),
                    ),
            )
    }

    fn gif_categories(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let body = self
            .fetched
            .get(TRENDING_KEY)
            .cloned()
            .unwrap_or(Value::Null);
        let categories: Vec<(String, String)> = body["categories"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                Some((
                    entry["name"].as_str()?.to_owned(),
                    entry["src"].as_str()?.to_owned(),
                ))
            })
            .collect();
        let preview = gifs_of(&json!([body["gifs"][0].clone()]))
            .into_iter()
            .next();
        let mut tiles: Vec<AnyElement> = Vec::new();
        for (idx, (col_name, display_name, cover_url)) in
            self.gif_collections_tiles().into_iter().enumerate()
        {
            let cache_key = format!("gif-col:{col_name}");
            let picture = self
                .images
                .get(&cache_key)
                .map(|image| (cache_key.clone(), image.clone()));
            if picture.is_none() && !cover_url.is_empty() {
                self.want_image(cache_key, runtime_gif_url(&cover_url), cx);
            }
            let open_name = col_name.clone();
            let menu_name = col_name;
            tiles.push(
                self.gif_tile(
                    format!("gif-collection-{idx}"),
                    display_name,
                    picture,
                    (false, false),
                    window,
                    cx,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.show_gif_view(GifView::Collection(open_name.clone()), cx);
                    if let Some(gifs) = this.gifs.as_ref() {
                        let search = gifs.favorites_search.clone();
                        search.update(cx, |editor, _| editor.set_text(""));
                        window.focus(&gpui::Focusable::focus_handle(search.read(cx), cx), cx);
                    }
                }))
                .on_mouse_up(
                    gpui::MouseButton::Right,
                    cx.listener(move |this, event: &gpui::MouseUpEvent, _, cx| {
                        this.context.gc_collection = Some(menu_name.clone());
                        this.open_context_menu(
                            super::context_menu::Target::PickerGifCollection,
                            event.position,
                            cx,
                        );
                        cx.stop_propagation();
                    }),
                )
                .into_any_element(),
            );
        }
        let only_collections = super::plugin_hooks::gif_collections::only_show_collections();
        if !only_collections {
            tiles.push(
                self.gif_tile(
                    "gif-favorites".to_owned(),
                    "Favorites".to_owned(),
                    self.favorite_gif_list()
                        .last()
                        .and_then(|favorite| {
                            let key = format!("gif:{}", favorite.url);
                            Some((key.clone(), self.images.get(&key)?.clone()))
                        })
                        .or_else(|| {
                            Some((
                                "gif:favorites".to_owned(),
                                self.images.get("gif:favorites")?.clone(),
                            ))
                        }),
                    (true, false),
                    window,
                    cx,
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.show_gif_view(GifView::Favorites, cx);
                    // `autoFocus` on "Search Favorites", empty each time the view opens.
                    if let Some(gifs) = this.gifs.as_ref() {
                        let search = gifs.favorites_search.clone();
                        search.update(cx, |editor, _| editor.set_text(""));
                        window.focus(&gpui::Focusable::focus_handle(search.read(cx), cx), cx);
                    }
                }))
                .into_any_element(),
            );
            tiles.push(
                self.gif_tile(
                    "gif-trending".to_owned(),
                    "Trending GIFs".to_owned(),
                    preview.as_ref().and_then(|gif| {
                        let key = format!("gif:{}", gif.id);
                        Some((key.clone(), self.images.get(&key)?.clone()))
                    }),
                    (false, true),
                    window,
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| this.show_gif_view(GifView::Trending, cx)))
                .into_any_element(),
            );
            for (name, _) in categories {
                let query = name.clone();
                tiles.push(
                    self.gif_tile(
                        format!("gif-category-{name}"),
                        name.clone(),
                        self.images
                            .get(&format!("gif-category:{name}"))
                            .map(|image| (format!("gif-category:{name}"), image.clone())),
                        (false, false),
                        window,
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let query = query.clone();
                        if let Some(gifs) = this.gifs.as_ref() {
                            gifs.search.update(cx, |editor, _| editor.set_text(&query));
                        }
                        this.show_gif_view(GifView::Search(query), cx);
                    }))
                    .into_any_element(),
                );
            }
        }
        div()
            .id("gif-categories")
            .size_full()
            .overflow_y_scroll()
            .p(px(12.))
            .flex()
            .flex_wrap()
            .gap(px(GAP))
            .children(tiles)
            .into_any_element()
    }

    /// Module 537652 in `noResults_H8nOze` (the full height): the line centred, 14px medium, `--primary-400` in a
    /// dark theme (`wrapper_fGpd5-`).
    fn gifs_no_results(key: &'static str) -> AnyElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .text_size(px(14.))
            .font_weight(FontWeight(500.))
            .text_color(color("--primary-400"))
            .child(dc_intl::t(key))
            .into_any_element()
    }

    /// `emptyHints_H8nOze`: three 160.7px cells, each a 148.7 x 160 card with 20px padding and 6px around it.
    fn favorites_hints() -> AnyElement {
        let card = |text: &'static str, star: bool| {
            div().w(px(160.67)).h(px(172.)).p(px(6.)).child(
                div()
                    .relative()
                    .size_full()
                    .rounded(px(5.))
                    .bg(gpui::rgba(0x97979f14))
                    .p(px(20.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_center()
                    .text_size(px(15.))
                    .line_height(px(24.))
                    .text_color(color("--text-default"))
                    .when(star, |this| {
                        this.child(div().absolute().top(px(6.)).right(px(6.)).child(icon(
                            "gif_favorite_filled",
                            29.,
                            "--status-warning",
                        )))
                    })
                    .child(div().w_full().child(text)),
            )
        };
        div()
            .id("gif-favorites-hints")
            .size_full()
            .overflow_y_scroll()
            .p(px(6.))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .child(card(
                        "Click the star in the corner of a gif to favorite it",
                        true,
                    ))
                    .child(card("Favorites will show up here!", false))
                    .child(card("So uhh\u{2026} maybe go favorite some GIFs?", false)),
            )
            .into_any_element()
    }

    fn gif_results(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let (query, list) = self.current_gifs(cx);
        let (columns, tile_width) = self.gif_grid();
        let placed = masonry(&list, columns, tile_width);
        let favorites = self.favorite_gif_list();
        let height = placed
            .iter()
            .map(|(_, top, height)| top + height)
            .fold(0f32, f32::max);
        if favorites.is_empty()
            && matches!(
                self.gifs.as_ref().map(|gifs| &gifs.view),
                Some(GifView::Favorites)
            )
        {
            return Self::favorites_hints();
        }
        // Module 884037 `render`: no results in Favorites ("No favorite GIFs match your search."), or a search whose
        // answer for this very query came back empty ("No GIFs match your search."); Trending shows nothing.
        let view = self.gifs.as_ref().map(|gifs| gifs.view.clone());
        let answered = |query: &str| {
            self.fetched
                .contains_key(&format!("{SEARCH_PREFIX}{query}"))
        };
        if let Some(key) = no_results_key(list.is_empty(), view.as_ref(), answered) {
            return Self::gifs_no_results(key);
        }
        if list.is_empty() && matches!(view, Some(GifView::Collection(_))) {
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(14.))
                .text_color(color("--text-muted"))
                .child("No GIFs in this collection yet.")
                .into_any_element();
        }
        // Module 884037's masonry list mounts the tiles in and near its view, and only those load. The view is the
        // scroll's last bounds (the panel's list height before the first frame).
        let (scroll_top, view_height) = self.gifs.as_ref().map_or((0., 0.), |gifs| {
            (
                -f32::from(gifs.results_scroll.offset().y),
                f32::from(gifs.results_scroll.bounds().size.height),
            )
        });

        // The missing pictures are asked for in view first, then outward: the lane serves them in that order.
        let missing: Vec<Option<(f32, f32)>> = list
            .iter()
            .zip(&placed)
            .map(|(gif, (_, top, height))| {
                (!self.images.contains_key(&format!("gif:{}", gif.id))).then_some((*top, *height))
            })
            .collect();
        for index in request_order(&missing, scroll_top, view_height) {
            let gif = &list[index];
            self.want_image(format!("gif:{}", gif.id), runtime_gif_url(&gif.picture), cx);
        }
        let tiles: Vec<AnyElement> = list
            .iter()
            .zip(placed)
            .map(|(gif, (column, top, height))| {
                let picture = self.images.get(&format!("gif:{}", gif.id)).cloned();
                if picture.is_some() {
                    self.note_gif_shown(&format!("gif:{}", gif.id));
                }
                let art = picture.map(|image| {
                    self.gif_art(
                        &format!("gif-result:{}", gif.id),
                        image,
                        (tile_width, height),
                        window,
                        cx,
                    )
                });
                let shown = runtime_gif_url(&gif.picture);
                let video = is_mp4_picture(&shown).then(|| {
                    self.picker_inline_video(
                        &gif.id,
                        &shown,
                        (tile_width.round() as u32, height.round() as u32),
                        cx,
                    )
                });
                let chosen = gif.clone();
                let chosen_id = gif.id.clone();
                let starred = gif.clone();
                let link = gif.url.clone();
                let picked = (
                    gif.picture.clone(),
                    format!("gif:{}", gif.id),
                    (gif.width, gif.height),
                );
                let in_collection = matches!(view, Some(GifView::Collection(_)));
                let query = query.clone();
                let favorite = favorites.iter().any(|known| known.url == gif.url);
                let group = SharedString::from(format!("gif-group-{}", gif.id));
                div()
                    .id(SharedString::from(format!("gif-{}", gif.id)))
                    .group(group.clone())
                    .absolute()
                    .left(px(column as f32 * (tile_width + GAP)))
                    .top(px(top))
                    .w(px(tile_width))
                    .h(px(height))
                    .rounded(px(5.))
                    .overflow_hidden()
                    .cursor_pointer()
                    .bg(color("--background-mod-subtle"))
                    .children(art)
                    .children(video)
                    .child({
                        // `gifFavoriteButton_cT9zhv` (module 439401/47299): `--background-base-low`, 5 radius, 6
                        // padding round the 20 star; the star is `--icon-strong`, and `--yellow-300` when the GIF
                        // is a favourite (`selected`) or the button is hovered. 4 from the top and right, shown on
                        // the tile's hover.
                        let button_group =
                            SharedString::from(format!("gif-favorite-group-{}", gif.id));
                        div()
                            .id(SharedString::from(format!("gif-favorite-{}", gif.id)))
                            .group(button_group.clone())
                            .absolute()
                            .top(px(4.))
                            .right(px(4.))
                            .size(px(32.))
                            .rounded(px(5.))
                            .bg(color("--background-base-low"))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .when(!favorite, |this| {
                                this.opacity(0.)
                                    .group_hover(group, |style| style.opacity(1.))
                            })
                            .child(
                                icon(
                                    if favorite {
                                        "gif_favorite_filled"
                                    } else {
                                        "gif_favorite"
                                    },
                                    20.,
                                    if favorite {
                                        "--yellow-300"
                                    } else {
                                        "--icon-strong"
                                    },
                                )
                                .group_hover(button_group, |style| {
                                    style.text_color(color("--yellow-300"))
                                }),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_favorite_gif(&starred, cx);
                                cx.stop_propagation();
                            }))
                    })
                    // Not in the pinned client: GifProviderSwitcher's source badge
                    // (`plugin_hooks/gif_provider_switcher.rs`).
                    .children(
                        super::plugin_hooks::gif_provider_badge(&gif.id, &gif.url).map(|label| {
                            div()
                                .absolute()
                                .bottom(px(6.))
                                .left(px(6.))
                                .px(px(8.))
                                .rounded_full()
                                // `--badge-background-brand` / `--badge-text-brand` of the client mod's Badge are not
                                // tokens of the pinned client (they would draw nothing); its primary badge's are used.
                                .bg(color("--badge-primary-background"))
                                .text_color(color("--badge-primary-text"))
                                .text_size(px(12.))
                                .line_height(px(16.))
                                .font_weight(FontWeight(700.))
                                .child(label.to_uppercase())
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.send_gif(&chosen, &query, cx)))
                    // `handleContextMenu` of module 884037: the `gif-picker` menu (module 400017) with the GIF's link.
                    .on_mouse_up(
                        gpui::MouseButton::Right,
                        cx.listener(move |this, event: &gpui::MouseUpEvent, _, cx| {
                            this.context.gif_link = Some(link.clone());
                            this.context.gc_gif = Some((
                                link.clone(),
                                picked.0.clone(),
                                picked.2.0.round().max(1.) as u32,
                                picked.2.1.round().max(1.) as u32,
                            ));
                            // Not in the pinned client: GifMaker's Edit GIF (`plugin_hooks/gif_maker.rs`).
                            super::plugin_hooks::gif_maker_picker(
                                &picked.0,
                                picked.1.clone(),
                                picked.2,
                            );
                            let target = if in_collection {
                                this.context.gc_item_id = Some(chosen_id.clone());
                                super::context_menu::Target::PickerCollectionGif
                            } else {
                                this.context.gc_item_id = None;
                                super::context_menu::Target::PickerGif
                            };
                            this.open_context_menu(target, event.position, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .into_any_element()
            })
            .collect();
        let scroll = self
            .gifs
            .as_ref()
            .map(|gifs| gifs.results_scroll.clone())
            .unwrap_or_default();
        div()
            .relative()
            .size_full()
            .child(
                div()
                    .id("gif-results")
                    .size_full()
                    .track_scroll(&scroll)
                    .overflow_y_scroll()
                    .p(px(12.))
                    .child(
                        div()
                            .relative()
                            .w(px(columns as f32 * tile_width + (columns - 1) as f32 * GAP))
                            .h(px(height))
                            .children(tiles),
                    ),
            )
            .child(super::scrollbar::thin_vertical_fade(scroll))
            .into_any_element()
    }

    /// Records that the panel drew the picture `key` this render.
    fn note_gif_shown(&self, key: &str) {
        if let Some(gifs) = self.gifs.as_ref() {
            gifs.shown.borrow_mut().insert(key.to_owned());
        }
    }

    /// `container_rfDq2B`: the header (search, or a back arrow and the view's title) over the tiles.
    pub(super) fn gif_panel(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(gifs) = self.gifs.as_ref() else {
            return div().into_any_element();
        };
        gifs.shown.borrow_mut().clear();
        let view = gifs.view.clone();
        let search = gifs.search.clone();
        let favorites_search = gifs.favorites_search.clone();
        // The search bar (`h.I`, module 683438) of the front page and of the Favorites header.
        let search_bar = |editor: Entity<Editor>, probe: &'static str| {
            div()
                .parity_with_border(probe, 1.)
                .h(px(40.))
                .pl(px(4.))
                .rounded(px(8.))
                .border_1()
                .border_color(color("--input-border-active"))
                .bg(color("--input-background-default"))
                .flex()
                .items_center()
                .gap(px(4.))
                .child(
                    div()
                        .size(px(30.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon("gif_search", 18., "--icon-default")),
                )
                .child(div().flex_1().min_w(px(0.)).pr(px(12.)).child(editor))
        };
        let has_favorites = !self.favorite_gif_list().is_empty();
        let header = match &view {
            GifView::Trending | GifView::Favorites | GifView::Collection(_) => {
                let is_col = matches!(view, GifView::Collection(_));
                let with_search = (view == GifView::Favorites && has_favorites) || is_col;
                let title = match &view {
                    GifView::Favorites => "Favorites".to_owned(),
                    GifView::Collection(col_name) => crate::plugins::gif_collections::strip_prefix(
                        col_name,
                        &super::plugin_hooks::gif_collections::collection_prefix(),
                    ),
                    _ => "Trending GIFs".to_owned(),
                };
                div()
                    .when(!with_search, |this| this.h(px(41.)))
                    .px(px(16.))
                    .pb(px(12.))
                    .flex()
                    .items_center()
                    .child(
                        // `backButton_rfDq2B`: 28 high, `--text-muted` (hovered `--text-default`).
                        div()
                            .id("gif-back")
                            .group("gif-back")
                            .w(px(24.))
                            .h(px(28.))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_gif_view(GifView::Categories, cx)
                            }))
                            .child(
                                icon("gif_back", 24., "--text-muted")
                                    .group_hover("gif-back", |style| {
                                        style.text_color(color("--text-default"))
                                    }),
                            ),
                    )
                    .child(
                        // `favoritesHeader_rfDq2B`: the title and, while any are kept, "Search Favorites", 24
                        // apart, filling the row.
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .items_center()
                            .gap(px(24.))
                            .child(
                                div()
                                    .ml(px(16.))
                                    .flex_none()
                                    .line_height(px(20.))
                                    .font_weight(FontWeight(600.))
                                    .text_color(color("--text-strong"))
                                    .child(title),
                            )
                            .when(with_search, |this| {
                                this.child(
                                    search_bar(favorites_search, "gif-favorites-search")
                                        .flex_1()
                                        .min_w(px(0.)),
                                )
                            })
                            .when(
                                view == GifView::Favorites
                                    && has_favorites
                                    && super::plugin_hooks::save_favorite_gifs::show_toolbox_button(
                                    ),
                                |this| {
                                    this.child(
                                        super::plugin_hooks::action_chip(
                                            "gifs-export-btn",
                                            "Save GIFs",
                                            false,
                                            false,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.save_favorite_gifs_export(cx);
                                            }),
                                        ),
                                    )
                                },
                            ),
                    )
                    .into_any_element()
            }
            _ => div()
                .px(px(16.))
                .pb(px(12.))
                .child(search_bar(search, "gif-search"))
                .into_any_element(),
        };
        let content = match view {
            GifView::Categories => self.gif_categories(window, cx),
            _ => self.gif_results(window, cx),
        };
        div()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .bg(super::settings::client_theme::solid(
                "--background-surface-high",
            ))
            .child(header)
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .bg(super::settings::client_theme::solid(
                        "--background-base-lower",
                    ))
                    .child(content),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_lists_say_why() {
        let search = GifView::Search("cat".to_owned());
        assert_eq!(
            no_results_key(true, Some(&GifView::Favorites), |_| false),
            Some("ZH4o6l")
        );
        assert_eq!(
            no_results_key(true, Some(&search), |_| true),
            Some("5dX4UM")
        );
        assert_eq!(no_results_key(true, Some(&search), |_| false), None);
        assert_eq!(
            no_results_key(true, Some(&GifView::Trending), |_| true),
            None
        );
        assert_eq!(no_results_key(false, Some(&search), |_| true), None);
        assert_eq!(dc_intl::t("5dX4UM"), "No GIFs match your search.");
    }

    /// Module 649529: the query loses `-`, `_` and spaces, the address `-` and `_`, both lower-cased.
    #[test]
    fn favorites_search_matches_the_address_loosely() {
        let favorite = |url: &str| dc_proto::frecency::FavoriteGif {
            url: url.to_owned(),
            src: String::new(),
            format: 1,
            width: 1,
            height: 1,
            order: 0,
        };
        let list = vec![
            favorite("https://media1.tenor.com/m/a/meme.gif"),
            favorite("https://media1.tenor.com/m/b/ishowspeed-ishowspeed-phone.gif"),
        ];
        let urls = |query: &str| -> Vec<String> {
            favorites_matching(list.clone(), query)
                .into_iter()
                .map(|favorite| favorite.url)
                .collect()
        };
        assert_eq!(urls("").len(), 2);
        assert_eq!(urls("Speed"), [list[1].url.clone()]);
        assert_eq!(urls("speed phone"), [list[1].url.clone()]);
        assert_eq!(urls("show_speed"), [list[1].url.clone()]);
        assert!(urls("cat").is_empty());
    }

    #[test]
    fn only_mp4_pictures_play_as_clips() {
        assert!(is_mp4_picture(
            "https://media.discordapp.net/external/abc/https/media.tenor.com/xyzAAAPo/dance.mp4?width=200"
        ));
        assert!(is_mp4_picture("https://cdn.example/clip.MP4#t=1"));
        assert!(!is_mp4_picture(
            "https://media.tenor.com/xyzAAAAM/dance.gif"
        ));
        assert!(!is_mp4_picture("https://cdn.example/a.webp?name=x.mp4"));
    }

    #[test]
    fn only_tiles_in_or_near_the_view_load() {
        // A 400 tall view at the top: tiles down to 800 load, the rest wait for the scroll.
        assert!(tile_near_view(0., 120., 0., 400.));
        assert!(tile_near_view(780., 120., 0., 400.));
        assert!(!tile_near_view(801., 120., 0., 400.));
        // Scrolled to 1000: a view above and below.
        assert!(!tile_near_view(400., 120., 1000., 400.));
        assert!(tile_near_view(500., 120., 1000., 400.));
        assert!(tile_near_view(1800., 120., 1000., 400.));
        assert!(!tile_near_view(1801., 120., 1000., 400.));
        // Before the first frame the view counts as 400.
        assert!(tile_near_view(780., 10., 0., 0.));
    }

    #[test]
    fn masonry_fills_the_shorter_column() {
        let gif = |width: f32, height: f32| Gif {
            id: String::new(),
            url: String::new(),
            picture: String::new(),
            width,
            height,
        };
        // 640x370 is 133px tall at 230 wide, as the first tile in the capture.
        let placed = masonry(
            &[gif(640., 370.), gif(498., 324.), gif(600., 338.)],
            2,
            230.,
        );
        assert_eq!(placed[0].0, 0);
        assert_eq!(placed[1].0, 1);
        assert_eq!(placed[2].0, 0);
        assert!((placed[0].2 - 133.).abs() < 0.1);
        assert!((placed[2].1 - 145.).abs() < 0.1);
    }

    #[test]
    fn missing_tiles_in_view_are_asked_for_first_then_outward() {
        // A view of 400 from 1000: one view above and below are loaded ahead.
        let tiles = [
            Some((0., 100.)),    // far above: not asked
            Some((700., 200.)),  // 100 above the view
            Some((1500., 200.)), // 100 below the view
            Some((1100., 200.)), // in view
            None,                // in view, already here
            Some((1300., 200.)), // in view, past its bottom edge
            Some((1900., 100.)), // 500 below the view: not asked
        ];
        assert_eq!(request_order(&tiles, 1000., 400.), vec![3, 5, 1, 2]);
        assert!(request_order(&[None, None], 0., 400.).is_empty());
    }

    #[test]
    fn results_read_the_recorded_shape() {
        let body = json!([{"id": "life-saturday", "url": "https://klipy.com/gifs/life-saturday",
            "src": "a.webm", "gif_src": "a.webp", "width": 640, "height": 370}]);
        let list = gifs_of(&body);
        assert_eq!(list[0].picture, "a.webp");
        assert_eq!(list[0].url, "https://klipy.com/gifs/life-saturday");
    }

    #[test]
    fn preview_gif_url_unwraps_discord_proxied_tenor_and_giphy_clips() {
        assert_eq!(
            preview_gif_url(
                "https://images-ext-1.discordapp.net/external/NIrgXb6D/https/media.tenor.com/-Qe8uSRn7lUAAAPo/dance.mp4?width=400&height=300"
            ),
            "https://media.tenor.com/-Qe8uSRn7lUAAAAM/dance.gif"
        );
        assert_eq!(
            preview_gif_url(
                "https://images-ext-2.discordapp.net/external/abc/https/media1.giphy.com/media/v1.x/XYZ/giphy.mp4"
            ),
            "https://media1.giphy.com/media/v1.x/XYZ/200w.gif"
        );
        let other = "https://images-ext-1.discordapp.net/external/abc/https/example.com/clip.mp4";
        assert_eq!(preview_gif_url(other), other);
    }

    #[test]
    fn preview_gif_url_downscales_tenor_and_giphy_and_keeps_other_hosts() {
        assert_eq!(
            preview_gif_url("https://media.tenor.com/abc123AAAAC/wave.gif"),
            "https://media.tenor.com/abc123AAAAM/wave.gif"
        );
        assert_eq!(
            preview_gif_url("https://c.tenor.com/xyzAAAPo/dance.mp4?c=1"),
            "https://c.tenor.com/xyzAAAAM/dance.gif?c=1"
        );
        assert_eq!(
            preview_gif_url("https://media1.tenor.com/m/qrsAAAPs/cat.webm"),
            "https://media1.tenor.com/m/qrsAAAAM/cat.gif"
        );
        assert_eq!(
            preview_gif_url("https://media.giphy.com/media/1TOSaJsWtnhe0/giphy.gif"),
            "https://media.giphy.com/media/1TOSaJsWtnhe0/200w.gif"
        );
        assert_eq!(
            preview_gif_url("https://media2.giphy.com/media/v1.abc/XYZ/giphy.mp4"),
            "https://media2.giphy.com/media/v1.abc/XYZ/200w.gif"
        );
        assert_eq!(
            preview_gif_url("https://static.klipy.com/gifs/life-saturday.webp"),
            "https://static.klipy.com/gifs/life-saturday.webp"
        );
    }
}
