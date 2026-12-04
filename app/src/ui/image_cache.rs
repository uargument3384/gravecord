//! The decoded pictures of the app: a byte budget and a least-recently-painted order over what gpui keeps for every
//! `img()` of an encoded image (the decoded pixels in its asset cache and the sprite atlas texture on the GPU).
//!
//! The encoded images stay in `Root::images`, which is small (a few KiB each); what grows without bound is the decoded
//! side, four bytes a pixel and frame. gpui reports each picture an `Img` painted (`gpui::take_painted_images`); this
//! module remembers when each was last painted and, on a timer, drops the decoded copy of the ones that are not on
//! screen: over the budget the longest unpainted first, and anything unpainted for a while even under it. A picture
//! painted later is decoded again from its encoded bytes by the same `img()` that draws it.
//!
//! Nothing that is on screen is ever dropped: the pictures a window painted in its latest frames are protected until
//! that window paints again, so a window that stays still keeps its pictures.

use gpui::{App, PaintedImage, RenderImage};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Most decoded bytes kept for pictures that are not on screen. The idle budget of the whole process is 150 MB
///; a screen of avatars, emoji and attachments decodes to about 30 MB, so 32 MiB of recently
/// seen pictures beside it keeps the last views warm without letting the total drift past the budget.
pub(super) const BUDGET: usize = 64 * 1024 * 1024;
/// A picture not painted for this long is dropped even when the cache is under its budget, so a view that was closed
/// gives its memory back.
pub(super) const IDLE_AFTER: Duration = Duration::from_secs(300);
/// While no window of the client is focused, a picture off screen goes once it was not painted for this long: nothing
/// is looked at, and what comes back on screen later is decoded again.
pub(super) const BACKGROUND_IDLE_AFTER: Duration = Duration::from_secs(30);
/// How often the cache looks at what was painted.
const PERIOD: Duration = Duration::from_secs(2);

/// Bytes of a decoded picture as the atlas holds it: 4 per pixel and frame.
pub(super) fn render_bytes(image: &RenderImage) -> usize {
    (0..image.frame_count())
        .map(|frame| {
            let size = image.size(frame);
            size.width.0.max(0) as usize * size.height.0.max(0) as usize * 4
        })
        .sum()
}

struct Entry<V> {
    value: V,
    bytes: usize,
    painted: Instant,
}

/// The bookkeeping, apart from gpui so it can be tested: pictures by id with their size and the moment they were last
/// painted, and per window the ids its latest frames painted.
pub(super) struct Tracker<V> {
    entries: HashMap<u64, Entry<V>>,
    on_screen: HashMap<u64, HashSet<u64>>,
    used: usize,
    budget: usize,
    idle_after: Duration,
    evicted: usize,
    partial_merges: u32,
    last_reconcile: Option<Instant>,
}

