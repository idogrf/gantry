//! Render queue, watchdog and page cache for one PDF helper process (pure: no processes, no clock reads).
//!
//! The caller owns the helper. It asks [`Jobs::next_action`] what to do next, does it, and reports what happened
//! through the `on_*` methods. Time is always passed in. When the caller ends an idle helper it drops the [`Jobs`]
//! (or just stops calling [`Jobs::next_action`]).

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// How long a request (or the start-up) may go unanswered before the helper is killed.
pub const WATCHDOG: Duration = Duration::from_secs(10);
/// How long a file may stay off screen, with nothing pending, before its helper is ended.
pub const IDLE_END: Duration = Duration::from_secs(30);
/// Total size of the rendered bitmaps kept across all PDFs.
pub const CACHE_BYTES: u64 = 256 * 1024 * 1024;
/// Load failures in a row (crash or timeout) after which a file is given up.
pub const LOAD_TRIES: u32 = 2;

/// A key of the [`PageCache`]: (file key, page, width in pixels).
pub type PageKey = (u64, usize, u32);

/// Where a helper is in its life (tests).
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Being started, or started and not asked to load the file yet.
    Starting,
    /// `Load` sent, no answer yet.
    Loading,
    /// The file is loaded; pages can be rendered.
    Ready,
    /// The file will not be shown.
    GaveUp,
}

/// Why a file is given up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GiveUp {
    /// The file needs a password.
    Encrypted,
    /// The file cannot be read, with the helper's reason.
    Broken(String),
    /// The helper crashed or timed out on every try to load it.
    Crashed,
}

/// What the caller has to do next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Start a helper, then call [`Jobs::on_hello_ok`] once its hello is accepted.
    Spawn,
    /// Send `Load`.
    SendLoad,
    /// Send `Render`.
    SendRender {
        /// Request id, echoed in the reply.
        id: u64,
        /// Page index.
        page: usize,
        /// Width in device pixels.
        width_px: u32,
    },
    /// Kill the helper. [`Jobs`] already counts this as its exit: do not call [`Jobs::on_exit`] for it.
    Kill {
        /// Whether the next action is [`Action::Spawn`] (false after giving up).
        then_spawn: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    NeedSpawn,
    /// Spawned, waiting for the hello.
    Spawned,
    NeedLoad,
    Loading,
    Ready,
    GaveUp,
}

#[derive(Clone, Copy, Debug)]
struct InFlight {
    id: u64,
    page: usize,
    width_px: u32,
    sent: Instant,
}

/// The queue of one PDF file version and its helper.
#[derive(Debug)]
pub struct Jobs {
    phase: Phase,
    /// When the current phase began waiting (`Spawned`, `Loading`).
    since: Instant,
    wanted: Vec<usize>,
    width_px: u32,
    pages: usize,
    in_flight: Option<InFlight>,
    failed: HashSet<(usize, u32)>,
    load_failures: u32,
    next_id: u64,
    gave_up: Option<GiveUp>,
}

impl Jobs {
    /// A new queue; the first action is [`Action::Spawn`].
    pub fn new(now: Instant) -> Jobs {
        Jobs {
            phase: Phase::NeedSpawn,
            since: now,
            wanted: Vec::new(),
            width_px: 0,
            pages: 0,
            in_flight: None,
            failed: HashSet::new(),
            load_failures: 0,
            next_id: 1,
            gave_up: None,
        }
    }

    /// The helper's state (tests).
    #[cfg(test)]
    pub fn state(&self) -> State {
        match self.phase {
            Phase::NeedSpawn | Phase::Spawned | Phase::NeedLoad => State::Starting,
            Phase::Loading => State::Loading,
            Phase::Ready => State::Ready,
            Phase::GaveUp => State::GaveUp,
        }
    }

    /// Why the file was given up, once it was.
    pub fn gave_up(&self) -> Option<&GiveUp> {
        self.gave_up.as_ref()
    }

    /// Whether a request is waiting for its reply.
    pub fn busy(&self) -> bool {
        self.in_flight.is_some()
    }

    /// Replace the wanted pages (in order) and the render width. Queued requests are dropped, the one in flight stays.
    pub fn set_wanted(&mut self, pages: Vec<usize>, width_px: u32) {
        self.wanted = pages;
        self.width_px = width_px;
    }

    /// Whether `page` failed at `width_px`.
    pub fn failed(&self, page: usize, width_px: u32) -> bool {
        self.failed.contains(&(page, width_px))
    }