impl<V> Tracker<V> {
    pub(super) fn new(budget: usize, idle_after: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            on_screen: HashMap::new(),
            used: 0,
            budget,
            idle_after,
            evicted: 0,
            partial_merges: 0,
            last_reconcile: None,
        }
    }

    /// `window` painted these pictures (id, value, size) since the last call. They count as painted at `now` and are
    /// protected until that window paints again.
    pub(super) fn painted(
        &mut self,
        window: u64,
        pictures: impl IntoIterator<Item = (u64, V, usize)>,
        now: Instant,
    ) {
        self.partial_merges = 0;
        let ids = self.record_pictures(pictures, now);
        if !ids.is_empty() {
            self.on_screen.insert(window, ids);
        }
    }

    /// Partial paint of `window` when one or more cached regions reused their previous paint output without running
    /// `Img::paint`: merges newly painted pictures into `on_screen[window]` and refreshes timestamps on already
    /// protected pictures so cached regions never lose their decoded textures while still displayed.
    pub(super) fn painted_merged(
        &mut self,
        window: u64,
        pictures: impl IntoIterator<Item = (u64, V, usize)>,
        now: Instant,
    ) {
        self.partial_merges = self.partial_merges.saturating_add(1);
        let ids = self.record_pictures(pictures, now);
        let kept = self.on_screen.entry(window).or_default();
        for id in kept.iter() {
            if let Some(entry) = self.entries.get_mut(id) {
                entry.painted = now;
            }
        }
        kept.extend(ids);
    }

    /// Whether partial region merges pushed decoded usage high enough (> 1.5x budget) that a single full-region
    /// repaint should reconcile `on_screen` (at most once every 30s) so scrolled-off images can evict cleanly.
    ///
    /// In the `background`, a picture counted as on screen through partial merges alone that was not painted for
    /// [`BACKGROUND_IDLE_AFTER`] asks for the reconcile too: it may belong to a view that was left.
    pub(super) fn needs_reconcile(&mut self, now: Instant, background: bool) -> bool {
        if self.partial_merges == 0 {
            return false;
        }
        let stale_on_screen = background
            && self.on_screen.values().flatten().any(|id| {
                self.entries.get(id).is_some_and(|entry| {
                    now.saturating_duration_since(entry.painted) >= BACKGROUND_IDLE_AFTER
                })
            });
        if self.used <= self.budget + self.budget / 2 && !stale_on_screen {
            return false;
        }
        let cooled_down = self
            .last_reconcile
            .is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_secs(30));
        if !cooled_down {
            return false;
        }
        self.last_reconcile = Some(now);
        true
    }

    fn record_pictures(
        &mut self,
        pictures: impl IntoIterator<Item = (u64, V, usize)>,
        now: Instant,
    ) -> HashSet<u64> {
        let mut ids = HashSet::new();
        for (id, value, bytes) in pictures {
            ids.insert(id);
            match self.entries.get_mut(&id) {
                Some(entry) => {
                    self.used = self.used - entry.bytes + bytes;
                    *entry = Entry {
                        value,
                        bytes,
                        painted: now,
                    };
                }
                None => {
                    self.used += bytes;
                    self.entries.insert(
                        id,
                        Entry {
                            value,
                            bytes,
                            painted: now,
                        },
                    );
                }
            }
        }
        ids
    }

    /// Removes and returns the pictures to drop at `now`: those unpainted for the idle time, then the longest
    /// unpainted until the rest fits the budget. A picture a window painted in its latest frames is never returned.
    pub(super) fn evict(&mut self, now: Instant) -> Vec<V> {
        self.evict_idle(now, self.idle_after)
    }

    /// [`Self::evict`] with `idle_after` in place of the cache's own idle time.
    pub(super) fn evict_idle(&mut self, now: Instant, idle_after: Duration) -> Vec<V> {
        let protected: HashSet<u64> = self.on_screen.values().flatten().copied().collect();
        let mut candidates: Vec<(u64, Instant)> = self
            .entries
            .iter()
            .filter(|(id, _)| !protected.contains(id))
            .map(|(id, entry)| (*id, entry.painted))
            .collect();
        candidates.sort_by_key(|(_, painted)| *painted);
        let mut dropped = Vec::new();
        for (id, painted) in candidates {
            let stale = now.saturating_duration_since(painted) >= idle_after;
            if !stale && self.used <= self.budget {
                // Sorted oldest first: everything after this one is newer and the budget holds.
                break;
            }
            if let Some(entry) = self.entries.remove(&id) {
                self.used -= entry.bytes;
                self.evicted += 1;
                dropped.push(entry.value);
            }
        }
        dropped
    }

    /// Removes and returns these pictures, those that no window painted in its latest frames.
    pub(super) fn release(&mut self, ids: &HashSet<u64>) -> Vec<V> {
        let protected: HashSet<u64> = self.on_screen.values().flatten().copied().collect();
        let mut dropped = Vec::new();
        for id in ids {
            if protected.contains(id) {
                continue;
            }
            if let Some(entry) = self.entries.remove(id) {
                self.used -= entry.bytes;
                self.evicted += 1;
                dropped.push(entry.value);
            }
        }
        dropped
    }

    /// Whether a later sweep can still drop something: a picture that no window shows in its latest frames.
    /// Pictures that are on screen are only released once their window paints without them, which comes with a draw.
    pub(super) fn has_unprotected(&self) -> bool {
        let protected = self.protected_ids();
        self.entries.keys().any(|id| !protected.contains(id))
    }

    /// Image ids currently painted on screen across every window.
    pub(super) fn protected_ids(&self) -> HashSet<u64> {
        self.on_screen.values().flatten().copied().collect()
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn used(&self) -> usize {
        self.used
    }

    #[cfg(any(test, feature = "capture"))]
    pub(super) fn evicted(&self) -> usize {
        self.evicted
    }
}

thread_local! {
    static CACHE: RefCell<Tracker<PaintedImage>> = RefCell::new(Tracker::new(BUDGET, IDLE_AFTER));
}

/// Reads what the windows painted since the last call and drops the decoded copies that are due: gpui's cached pixels
/// and the picture's atlas texture. Whether a later sweep may still have something to drop.
pub(super) fn sweep(cx: &mut App) -> bool {
    let now = Instant::now();
    let background = super::voice_video::client_unfocused(cx);
    let (dropped, more, reconcile) = CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        for (window, pictures) in gpui::take_painted_images() {
            let items = pictures.into_iter().map(|(image, render)| {
                let bytes = render_bytes(&render);
                (image.id, (image, render), bytes)
            });
            if super::regions::take_full_paint(window) {
                cache.painted(window, items, now);
            } else {
                cache.painted_merged(window, items, now);
            }
        }
        let dropped = if background {
            cache.evict_idle(now, BACKGROUND_IDLE_AFTER)
        } else {
            cache.evict(now)
        };
        let reconcile = cache.needs_reconcile(now, background);
        // In the background, pictures counted on screen through partial merges may still go after a reconcile.
        let more = cache.has_unprotected() || (background && cache.partial_merges > 0);
        (dropped, more, reconcile)
    });
    for (image, render) in dropped {
        cx.drop_image(render, None);
        image.remove_asset(cx);
    }
    if reconcile {
        super::regions::notify_root(cx);
    }
    more || reconcile
}

/// Drops the decoded copies of these pictures now, unless a window shows them: their encoded pictures left memory.
pub(super) fn release(ids: &HashSet<u64>, cx: &mut App) {
    let dropped = CACHE.with(|cache| cache.borrow_mut().release(ids));
    for (image, render) in dropped {
        cx.drop_image(render, None);
        image.remove_asset(cx);
    }
}

thread_local! {
    /// The sweep timer runs.
    static ARMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Starts the timer that keeps the cache within its budget, unless it runs. It stops by itself once every picture
/// left is on screen (nothing can be dropped until a window paints again), so an idle window wakes nothing; the main
/// view arms it again on each render.
pub(crate) fn start(cx: &mut App) {
    if ARMED.replace(true) {
        return;
    }
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(PERIOD).await;
            let more = cx.update(sweep);
            if !more {
                ARMED.set(false);
                break;
            }
        }
    })
    .detach();
}

/// Image ids painted in the latest frames of any window; their encoded bytes stay pinned while on screen.
pub(super) fn protected_ids() -> HashSet<u64> {
    CACHE.with(|cache| cache.borrow().protected_ids())
}

/// Decoded image bytes currently tracked across all windows.
pub(super) fn used_bytes() -> usize {
    CACHE.with(|cache| cache.borrow().used)
}

/// The pictures kept and their decoded bytes, for the memory report.
pub(super) fn size() -> crate::mem_size::Size {
    CACHE.with(|cache| {
        let cache = cache.borrow();
        crate::mem_size::Size {
            items: cache.len(),
            bytes: cache.used(),
        }
    })
}