    /// The helper's hello was accepted.
    pub fn on_hello_ok(&mut self) {
        if self.phase == Phase::Spawned {
            self.phase = Phase::NeedLoad;
        }
    }

    /// The file loaded with `page_count` pages.
    pub fn on_loaded(&mut self, page_count: usize) {
        if self.phase == Phase::Loading {
            self.phase = Phase::Ready;
            self.pages = page_count;
        }
    }

    /// The helper answered `LoadFailed`: a final answer for this file.
    pub fn on_load_failed(&mut self, reason: GiveUp) {
        if self.phase != Phase::GaveUp {
            self.give_up(reason);
        }
    }

    /// A page arrived. Returns its (page, width) when `id` is the request in flight, else `None`.
    pub fn on_page(&mut self, id: u64) -> Option<(usize, u32)> {
        let flight = self.in_flight.filter(|f| f.id == id)?;
        self.in_flight = None;
        self.load_failures = 0;
        Some((flight.page, flight.width_px))
    }

    /// A page failed to render: it is failed at that width. Ignored when `id` is not the request in flight.
    pub fn on_page_failed(&mut self, id: u64) {
        if let Some(flight) = self.in_flight.filter(|f| f.id == id) {
            self.in_flight = None;
            self.load_failures = 0;
            self.failed.insert((flight.page, flight.width_px));
        }
    }

    /// The helper exited by itself. Never call it for a kill that [`Jobs`] asked for, including a late exit notice of
    /// that killed process.
    pub fn on_exit(&mut self, now: Instant) {
        match self.phase {
            Phase::NeedSpawn | Phase::GaveUp => {}
            _ => self.lost(now),
        }
    }

    /// What to do next, if anything. `cached(page, width)` says whether a bitmap is already held.
    pub fn next_action(&mut self, now: Instant, cached: impl Fn(usize, u32) -> bool) -> Option<Action> {
        match self.phase {
            Phase::GaveUp => None,
            Phase::NeedSpawn => {
                self.phase = Phase::Spawned;
                self.since = now;
                Some(Action::Spawn)
            }
            Phase::NeedLoad => {
                self.phase = Phase::Loading;
                self.since = now;
                Some(Action::SendLoad)
            }
            Phase::Spawned | Phase::Loading => {
                if now.duration_since(self.since) >= WATCHDOG {
                    self.lost(now);
                    Some(Action::Kill { then_spawn: self.phase != Phase::GaveUp })
                } else {
                    None
                }
            }
            Phase::Ready => {
                if let Some(flight) = self.in_flight {
                    if now.duration_since(flight.sent) >= WATCHDOG {
                        self.lost(now);
                        return Some(Action::Kill { then_spawn: true });
                    }
                    return None;
                }
                let width_px = self.width_px;
                let page = self
                    .wanted
                    .iter()
                    .copied()
                    .find(|&p| p < self.pages && !cached(p, width_px) && !self.failed(p, width_px))?;
                let id = self.next_id;
                self.next_id += 1;
                self.in_flight = Some(InFlight { id, page, width_px, sent: now });
                Some(Action::SendRender { id, page, width_px })
            }
        }
    }

    /// The helper is gone (exited or about to be killed): fail what it was doing and plan a new one.
    fn lost(&mut self, now: Instant) {
        let flight = self.in_flight.take();
        if let Some(flight) = flight {
            // A page that kills the helper is failed at that width, which bounds the restarts.
            self.failed.insert((flight.page, flight.width_px));
        }
        if self.phase == Phase::Ready && flight.is_some() {
            self.phase = Phase::NeedSpawn;
        } else {
            // Start-up, Load, or a helper that died with nothing in flight: counts toward giving up.
            self.load_failures += 1;
            if self.load_failures >= LOAD_TRIES {
                self.give_up(GiveUp::Crashed);
            } else {
                self.phase = Phase::NeedSpawn;
            }
        }
        self.since = now;
    }

    fn give_up(&mut self, reason: GiveUp) {
        self.phase = Phase::GaveUp;
        self.gave_up = Some(reason);
        self.in_flight = None;
    }
}

/// Sizes and use order of the rendered bitmaps held by the GUI, across all PDFs.
#[derive(Debug, Default)]
pub struct PageCache {
    entries: HashMap<PageKey, (u64, u64)>,
    tick: u64,
    total: u64,
}

impl PageCache {
    /// An empty cache.
    pub fn new() -> PageCache {
        PageCache::default()
    }

    /// Total bytes held (tests).
    #[cfg(test)]
    pub fn total(&self) -> u64 {
        self.total
    }

    /// Whether `key` is held.
    pub fn contains(&self, key: &PageKey) -> bool {
        self.entries.contains_key(key)
    }

    /// Record a bitmap of `bytes` as the most recently used (replaces an earlier one under the same key).
    pub fn insert(&mut self, key: PageKey, bytes: u64) {
        self.tick += 1;
        if let Some((old, _)) = self.entries.insert(key, (bytes, self.tick)) {
            self.total -= old;
        }
        self.total += bytes;
    }

    /// Mark `key` as the most recently used.
    pub fn touch(&mut self, key: &PageKey) {
        self.tick += 1;
        if let Some(entry) = self.entries.get_mut(key) {
            entry.1 = self.tick;
        }
    }

    /// The keys to drop, least recently used first, until the total is at most [`CACHE_BYTES`]. A protected key is
    /// never returned. The keys are removed from the cache's own accounting.
    pub fn evict(&mut self, protected: &[PageKey]) -> Vec<PageKey> {
        let mut order: Vec<(u64, PageKey)> = self
            .entries
            .iter()
            .filter(|(key, _)| !protected.contains(key))
            .map(|(key, (_, used))| (*used, *key))
            .collect();
        order.sort_unstable();
        let mut dropped = Vec::new();
        for (_, key) in order {
            if self.total <= CACHE_BYTES {
                break;
            }
            if let Some((bytes, _)) = self.entries.remove(&key) {
                self.total -= bytes;
                dropped.push(key);
            }
        }
        dropped
    }

    /// Whether `extra` more bytes fit beside the protected bitmaps (everything else can be evicted).
    pub fn fits(&self, extra: u64, protected: &[PageKey]) -> bool {
        let held: u64 = protected.iter().filter_map(|key| self.entries.get(key)).map(|(bytes, _)| bytes).sum();
        held + extra <= CACHE_BYTES
    }