/// The pictures kept and their decoded bytes, for the perf harness.
#[cfg(feature = "capture")]
pub(super) fn perf_size() -> (crate::perf::Size, usize) {
    CACHE.with(|cache| {
        let cache = cache.borrow();
        (
            crate::perf::Size {
                items: cache.len(),
                bytes: cache.used(),
            },
            cache.evicted(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracker() -> (Tracker<u64>, Instant) {
        (Tracker::new(100, Duration::from_secs(60)), Instant::now())
    }

    fn at(base: Instant, seconds: u64) -> Instant {
        base + Duration::from_secs(seconds)
    }

    /// Released pictures go at once, before their idle time, unless a window still shows them.
    #[test]
    fn released_pictures_go_unless_on_screen() {
        let (mut cache, base) = tracker();
        cache.painted(1, [(1, 1, 10), (2, 2, 10)], at(base, 0));
        cache.painted(1, [(2, 2, 10)], at(base, 1));
        let dropped = cache.release(&HashSet::from([1, 2]));
        assert_eq!(dropped, vec![1], "picture 2 is on screen");
        assert_eq!(cache.used(), 10);
    }

    /// The sweep timer stops once every picture left is on screen: nothing can go until a window paints again.
    #[test]
    fn only_pictures_off_screen_keep_the_sweep_running() {
        let (mut cache, base) = tracker();
        assert!(!cache.has_unprotected());
        cache.painted(1, [(1, 1, 10), (2, 2, 10)], at(base, 0));
        assert!(!cache.has_unprotected(), "both are on screen");
        cache.painted(1, [(2, 2, 10)], at(base, 1));
        assert!(
            cache.has_unprotected(),
            "picture 1 left the screen and waits to be dropped"
        );
        cache.evict(at(base, 120));
        assert!(!cache.has_unprotected());
    }

    #[test]
    fn stays_under_the_budget_by_dropping_the_longest_unpainted() {
        let (mut cache, base) = tracker();
        cache.painted(1, [(1, 1, 60)], at(base, 0));
        cache.painted(1, [(2, 2, 60)], at(base, 1));
        // Window 1 now shows only picture 2, so 1 is the one to go.
        let dropped = cache.evict(at(base, 2));
        assert_eq!(dropped, vec![1]);
        assert!(cache.used() <= 100);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn never_drops_what_a_window_just_painted() {
        let (mut cache, base) = tracker();
        // Three pictures of 60 bytes on one screen: 180 bytes against a budget of 100.
        cache.painted(1, [(1, 1, 60), (2, 2, 60), (3, 3, 60)], at(base, 0));
        assert!(cache.evict(at(base, 1)).is_empty());
        assert_eq!(cache.used(), 180);
        // Not even after a long time: the window has not painted again, so its frame is still what is on screen.
        assert!(cache.evict(at(base, 600)).is_empty());
    }

    #[test]
    fn a_window_that_stays_still_keeps_its_pictures_while_another_paints() {
        let (mut cache, base) = tracker();
        cache.painted(1, [(1, 1, 60)], at(base, 0));
        cache.painted(2, [(2, 2, 60)], at(base, 100));
        cache.painted(2, [(3, 3, 60)], at(base, 101));
        let dropped = cache.evict(at(base, 102));
        assert_eq!(dropped, vec![2]);
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn drops_in_least_recently_painted_order() {
        let (mut cache, base) = tracker();
        cache.painted(1, [(1, 1, 40)], at(base, 0));
        cache.painted(1, [(2, 2, 40)], at(base, 1));
        cache.painted(1, [(3, 3, 40)], at(base, 2));
        cache.painted(1, [(4, 4, 40)], at(base, 3));
        // 160 bytes, budget 100, window 1 shows only 4: 1 and 2 go first, then it fits.
        assert_eq!(cache.evict(at(base, 4)), vec![1, 2]);
        assert_eq!(cache.used(), 80);
    }

    #[test]
    fn painting_again_makes_a_picture_recent() {
        let (mut cache, base) = tracker();
        cache.painted(1, [(1, 1, 60)], at(base, 0));
        cache.painted(1, [(2, 2, 60)], at(base, 1));
        cache.painted(1, [(1, 1, 60)], at(base, 2));
        cache.painted(1, [(3, 3, 10)], at(base, 3));
        // 130 bytes: 2 is the longest unpainted, and dropping it is enough.
        assert_eq!(cache.evict(at(base, 4)), vec![2]);
    }

    #[test]
    fn an_idle_picture_goes_even_under_the_budget() {
        let (mut cache, base) = tracker();
        cache.painted(1, [(1, 1, 10)], at(base, 0));
        cache.painted(1, [(2, 2, 10)], at(base, 30));
        assert!(cache.evict(at(base, 31)).is_empty());
        assert_eq!(cache.evict(at(base, 61)), vec![1]);
        assert_eq!(cache.used(), 10);
    }

    #[test]
    fn a_picture_painted_after_its_drop_is_tracked_again() {
        let (mut cache, base) = tracker();
        cache.painted(1, [(1, 1, 60)], at(base, 0));
        cache.painted(1, [(2, 2, 60)], at(base, 1));
        assert_eq!(cache.evict(at(base, 2)), vec![1]);
        // Picture 1 comes back on screen (decoded again, so a new value): it is known and sized again.
        cache.painted(1, [(1, 11, 60)], at(base, 3));
        assert_eq!(cache.used(), 120);
        assert_eq!(cache.evicted(), 1);
        assert_eq!(cache.evict(at(base, 4)), vec![2]);
    }

    #[test]
    fn the_budget_is_never_exceeded_by_pictures_off_screen() {
        let (mut cache, base) = tracker();
        for step in 0..50u64 {
            cache.painted(1, [(step, step, 30)], at(base, step));
            cache.evict(at(base, step));
            // Everything but the picture on screen fits in the budget.
            assert!(cache.used() <= 100 || cache.len() == 1);
        }
    }

    #[test]
    fn partial_paint_keeps_reused_region_pictures_protected_and_fresh() {
        let (mut cache, base) = tracker();
        // Full paint draws images 1 (messages) and 2 (sidebar), 60 bytes each (over 100 budget).
        cache.painted(1, [(1, 1, 60), (2, 2, 60)], at(base, 0));
        // Partial paint redraws only sidebar (image 2) while messages (image 1) is reused.
        cache.painted_merged(1, [(2, 2, 60)], at(base, 30));
        assert!(cache.evict(at(base, 120)).is_empty());
        assert_eq!(cache.len(), 2);
        // Full paint after switching channels sees only image 3; now 1 and 2 can be evicted.
        cache.painted(1, [(3, 3, 60)], at(base, 121));
        let mut dropped = cache.evict(at(base, 122));
        dropped.sort();
        assert_eq!(dropped, vec![1, 2]);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn partial_merge_over_high_watermark_schedules_throttled_reconcile() {
        let (mut cache, base) = tracker();
        // Budget 100 -> high watermark is 150.
        cache.painted(1, [(1, 1, 80)], at(base, 0));
        cache.painted_merged(1, [(2, 2, 80)], at(base, 1));
        assert_eq!(cache.used(), 160);
        assert!(cache.needs_reconcile(at(base, 2), false));
        assert!(
            !cache.needs_reconcile(at(base, 10), false),
            "cooldown within 30s"
        );
        assert!(
            cache.needs_reconcile(at(base, 33), false),
            "cooldown elapsed"
        );
        // Full paint resets partial merge counter.
        cache.painted(1, [(1, 1, 80), (2, 2, 80)], at(base, 34));
        assert!(!cache.needs_reconcile(at(base, 70), false));
    }

    #[test]
    fn in_the_background_pictures_off_screen_go_sooner() {
        let (mut cache, base) = tracker();
        cache.painted(1, [(1, 1, 10)], at(base, 0));
        cache.painted(1, [(2, 2, 10)], at(base, 1));
        // Under the budget and short of the idle time of 60s, but not painted for the background's 30s.
        assert!(
            cache
                .evict_idle(at(base, 20), BACKGROUND_IDLE_AFTER)
                .is_empty()
        );
        assert_eq!(
            cache.evict_idle(at(base, 31), BACKGROUND_IDLE_AFTER),
            vec![1]
        );
        // What is on screen stays, however long ago it was painted.
        assert!(
            cache
                .evict_idle(at(base, 600), BACKGROUND_IDLE_AFTER)
                .is_empty()
        );
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn in_the_background_a_left_view_counted_on_screen_asks_for_a_reconcile() {
        let (mut cache, base) = tracker();
        // A full paint of a page, then partial paints of another page: the first page's picture still counts as on
        // screen. Under the budget, so only the background asks to look again, once it was not painted for 30s.
        cache.painted(1, [(1, 1, 10)], at(base, 0));
        cache.painted_merged(1, [(2, 2, 10)], at(base, 1));
        assert!(!cache.needs_reconcile(at(base, 40), false));
        assert!(!cache.needs_reconcile(at(base, 20), true));
        assert!(cache.needs_reconcile(at(base, 40), true));
    }
}