    /// Drop every bitmap of a file (its helper ended); returns the keys.
    pub fn remove_file(&mut self, file: u64) -> Vec<PageKey> {
        let keys: Vec<PageKey> = self.entries.keys().filter(|key| key.0 == file).copied().collect();
        for key in &keys {
            if let Some((bytes, _)) = self.entries.remove(key) {
                self.total -= bytes;
            }
        }
        keys
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: u32 = 800;

    fn none(_: usize, _: u32) -> bool {
        false
    }

    fn ready(t0: Instant, wanted: Vec<usize>) -> Jobs {
        let mut jobs = Jobs::new(t0);
        assert_eq!(jobs.next_action(t0, none), Some(Action::Spawn));
        jobs.on_hello_ok();
        assert_eq!(jobs.next_action(t0, none), Some(Action::SendLoad));
        jobs.on_loaded(10);
        jobs.set_wanted(wanted, W);
        jobs
    }

    fn render(id: u64, page: usize) -> Option<Action> {
        Some(Action::SendRender { id, page, width_px: W })
    }

    #[test]
    fn first_actions() {
        let t0 = Instant::now();
        let mut jobs = Jobs::new(t0);
        assert_eq!(jobs.state(), State::Starting);
        assert_eq!(jobs.next_action(t0, none), Some(Action::Spawn));
        assert_eq!(jobs.next_action(t0, none), None);
        jobs.on_hello_ok();
        assert_eq!(jobs.next_action(t0, none), Some(Action::SendLoad));
        assert_eq!(jobs.state(), State::Loading);
        jobs.on_loaded(5);
        assert_eq!(jobs.state(), State::Ready);
        jobs.set_wanted(vec![0, 1], W);
        assert_eq!(jobs.next_action(t0, none), render(1, 0));
        assert_eq!(jobs.next_action(t0, none), None);
        assert_eq!(jobs.on_page(1), Some((0, W)));
        assert_eq!(jobs.next_action(t0, |p, _| p == 0), render(2, 1));
    }

    #[test]
    fn skips_cached_and_failed() {
        let t0 = Instant::now();
        let mut jobs = ready(t0, vec![0, 1, 2]);
        assert_eq!(jobs.next_action(t0, |p, _| p == 0), render(1, 1));
        jobs.on_page_failed(1);
        assert!(jobs.failed(1, W));
        assert_eq!(jobs.next_action(t0, |p, _| p == 0), render(2, 2));
        jobs.on_page(2);
        assert_eq!(jobs.next_action(t0, |p, _| p != 1), None);
    }

    #[test]
    fn set_wanted_drops_queue_keeps_in_flight() {
        let t0 = Instant::now();
        let mut jobs = ready(t0, vec![0, 1]);
        assert_eq!(jobs.next_action(t0, none), render(1, 0));
        jobs.set_wanted(vec![5, 6], W);
        assert_eq!(jobs.next_action(t0, none), None);
        assert_eq!(jobs.on_page(1), Some((0, W)));
        assert_eq!(jobs.next_action(t0, none), render(2, 5));
    }

    #[test]
    fn stale_replies_are_ignored() {
        let t0 = Instant::now();
        let mut jobs = ready(t0, vec![0]);
        assert_eq!(jobs.next_action(t0, none), render(1, 0));
        assert_eq!(jobs.on_page(9), None);
        jobs.on_page_failed(9);
        assert!(!jobs.failed(0, W));
        assert!(jobs.busy());
    }

    #[test]
    fn watchdog_kills_after_10s() {
        let t0 = Instant::now();
        let mut jobs = ready(t0, vec![0, 1]);
        assert_eq!(jobs.next_action(t0, none), render(1, 0));
        assert_eq!(jobs.next_action(t0 + Duration::from_secs(9), none), None);
        assert_eq!(jobs.next_action(t0 + Duration::from_secs(10), none), Some(Action::Kill { then_spawn: true }));
        assert!(jobs.failed(0, W));
        assert_eq!(jobs.next_action(t0 + Duration::from_secs(10), none), Some(Action::Spawn));
    }

    #[test]
    fn exit_fails_in_flight_and_restarts() {
        let t0 = Instant::now();
        let mut jobs = ready(t0, vec![0, 1]);
        assert_eq!(jobs.next_action(t0, none), render(1, 0));
        jobs.on_exit(t0);
        assert!(jobs.failed(0, W));
        assert_eq!(jobs.next_action(t0, none), Some(Action::Spawn));
        jobs.on_hello_ok();
        assert_eq!(jobs.next_action(t0, none), Some(Action::SendLoad));
        jobs.on_loaded(10);
        assert_eq!(jobs.next_action(t0, none), render(2, 1));
    }

    #[test]
    fn load_failed_reply_gives_up_at_once() {
        let t0 = Instant::now();
        let mut jobs = Jobs::new(t0);
        jobs.next_action(t0, none);
        jobs.on_hello_ok();
        jobs.next_action(t0, none);
        jobs.on_load_failed(GiveUp::Encrypted);
        assert_eq!(jobs.state(), State::GaveUp);
        assert_eq!(jobs.gave_up(), Some(&GiveUp::Encrypted));
        assert_eq!(jobs.next_action(t0, none), None);
    }

    #[test]
    fn two_load_crashes_give_up() {
        let t0 = Instant::now();
        let mut jobs = Jobs::new(t0);
        jobs.next_action(t0, none);
        jobs.on_hello_ok();
        assert_eq!(jobs.next_action(t0, none), Some(Action::SendLoad));
        jobs.on_exit(t0);
        assert_eq!(jobs.state(), State::Starting);
        assert_eq!(jobs.next_action(t0, none), Some(Action::Spawn));
        jobs.on_hello_ok();
        assert_eq!(jobs.next_action(t0, none), Some(Action::SendLoad));
        jobs.on_exit(t0);
        assert_eq!(jobs.state(), State::GaveUp);
        assert_eq!(jobs.gave_up(), Some(&GiveUp::Crashed));
        assert_eq!(jobs.next_action(t0, none), None);
    }

    #[test]
    fn load_timeout_counts_and_loaded_resets() {
        let t0 = Instant::now();
        let t10 = t0 + WATCHDOG;
        let mut jobs = Jobs::new(t0);
        jobs.next_action(t0, none);
        jobs.on_hello_ok();
        jobs.next_action(t0, none);
        assert_eq!(jobs.next_action(t10, none), Some(Action::Kill { then_spawn: true }));
        assert_eq!(jobs.next_action(t10, none), Some(Action::Spawn));
        jobs.on_hello_ok();
        assert_eq!(jobs.next_action(t10, none), Some(Action::SendLoad));
        jobs.on_loaded(3);
        jobs.set_wanted(vec![0], W);
        // A page reply resets the count: the earlier load timeout no longer adds to this exit.
        assert_eq!(jobs.next_action(t10, none), render(1, 0));
        jobs.on_page(1);
        jobs.on_exit(t10);
        assert_eq!(jobs.state(), State::Starting);
        assert_eq!(jobs.next_action(t10, none), Some(Action::Spawn));
    }

    #[test]
    fn ready_idle_crash_loop_is_bounded() {
        let t0 = Instant::now();
        let mut jobs = Jobs::new(t0);
        for _ in 0..2 {
            assert_eq!(jobs.next_action(t0, none), Some(Action::Spawn));
            jobs.on_hello_ok();
            assert_eq!(jobs.next_action(t0, none), Some(Action::SendLoad));
            jobs.on_loaded(4);
            jobs.on_exit(t0);
        }
        assert_eq!(jobs.state(), State::GaveUp);
        assert_eq!(jobs.gave_up(), Some(&GiveUp::Crashed));
        assert_eq!(jobs.next_action(t0, none), None);
    }

    #[test]
    fn second_load_timeout_gives_up_without_respawn() {
        let t0 = Instant::now();
        let mut jobs = Jobs::new(t0);
        let mut now = t0;
        for round in 0..2 {
            assert_eq!(jobs.next_action(now, none), Some(Action::Spawn));
            jobs.on_hello_ok();
            assert_eq!(jobs.next_action(now, none), Some(Action::SendLoad));
            now += WATCHDOG;
            let want = Action::Kill { then_spawn: round == 0 };
            assert_eq!(jobs.next_action(now, none), Some(want));
        }
        assert_eq!(jobs.gave_up(), Some(&GiveUp::Crashed));
    }

    #[test]
    fn failed_page_retried_at_new_width() {
        let t0 = Instant::now();
        let mut jobs = ready(t0, vec![0]);
        jobs.next_action(t0, none);
        jobs.on_page_failed(1);
        assert_eq!(jobs.next_action(t0, none), None);
        jobs.set_wanted(vec![0], 1200);
        assert_eq!(jobs.next_action(t0, none), Some(Action::SendRender { id: 2, page: 0, width_px: 1200 }));
    }

    #[test]
    fn pages_past_the_count_are_not_requested() {
        let t0 = Instant::now();
        let mut jobs = ready(t0, vec![12, 3]);
        assert_eq!(jobs.next_action(t0, none), render(1, 3));
    }

    const MB: u64 = 1024 * 1024;

    #[test]
    fn cache_evicts_lru_but_not_protected() {
        let mut cache = PageCache::new();
        cache.insert((1, 0, W), 100 * MB);
        cache.insert((1, 1, W), 100 * MB);
        cache.insert((1, 2, W), 100 * MB);
        cache.touch(&(1, 0, W));
        assert_eq!(cache.evict(&[]), vec![(1, 1, W)]);
        assert_eq!(cache.total(), 200 * MB);
        cache.insert((2, 0, W), 100 * MB);
        // LRU order is now (1,2), (1,0), (2,0); (1,2) is protected.
        assert_eq!(cache.evict(&[(1, 2, W)]), vec![(1, 0, W)]);
        assert!(cache.contains(&(1, 2, W)));
        assert_eq!(cache.total(), 200 * MB);
    }

    #[test]
    fn cache_everything_protected_is_kept() {
        let mut cache = PageCache::new();
        cache.insert((1, 0, W), 200 * MB);
        cache.insert((1, 1, W), 100 * MB);
        assert!(cache.evict(&[(1, 0, W), (1, 1, W)]).is_empty());
        assert_eq!(cache.total(), 300 * MB);
    }

    #[test]
    fn fits_shrinks_lookahead() {
        let mut cache = PageCache::new();
        cache.insert((1, 0, W), 130 * MB);
        cache.insert((1, 1, W), 126 * MB);
        cache.insert((1, 9, W), 50 * MB);
        let visible = [(1, 0, W), (1, 1, W)];
        assert!(cache.fits(0, &visible));
        assert!(!cache.fits(MB, &visible));
        assert!(cache.fits(MB, &[(1, 0, W)]));
    }

    #[test]
    fn remove_file_drops_its_bitmaps() {
        let mut cache = PageCache::new();
        cache.insert((1, 0, W), 10);
        cache.insert((1, 1, W), 20);
        cache.insert((2, 0, W), 30);
        let mut gone = cache.remove_file(1);
        gone.sort_unstable();
        assert_eq!(gone, vec![(1, 0, W), (1, 1, W)]);
        assert_eq!(cache.total(), 30);
    }
}
