//! Queues and sends the watch updates to the tracking services.
//!
//! Every trigger (playback past the threshold, "Mark watched/unwatched")
//! writes a `tracking_queue` row first, so nothing is lost on a quit or
//! while offline; `flush` then sends the rows in order.
//!
//! Once the one-time library sync is done, `flush` also runs a small library
//! pass at the Trakt cadence (see `library`): it mirrors what Emby lists as
//! played and sends what Trakt lacks, so plays from other apps follow.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::markers::{self, Chip, MovieRead, Read, TraktRead};
use super::resolve::{self, EpisodeResolution, Match, Resolution, Route, ShowIds, Target};
use super::{
    Direction, EntryInfo, EntryKey, HistoryEntry, KITSU_ANILIST_TAG, LoggedOut, Outcome,
    ScrobbleAction, ServiceId, ShowEpisode, TrackingService, TraktItem, Update, anilist,
    http_status, is_network, is_transient, kitsu, mal, mapping, tokens, trakt,
};
use crate::config::Settings;
use crate::db::{Db, LibraryScope, PlayedRow, QueuedUpdate, TraktState};
use crate::emby::models::BaseItem;

mod library;

use library::{Caps, Scan};

/// Emby marks an item played at 90 % of its runtime by default.
pub const PLAYED_PERCENT: f32 = 90.0;

/// Rows that keep failing are dropped after this many flushes.
const MAX_ATTEMPTS: i64 = 5;
/// The retry loop ticks at least this often (also the cap on the Trakt interval).
const TICK_MAX_MINUTES: u32 = 15;
/// The quit sync's time for a window closed by the user: it is hidden first.
const QUIT_BUDGET: Duration = Duration::from_secs(10);
/// Kept back from the termination deadline for the rest of the shutdown.
const QUIT_MARGIN: Duration = Duration::from_secs(1);
/// Less time than this for the quit sync: don't start it.
const MIN_QUIT_BUDGET: Duration = Duration::from_millis(500);
/// "Only when quitting" holds a Trakt row of this session at most this many
/// seconds; then the next retry tick sends it.
const QUIT_ONLY_MAX_HOLD: i64 = 60 * 60;
/// AniList's token lasts a year and can't be renewed.
const ANILIST_WARN_DAYS: i64 = 14;
/// Trakt allows one write per second.
const TRAKT_GAP: Duration = Duration::from_millis(1100);

/// The logged-in Emby session the updates are resolved against.
#[derive(Clone)]
pub struct SessionRef {
    pub client: Arc<crate::emby::EmbyClient>,
    pub user_id: String,
    pub server_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Source {
    /// Playback ended past the threshold; `progress` 0–100.
    Playback { progress: f32 },
    /// "Mark watched/unwatched" in the UI.
    Manual,
}

pub struct Tracker {
    services: Vec<Arc<dyn TrackingService>>,
    /// The same instance as in `services`, for its fresh/stored reads.
    trakt: Arc<trakt::Trakt>,
    /// When queued Trakt updates last went out.
    last_trakt_send: Mutex<Option<Instant>>,
    /// When the library mirror last ran an automatic pass.
    last_library_pass: Mutex<Option<Instant>>,
    /// What a running library pass is doing, for the settings row.
    library_progress: Mutex<String>,
    session: Mutex<Option<SessionRef>>,
    cache: Mutex<HashMap<String, Arc<Vec<EpisodeResolution>>>>,
    /// The sync markers' reads: (service, entry id) → the entry. Dropped
    /// after a flush that sent something, so our own updates show up.
    lists: Mutex<HashMap<(ServiceId, u32), EntryInfo>>,
    /// Bumped with every `lists` drop: a read that began before it must not
    /// store its (possibly pre-push) result afterwards.
    lists_epoch: AtomicU64,
    /// Series id → its external ids, for the Trakt marker.
    show_ids: Mutex<HashMap<String, ShowIds>>,
    /// One error toast per session per service.
    warned: Mutex<HashSet<ServiceId>>,
    flushing: tokio::sync::Mutex<()>,
    retry_started: AtomicBool,
    /// The app is closing: regular flushes and library passes stop at their
    /// next step.
    quitting: AtomicBool,
    /// Unix time the session began: older queue rows are leftovers, due on
    /// any flush.
    started_at: AtomicI64,
}

pub fn get() -> &'static Tracker {
    static TRACKER: LazyLock<Tracker> = LazyLock::new(Tracker::new);
    &TRACKER
}

type Notifier = Box<dyn Fn(&str)>;

thread_local! {
    static NOTIFY: RefCell<Option<Notifier>> = const { RefCell::new(None) };
}

/// Toasts; called once from `Ui::new` on the GTK thread.
pub fn set_notifier(notify: impl Fn(&str) + 'static) {
    NOTIFY.with(|n| *n.borrow_mut() = Some(Box::new(notify)));
    // Loads the services (dropping a pre-1.32 Trakt login) now that toasts can show.
    get();
    if trakt::take_legacy_logout() {
        self::notify(
            "Logged out of Trakt: it now needs your own Client ID, see Preferences → Tracking"
                .to_string(),
        );
    }
}

/// Shows a toast on the main window from any thread.
pub fn toast(text: &str) {
    notify(text.to_string());
}

/// Shows a toast from any thread.
fn notify(text: String) {
    gtk::glib::MainContext::default().invoke(move || {
        NOTIFY.with(|n| {
            if let Some(f) = &*n.borrow() {
                f(&text);
            }
        });
    });
}

type SyncedListener = Box<dyn Fn()>;

thread_local! {
    static SYNCED: RefCell<Option<SyncedListener>> = const { RefCell::new(None) };
}

/// Called on the GTK thread whenever the tracker may have changed what the
/// sync markers show (a flush, a live scrobble); once, from `Ui::new`.
pub fn set_synced_listener(listener: impl Fn() + 'static) {
    SYNCED.with(|s| *s.borrow_mut() = Some(Box::new(listener)));
}

/// Tells the UI (from any thread) to re-read the markers. Always called
/// after the list caches were dropped, so the re-read sees fresh data.
fn announce_synced() {
    gtk::glib::MainContext::default().invoke(|| {
        SYNCED.with(|s| {
            if let Some(f) = &*s.borrow() {
                f();
            }
        });
    });
}

type ServicesListener = Box<dyn Fn() -> bool>;

thread_local! {
    static SERVICES_CHANGED: RefCell<Vec<ServicesListener>> = const { RefCell::new(Vec::new()) };
}

/// Runs `listener` on the GTK thread after every [`services_changed`] until
/// it returns false (what it updates is gone).
pub fn on_services_changed(listener: impl Fn() -> bool + 'static) {
    SERVICES_CHANGED.with_borrow_mut(|all| all.push(Box::new(listener)));
}

/// A service was logged in or out, or switched on or off: drops the cache
/// and tells the [`on_services_changed`] listeners.
pub fn services_changed() {
    get().clear_cache();
    gtk::glib::MainContext::default().invoke(run_services_listeners);
}

fn run_services_listeners() {
    // Taken out while they run, so one can register another.
    let kept: Vec<ServicesListener> = SERVICES_CHANGED
        .take()
        .into_iter()
        .filter(|listener| listener())
        .collect();
    SERVICES_CHANGED.with_borrow_mut(|all| {
        let added = std::mem::replace(all, kept);
        all.extend(added);
    });
}

/// Stores a read's entries unless the cache was dropped since `epoch` was
/// taken. Returns whether they were stored.
fn store_if_current(
    lists: &Mutex<HashMap<(ServiceId, u32), EntryInfo>>,
    current: &AtomicU64,
    epoch: u64,
    id: ServiceId,
    fetched: &HashMap<u32, EntryInfo>,
) -> bool {
    let Ok(mut lists) = lists.lock() else {
        return false;
    };
    // The epoch is bumped under this lock, so the check can't interleave.
    if current.load(Ordering::SeqCst) != epoch {
        return false;
    }
    for (entry, info) in fetched {
        lists.insert((id, *entry), info.clone());
    }
    true
}

/// What went wrong with one service's update.
enum Failure {
    LoggedOut,
    Network,
    /// A server error, 408 or a lasting 429: skip the service for the rest
    /// of this flush, keep its rows, count no attempt.
    Unavailable,
    Other,
}

/// What the rest of a flush leaves alone.
#[derive(Default)]
struct Skips {
    /// (item, service) pairs that failed in this flush.
    items: HashSet<(String, ServiceId)>,
    /// Services that answered with server errors in this flush.
    down: HashSet<ServiceId>,
}

impl Skips {
    fn skips(&self, item_id: &str, id: ServiceId) -> bool {
        self.down.contains(&id) || self.items.contains(&(item_id.to_string(), id))
    }
}

/// Why a flush runs; decides what it sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlushKind {
    /// Interval tick, new row, bulk mark: Trakt only when due.
    Regular,
    /// The session became ready: every leftover row, Trakt included, then a
    /// library pass.
    Startup,
    /// Closing: queued rows only, no backfill, no library pass, Trakt dedup
    /// from the stored list.
    Quit,
}

/// What an unreadable queued item means for its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemFailure {
    /// No connection: end the flush and keep the rows.
    Offline,
    /// Emby answered 401/403: end the flush and keep the rows.
    SessionLost,
    /// Emby answered 404: drop the row.
    Gone,
    /// Anything else: keep the row and count an attempt.
    Failed,
}

/// A queue row waiting for its Trakt history entry to go out in a batch.
struct TraktRow {
    row: QueuedUpdate,
    name: String,
    state: RowState,
    entry: HistoryEntry,
    /// For an episode added as watched: its series and place in it, the
    /// anchor of the backfill.
    anchor: Option<(String, (u32, u32))>,
}

impl TraktRow {
    fn direction(&self) -> Direction {
        if self.row.watched {
            Direction::Watched
        } else {
            Direction::Unwatched
        }
    }
}

/// What a flush did with one queue row.
struct RowState {
    remaining: Vec<ServiceId>,
    /// The network is gone: save the row and end the flush.
    stop: bool,
    /// A service failed for another reason: counts as an attempt.
    failed: bool,
    /// Trakt's part of the row goes out in this flush.
    trakt_due: bool,
}

impl Tracker {
    fn new() -> Tracker {
        let trakt = Arc::new(trakt::Trakt::new());
        Tracker {
            services: vec![
                Arc::new(mal::Mal::new()),
                Arc::new(anilist::AniList::new()),
                Arc::new(kitsu::Kitsu::new()),
                trakt.clone(),
            ],
            trakt,
            last_trakt_send: Mutex::new(None),
            last_library_pass: Mutex::new(None),
            library_progress: Mutex::new(String::new()),
            session: Mutex::new(None),
            cache: Mutex::new(HashMap::new()),
            lists: Mutex::new(HashMap::new()),
            lists_epoch: AtomicU64::new(0),
            show_ids: Mutex::new(HashMap::new()),
            warned: Mutex::new(HashSet::new()),
            flushing: tokio::sync::Mutex::new(()),
            retry_started: AtomicBool::new(false),
            quitting: AtomicBool::new(false),
            started_at: AtomicI64::new(0),
        }
    }

    pub fn service(&self, id: ServiceId) -> Arc<dyn TrackingService> {
        self.services
            .iter()
            .find(|service| service.id() == id)
            .cloned()
            .expect("every service is registered")
    }

    /// Logged in and enabled in Settings.
    pub fn active(&self) -> Vec<ServiceId> {
        let settings = Settings::load().unwrap_or_default().tracking;
        ServiceId::ALL
            .into_iter()
            .filter(|&id| id.enabled_in(&settings) && self.service(id).is_logged_in())
            .collect()
    }

    fn session(&self) -> Option<SessionRef> {
        self.session.lock().ok()?.clone()
    }

    /// The app is closing: regular flushes and library passes stop at their
    /// next step.
    pub fn begin_quit(&self) {
        self.quitting.store(true, Ordering::SeqCst);
    }

    pub(super) fn is_quitting(&self) -> bool {
        self.quitting.load(Ordering::SeqCst)
    }

    /// From `Ui::new`: remembers the session, refreshes tokens, warns about
    /// AniList's expiry, flushes every leftover row, checks Trakt's watched
    /// list, starts the retry loop (once).
    pub fn set_session(&'static self, session: SessionRef) {
        if let Ok(mut slot) = self.session.lock() {
            *slot = Some(session);
        }
        if let Ok(mut warned) = self.warned.lock() {
            warned.clear();
        }
        self.quitting.store(false, Ordering::SeqCst);
        self.started_at.store(tokens::now(), Ordering::SeqCst);
        crate::runtime::spawn_detached(async move { self.startup_sync().await });
        if !self.retry_started.swap(true, Ordering::SeqCst) {
            crate::runtime::spawn_detached(async move {
                loop {
                    let minutes = Settings::load()
                        .unwrap_or_default()
                        .tracking
                        .trakt_sync_minutes;
                    tokio::time::sleep(tick_every(minutes)).await;
                    self.flush().await;
                }
            });
        }
    }

    /// Startup, off the GTK thread: tokens, every leftover queue row (Trakt's
    /// whatever the interval) and a library pass, then Trakt's watched list.
    async fn startup_sync(&'static self) {
        let started = Instant::now();
        // One service at a time: renewed tokens are saved to one shared store.
        for id in self.active() {
            if let Err(e) = self.service(id).refresh().await {
                self.report(id, &e);
            }
        }
        self.warn_anilist_expiry();
        let Some(session) = self.session() else {
            return;
        };
        let active = self.active();
        let before = per_service(&queued_pairs(&session).await, &active);
        self.flush_with(FlushKind::Startup).await;
        let after = per_service(&queued_pairs(&session).await, &active);
        self.refresh_online(&active).await;
        tracing::info!(
            "tracking: startup sync done in {:.1} s: {}",
            started.elapsed().as_secs_f32(),
            sync_summary(&before, &after)
        );
    }

    /// Startup: checks Trakt's watched list online, then lets open pages
    /// re-read their chips. MAL, AniList and Kitsu need nothing here: their
    /// entries are read per page and kept for the session only.
    async fn refresh_online(&self, active: &[ServiceId]) {
        if active.contains(&ServiceId::Trakt) {
            match self.trakt.refresh_watched().await {
                Ok(()) => {
                    tracing::info!("Trakt: watched list checked");
                    // Before the announce: open pages re-read their chips with it.
                    let every = Settings::load()
                        .unwrap_or_default()
                        .tracking
                        .trakt_numbering_refresh;
                    match self.trakt.refresh_airing_numbering(every).await {
                        Ok(_) => {}
                        Err(e) if is_network(&e) => {
                            tracing::info!("Trakt: episode numbering not refreshed, offline");
                        }
                        Err(e) => {
                            tracing::warn!("Trakt: episode numbering not refreshed: {e:#}");
                        }
                    }
                }
                Err(e) if is_network(&e) => {
                    tracing::info!("Trakt: watched list not checked, offline");
                }
                Err(e) => {
                    self.report(ServiceId::Trakt, &e);
                }
            }
        }
        announce_synced();
    }

    fn warn_anilist_expiry(&self) {
        if !self.active().contains(&ServiceId::AniList) {
            return;
        }
        let Some(at) = self.service(ServiceId::AniList).expires_at() else {
            return;
        };
        if at - tokens::now() <= ANILIST_WARN_DAYS * 86_400 {
            let (year, month, day) = crate::logging::civil_from_days(at.div_euclid(86_400));
            notify(format!(
                "AniList login expires on {year:04}-{month:02}-{day:02}: log in again in Preferences → Tracking"
            ));
        }
    }

    /// Trakt live scrobble (start/pause) — fire-and-forget.
    pub fn scrobble(&'static self, item: &BaseItem, action: ScrobbleAction, progress: f32) {
        if !Settings::load().unwrap_or_default().tracking.trakt_live
            || !self.active().contains(&ServiceId::Trakt)
        {
            return;
        }
        let Some(item) = TraktItem::from_item(item) else {
            return;
        };
        crate::runtime::spawn_detached(async move {
            let update = Update::Scrobble {
                item,
                action,
                progress,
            };
            if let Err(e) = self.service(ServiceId::Trakt).update(&update).await {
                if is_network(&e) {
                    tracing::debug!("Trakt scrobble {action:?}: {e:#}");
                } else {
                    tracing::warn!("Trakt scrobble {action:?} failed: {e:#}");
                }
            }
        });
    }

    /// End of playback: ≥ PLAYED_PERCENT → on_watch_change(Watched, Playback),
    /// else a Trakt scrobble Stop only (Trakt keeps it as paused progress).
    pub fn playback_stopped(&'static self, item: &BaseItem, progress: f32) {
        if progress >= PLAYED_PERCENT {
            self.on_watch_change(item, Direction::Watched, Source::Playback { progress });
        } else {
            self.scrobble(item, ScrobbleAction::Stop, progress);
        }
    }

    pub fn on_watch_change(&'static self, item: &BaseItem, direction: Direction, source: Source) {
        let bulk = matches!(item.item_type.as_str(), "Season" | "Series");
        if !bulk && !matches!(item.item_type.as_str(), "Episode" | "Movie") {
            return;
        }
        let settings = Settings::load().unwrap_or_default().tracking;
        if direction == Direction::Unwatched && !settings.sync_unwatched {
            return;
        }
        let mut services = self.active();
        if services.is_empty() {
            return;
        }
        let server_id = item
            .server_id
            .clone()
            .or_else(|| self.session().and_then(|s| s.server_id));
        if bulk {
            let Some(server_id) = server_id else {
                tracing::warn!("tracking: no server id, {} not synced", item.name);
                return;
            };
            let item = item.clone();
            crate::runtime::spawn_detached(async move {
                if let Err(e) = self
                    .queue_bulk(&item, direction, &services, &server_id)
                    .await
                {
                    tracing::warn!("tracking {}: {e:#}", item.name);
                }
            });
            return;
        }
        if let Source::Playback { progress } = source
            && settings.trakt_live
            && let Some(at) = services.iter().position(|&id| id == ServiceId::Trakt)
        {
            // Live mode: Trakt already got the live scrobble; a failed stop is queued
            // as a plain history entry instead.
            services.remove(at);
            if let Some(trakt_item) = TraktItem::from_item(item) {
                let item_id = item.id.clone();
                let server_id = server_id.clone();
                let anchor = backfill_anchor(item, true);
                crate::runtime::spawn_detached(async move {
                    let update = Update::Scrobble {
                        item: trakt_item,
                        action: ScrobbleAction::Stop,
                        progress,
                    };
                    match self.service(ServiceId::Trakt).update(&update).await {
                        Ok(outcome) => {
                            let state = if matches!(outcome, Outcome::Skipped(_)) {
                                TraktState::NoIds
                            } else {
                                TraktState::OnTrakt
                            };
                            self.mark_library(std::slice::from_ref(&item_id), Some(state));
                            if let Some((series_id, upto)) = anchor {
                                self.backfill_after_stop(&series_id, upto).await;
                            }
                            // No queue row and no flush in live mode: this is the
                            // only moment the Trakt chip can turn.
                            self.invalidate_lists();
                            announce_synced();
                        }
                        Err(e) => {
                            if matches!(self.report(ServiceId::Trakt, &e), Failure::LoggedOut) {
                                return;
                            }
                            if let Some(server_id) = server_id {
                                push(&server_id, &item_id, true, &[ServiceId::Trakt]);
                                self.flush().await;
                            }
                        }
                    }
                });
            }
        }
        if services.is_empty() {
            return;
        }
        let Some(server_id) = server_id else {
            tracing::warn!("tracking: no server id, {} not synced", item.name);
            return;
        };
        push(
            &server_id,
            &item.id,
            direction == Direction::Watched,
            &services,
        );
        crate::runtime::spawn_detached(async move { self.flush().await });
    }

    /// After a successful scrobble stop: adds the earlier played episodes
    /// Trakt lacks, in one history call.
    async fn backfill_after_stop(&self, series_id: &str, upto: (u32, u32)) {
        let Some(session) = self.session() else {
            return;
        };
        // Trakt allows one write per second.
        tokio::time::sleep(TRAKT_GAP).await;
        let entries = self
            .trakt_backfill(&session, series_id, upto, &mut HashMap::new())
            .await;
        if entries.is_empty() {
            return;
        }
        let update = Update::HistoryBatch {
            direction: Direction::Watched,
            entries,
        };
        match self.service(ServiceId::Trakt).update(&update).await {
            Ok(_) => {}
            Err(e) => {
                self.report(ServiceId::Trakt, &e);
            }
        }
    }

    /// A whole season or series marked (un)watched: one queue row per
    /// service entry (the highest episode it covers when watched, the
    /// lowest when unwatched), and every covered episode for Trakt.
    async fn queue_bulk(
        &'static self,
        item: &BaseItem,
        direction: Direction,
        services: &[ServiceId],
        server_id: &str,
    ) -> Result<()> {
        let (series_id, season, series_name) = if item.item_type == "Series" {
            (item.id.clone(), None, item.name.clone())
        } else {
            let series_id = item.series_id.clone().context("season without a series")?;
            let season = u32::try_from(item.index_number.context("season without a number")?)?;
            (
                series_id,
                Some(season),
                item.series_name.clone().unwrap_or_default(),
            )
        };
        // AniBridge only matters for the mapping services; Trakt goes by
        // the episodes' own ids and never waits for it.
        let resolved = if services.iter().any(|id| id.uses_mapping()) {
            self.series_status(series_id.clone()).await?
        } else {
            Arc::new(Vec::new())
        };
        let covered: Vec<&EpisodeResolution> = resolved
            .iter()
            .filter(|r| season.is_none_or(|season| r.season == season))
            .collect();
        let trakt_episodes: Vec<String> = if services.contains(&ServiceId::Trakt) {
            let session = self.session().context("no session")?;
            session
                .client
                .series_episodes(&series_id, &session.user_id)
                .await?
                .into_iter()
                .filter(|e| {
                    let number = e.parent_index_number.and_then(|n| u32::try_from(n).ok());
                    season.is_none_or(|season| number == Some(season))
                })
                .map(|e| e.id)
                .collect()
        } else {
            Vec::new()
        };
        let mut wanted: HashMap<String, Vec<ServiceId>> = HashMap::new();
        for &id in services {
            if id == ServiceId::Trakt {
                for episode_id in &trakt_episodes {
                    wanted.entry(episode_id.clone()).or_default().push(id);
                }
            } else {
                for pick in entry_updates(&covered, id, direction) {
                    wanted
                        .entry(pick.episode_id.to_string())
                        .or_default()
                        .push(id);
                }
            }
        }
        if services.iter().any(|id| id.uses_mapping()) {
            let unmatched = covered
                .iter()
                .filter(|r| matches!(r.resolution, Resolution::Skipped { silent: false, .. }))
                .count();
            if unmatched > 0 {
                notify(format!(
                    "Tracking: {unmatched} episode{} of {series_name} aren't matched, skipped",
                    if unmatched == 1 { "" } else { "s" }
                ));
            }
        }
        let mut order = trakt_episodes;
        let listed: HashSet<String> = order.iter().cloned().collect();
        order.extend(
            covered
                .iter()
                .filter(|r| !listed.contains(&r.episode_id))
                .map(|r| r.episode_id.clone()),
        );
        for episode_id in &order {
            if let Some(ids) = wanted.get(episode_id) {
                push(server_id, episode_id, direction == Direction::Watched, ids);
            }
        }
        self.flush().await;
        Ok(())
    }

    /// Whether the queued Trakt rows go out now.
    fn trakt_due(&self) -> bool {
        let minutes = Settings::load()
            .unwrap_or_default()
            .tracking
            .trakt_sync_minutes;
        let since = self
            .last_trakt_send
            .lock()
            .ok()
            .and_then(|last| last.map(|at| at.elapsed()));
        sync_due(minutes, since)
    }

    /// Quit: sends the queued rows of every service within `budget`, Trakt's
    /// whatever the interval; no backfill, no library pass. Logs what went
    /// out and what is left. Nothing queued: no call, no wait.
    pub fn flush_on_quit(&'static self, budget: Duration) {
        self.begin_quit();
        let Some(session) = self.session() else {
            tracing::info!("tracking: quit sync skipped, no Emby session");
            return;
        };
        if session.server_id.is_none() {
            tracing::info!("tracking: quit sync skipped, the session has no server id");
            return;
        }
        let active = self.active();
        if active.is_empty() {
            tracing::info!("tracking: quit sync skipped, no service is logged in and enabled");
            return;
        }
        let Some(before) = self.queued_by_service(&session, &active) else {
            tracing::info!("tracking: quit sync skipped, the queue could not be read in 2 s");
            return;
        };
        if before.iter().all(|&(_, n)| n == 0) {
            tracing::info!(
                "tracking: quit sync, nothing queued (active: {})",
                keys(&active)
            );
            return;
        }
        if budget < MIN_QUIT_BUDGET {
            tracing::warn!(
                "tracking: quit sync skipped, no time left; {} go out at the next start",
                counts_text(&before)
            );
            return;
        }
        tracing::info!(
            "tracking: quit sync, {} queued, {:.0} s at most",
            counts_text(&before),
            budget.as_secs_f32()
        );
        let started = Instant::now();
        let finished =
            crate::runtime::block_on_timeout(self.flush_with(FlushKind::Quit), budget).is_some();
        let after = self
            .queued_by_service(&session, &active)
            .unwrap_or_else(|| before.clone());
        let text = sync_summary(&before, &after);
        let took = started.elapsed().as_secs_f32();
        let left = after.iter().any(|&(_, n)| n > 0);
        match (finished, left) {
            (true, false) => tracing::info!("tracking: quit sync finished in {took:.1} s: {text}"),
            (true, true) => tracing::info!(
                "tracking: quit sync finished in {took:.1} s: {text}; the rest goes out at the next start"
            ),
            (false, _) => tracing::warn!(
                "tracking: quit sync stopped after {took:.1} s: {text}; the rest goes out at the next start"
            ),
        }
    }

    /// Queued updates per active service, read within 2 s (GTK thread).
    fn queued_by_service(
        &self,
        session: &SessionRef,
        active: &[ServiceId],
    ) -> Option<Vec<(ServiceId, usize)>> {
        let session = session.clone();
        let pairs = crate::runtime::block_on_timeout(
            async move { queued_pairs(&session).await },
            Duration::from_secs(2),
        )?;
        Some(per_service(&pairs, active))
    }

    /// Sends the current server's queued rows in order; Trakt's only when due.
    async fn flush(&'static self) {
        self.flush_with(FlushKind::Regular).await;
    }

    async fn flush_with(&'static self, kind: FlushKind) {
        let _guard = self.flushing.lock().await;
        let Some(session) = self.session() else {
            return;
        };
        let Some(server_id) = session.server_id.clone() else {
            return;
        };
        let rows = tokio::task::spawn_blocking(move || {
            Db::open_default().and_then(|db| db.tracking_queue(&server_id))
        })
        .await;
        let rows = match rows {
            Ok(Ok(rows)) => rows,
            Ok(Err(e)) => {
                tracing::warn!("tracking queue unreadable: {e:#}");
                return;
            }
            Err(e) => {
                tracing::warn!("tracking queue task failed: {e}");
                return;
            }
        };
        let active = self.active();
        let interval_due = self.trakt_due();
        let minutes = Settings::load()
            .unwrap_or_default()
            .tracking
            .trakt_sync_minutes;
        let session_started = self.started_at.load(Ordering::SeqCst);
        let now = tokens::now();
        let quit = kind == FlushKind::Quit;
        let mut skips = Skips::default();
        let mut shows: HashMap<String, ShowIds> = HashMap::new();
        let mut deferred: Vec<TraktRow> = Vec::new();
        let mut stopped = false;
        let mut held = 0usize;
        let sent = !rows.is_empty();
        let mut touched = false;
        for row in rows {
            // Closing: a regular flush leaves the rest to the quit sync.
            if !quit && self.is_quitting() {
                stopped = true;
                break;
            }
            let trakt_due = trakt_part_due(
                kind,
                interval_due,
                minutes,
                row.created_at,
                session_started,
                now,
            );
            // Only Trakt left and not due: leave the row queued, no Emby call.
            let left = row_services(&row, &active);
            if !trakt_due && !left.is_empty() && left.iter().all(|&id| id == ServiceId::Trakt) {
                held += 1;
                continue;
            }
            let item = match session.client.item(&session.user_id, &row.item_id).await {
                Ok(item) => item,
                Err(e) => match item_failure(is_network(&e), http_status(&e)) {
                    ItemFailure::Offline => {
                        stopped = true;
                        break;
                    }
                    ItemFailure::SessionLost => {
                        tracing::warn!(
                            "tracking: Emby refused the session, the queue waits: {e:#}"
                        );
                        stopped = true;
                        break;
                    }
                    ItemFailure::Gone => {
                        tracing::warn!("tracking: item {} is gone, dropped: {e:#}", row.item_id);
                        drop_row(row.id);
                        continue;
                    }
                    ItemFailure::Failed => {
                        tracing::warn!("tracking: item {} unreadable, kept: {e:#}", row.item_id);
                        let state = RowState {
                            remaining: left,
                            stop: false,
                            failed: true,
                            trakt_due,
                        };
                        finish_row(&row, &row.item_id, &state);
                        continue;
                    }
                },
            };
            let mut state = RowState {
                remaining: left,
                stop: false,
                failed: false,
                trakt_due,
            };
            let entry = self
                .process_row(&session, &row, &item, &mut state, &mut skips, &mut shows)
                .await;
            let stop = state.stop;
            match entry {
                // The Trakt part of a row goes out with its neighbours in
                // one call; the row is settled after that.
                Some(entry) => deferred.push(TraktRow {
                    anchor: backfill_anchor(&item, row.watched),
                    row,
                    name: item.name.clone(),
                    state,
                    entry,
                }),
                None => finish_row(&row, &item.name, &state),
            }
            if stop {
                stopped = true;
                break;
            }
        }
        if held > 0 {
            tracing::info!("Trakt: {held} update(s) wait for the next send (interval or quit)");
        }
        // The quit has seconds: no backfill (a later flush or library pass adds those plays).
        let extra = if stopped || quit || self.is_quitting() {
            Vec::new()
        } else {
            self.backfill_for(&session, &deferred, &mut shows).await
        };
        let sending = !deferred.is_empty() && !stopped;
        let check = if quit {
            trakt::ListCheck::Stored
        } else {
            trakt::ListCheck::Fresh
        };
        self.send_trakt(deferred, extra, stopped, check).await;
        if sending && let Ok(mut last) = self.last_trakt_send.lock() {
            *last = Some(Instant::now());
        }
        // Library passes run at startup and on the interval, never while closing.
        if !stopped
            && !quit
            && !self.is_quitting()
            && active.contains(&ServiceId::Trakt)
            && self.library_due(kind == FlushKind::Startup)
        {
            if let Ok(mut last) = self.last_library_pass.lock() {
                *last = Some(Instant::now());
            }
            let report = self
                .library_pass(&session, Scan::Incremental, Caps::Automatic)
                .await;
            if report.sent > 0 || report.removed > 0 {
                self.invalidate_lists();
                touched = true;
            }
        }
        if sent {
            self.invalidate_lists();
            touched = true;
        }
        // Success or failure: the chips re-read what is really queued/sent.
        if touched {
            announce_synced();
        }
    }

    /// Whether the library mirror's automatic pass runs in this flush: the
    /// one-time first sync is done, and the Trakt interval has passed since
    /// the last pass (the startup sync forces it).
    fn library_due(&self, force: bool) -> bool {
        if !self.library_first_sync_done() {
            return false;
        }
        let minutes = Settings::load()
            .unwrap_or_default()
            .tracking
            .trakt_sync_minutes;
        let since = self
            .last_library_pass
            .lock()
            .ok()
            .and_then(|last| last.map(|at| at.elapsed()));
        force || sync_due(minutes, since)
    }

    /// Records in the library mirror that Trakt has the items (`Some`) or
    /// that they are no longer in its history (`None`). Skipped without a
    /// session or server id.
    fn mark_library(&self, item_ids: &[String], state: Option<TraktState>) {
        let Some(session) = self.session() else {
            return;
        };
        let Some(server_id) = session.server_id.as_deref() else {
            return;
        };
        let scope = LibraryScope {
            server_id,
            user_id: &session.user_id,
        };
        let result = Db::open_default().and_then(|db| match state {
            Some(state) => db.set_library_state(scope, item_ids, state, tokens::now()),
            None => item_ids
                .iter()
                .try_for_each(|id| db.forget_library_item(scope, id)),
        });
        if let Err(e) = result {
            tracing::warn!("library mirror not updated: {e:#}");
        }
    }

    /// Sends the deferred Trakt history entries, one call per run of rows
    /// with the same direction (so a watch followed by an unwatch of the
    /// same episode keeps its order), then settles the rows. After a failure
    /// the later runs stay queued.
    /// The backfill entries go out with the first run that adds.
    async fn send_trakt(
        &self,
        mut deferred: Vec<TraktRow>,
        mut extra: Vec<HistoryEntry>,
        mut ended: bool,
        check: trakt::ListCheck,
    ) {
        let mut last: Option<Instant> = None;
        let mut at = 0;
        while at < deferred.len() {
            let direction = deferred[at].direction();
            let end = at
                + deferred[at..]
                    .iter()
                    .take_while(|r| r.direction() == direction)
                    .count();
            if !ended {
                if let Some(sent) = last {
                    tokio::time::sleep(TRAKT_GAP.saturating_sub(sent.elapsed())).await;
                }
                let mut entries: Vec<HistoryEntry> =
                    deferred[at..end].iter().map(|r| r.entry.clone()).collect();
                if direction == Direction::Watched {
                    entries.append(&mut extra);
                }
                let count = entries.len();
                let result = self.trakt.send_history(direction, &entries, check).await;
                last = Some(Instant::now());
                match result {
                    Ok(outcome) => {
                        match &outcome {
                            Outcome::Skipped(reason) => {
                                tracing::info!("Trakt skipped {} episodes: {reason}", end - at);
                            }
                            Outcome::Done => {
                                let verb = match direction {
                                    Direction::Watched => "added",
                                    Direction::Unwatched => "removed",
                                };
                                tracing::info!("Trakt: {verb} {count} history entries");
                            }
                            Outcome::Unchanged => {
                                tracing::info!("Trakt: {count} already in the history");
                            }
                        }
                        if !matches!(outcome, Outcome::Skipped(_)) {
                            let ids: Vec<String> = deferred[at..end]
                                .iter()
                                .map(|r| r.row.item_id.clone())
                                .collect();
                            let state =
                                (direction == Direction::Watched).then_some(TraktState::OnTrakt);
                            self.mark_library(&ids, state);
                        }
                        for r in &mut deferred[at..end] {
                            r.state.remaining.retain(|&id| id != ServiceId::Trakt);
                        }
                    }
                    Err(e) => {
                        ended = true;
                        match self.report(ServiceId::Trakt, &e) {
                            Failure::LoggedOut => {
                                for r in &mut deferred[at..] {
                                    r.state.remaining.retain(|&id| id != ServiceId::Trakt);
                                }
                            }
                            Failure::Network | Failure::Unavailable => {}
                            Failure::Other => {
                                for r in &mut deferred[at..end] {
                                    r.state.failed = true;
                                }
                            }
                        }
                    }
                }
            }
            // Settled right away: a quit cut short later keeps this batch's result.
            for r in &deferred[at..end] {
                finish_row(&r.row, &r.name, &r.state);
            }
            at = end;
        }
    }

    /// The earlier played episodes Trakt lacks, for each series with an
    /// anchor among `deferred` (up to its latest episode there).
    async fn backfill_for(
        &self,
        session: &SessionRef,
        deferred: &[TraktRow],
        shows: &mut HashMap<String, ShowIds>,
    ) -> Vec<HistoryEntry> {
        let mut anchors: BTreeMap<&str, (u32, u32)> = BTreeMap::new();
        for (series_id, at) in deferred.iter().filter_map(|r| r.anchor.as_ref()) {
            let latest = anchors.entry(series_id).or_insert(*at);
            *latest = (*latest).max(*at);
        }
        let mut entries = Vec::new();
        for (series_id, upto) in anchors {
            entries.extend(self.trakt_backfill(session, series_id, upto, shows).await);
        }
        entries
    }

    /// Earlier played episodes of one series that Trakt lacks; empty when
    /// anything needed can't be read (the next watch tries again).
    async fn trakt_backfill(
        &self,
        session: &SessionRef,
        series_id: &str,
        upto: (u32, u32),
        shows: &mut HashMap<String, ShowIds>,
    ) -> Vec<HistoryEntry> {
        let read = async {
            let show = series_ids(session, series_id, shows).await?;
            let episodes = session
                .client
                .series_episodes_played(series_id, &session.user_id)
                .await?;
            let wanted: Vec<ShowIds> = backfill_candidates(upto, &episodes)
                .map(|e| ShowIds::from_provider_ids(&e.provider_ids))
                .collect();
            let Some(state) = self.trakt.show_state(&show, true, &wanted).await? else {
                return Ok(Vec::new());
            };
            Ok::<_, anyhow::Error>(backfill_entries(upto, &episodes, &show, &state))
        };
        match read.await {
            Ok(entries) => entries,
            Err(e) => {
                tracing::debug!("Trakt backfill of {series_id} skipped: {e:#}");
                Vec::new()
            }
        }
    }

    async fn process_row(
        &self,
        session: &SessionRef,
        row: &QueuedUpdate,
        item: &BaseItem,
        state: &mut RowState,
        skips: &mut Skips,
        shows: &mut HashMap<String, ShowIds>,
    ) -> Option<HistoryEntry> {
        let direction = if row.watched {
            Direction::Watched
        } else {
            Direction::Unwatched
        };
        let mapping_ids: Vec<ServiceId> = state
            .remaining
            .iter()
            .copied()
            .filter(|&id| id.uses_mapping() && !skips.skips(&row.item_id, id))
            .collect();
        if !mapping_ids.is_empty() {
            match self.resolution_for(session, item).await {
                Ok(Some(found)) => match found.resolution {
                    Resolution::Matched(target) => {
                        let update = Update::Progress {
                            target,
                            direction,
                            movie: item.item_type == "Movie",
                        };
                        for id in mapping_ids {
                            if state.stop {
                                break;
                            }
                            let result = self.service(id).update(&update).await;
                            self.settle(id, &row.item_id, result, state, skips);
                        }
                    }
                    Resolution::Skipped { silent, .. } => {
                        // A movie or a show AniBridge doesn't know at all (not
                        // anime) is only logged; a known show toasts the episode.
                        let known = match item.series_id.as_deref() {
                            _ if item.item_type == "Movie" => false,
                            Some(series_id) => self.series_known(session, series_id).await,
                            None => true,
                        };
                        if !silent && known {
                            notify(unmatched_text(item));
                        } else if !silent {
                            tracing::info!("{}: unknown to AniBridge, skipped", item.name);
                        }
                        state.remaining.retain(|id| !mapping_ids.contains(id));
                    }
                },
                Ok(None) => state.remaining.retain(|id| !mapping_ids.contains(id)),
                Err(e) if is_network(&e) => state.stop = true,
                Err(e) => {
                    tracing::warn!("tracking: resolving {} failed: {e:#}", item.name);
                    state.failed = true;
                }
            }
        }
        if state.stop || !state.trakt_due || !state.remaining.contains(&ServiceId::Trakt) {
            return None;
        }
        let Some(trakt_item) = TraktItem::from_item(item) else {
            state.remaining.retain(|&id| id != ServiceId::Trakt);
            return None;
        };
        let episode = if item.item_type == "Episode" {
            match show_episode(session, item, shows).await {
                Ok(episode) => episode,
                Err(e) if is_network(&e) => {
                    state.stop = true;
                    return None;
                }
                Err(e) => {
                    tracing::warn!("tracking: show of {} unreadable: {e:#}", item.name);
                    state.failed = true;
                    return None;
                }
            }
        } else {
            None
        };
        Some(HistoryEntry {
            item: trakt_item,
            watched_at: Some(row.created_at),
            episode,
        })
    }

    /// Applies one service's result to the row.
    fn settle(
        &self,
        id: ServiceId,
        item_id: &str,
        result: Result<Outcome>,
        state: &mut RowState,
        skips: &mut Skips,
    ) {
        match result {
            Ok(Outcome::Done | Outcome::Unchanged) => state.remaining.retain(|&s| s != id),
            Ok(Outcome::Skipped(reason)) => {
                tracing::info!("{} skipped {item_id}: {reason}", id.label());
                state.remaining.retain(|&s| s != id);
            }
            Err(e) => match self.report(id, &e) {
                Failure::LoggedOut => state.remaining.retain(|&s| s != id),
                Failure::Network => state.stop = true,
                Failure::Unavailable => {
                    skips.down.insert(id);
                }
                Failure::Other => {
                    skips.items.insert((item_id.to_string(), id));
                    state.failed = true;
                }
            },
        }
    }

    /// Logs and (once per session per service) toasts a failure.
    fn report(&self, id: ServiceId, error: &anyhow::Error) -> Failure {
        if error.chain().any(|c| c.is::<LoggedOut>()) {
            notify(format!(
                "Logged out of {}: log in again in Preferences → Tracking",
                id.label()
            ));
            return Failure::LoggedOut;
        }
        if is_network(error) {
            tracing::debug!("{}: {error:#}", id.label());
            return Failure::Network;
        }
        if is_transient(error) {
            tracing::info!(
                "{} unavailable, updates kept for later: {error:#}",
                id.label()
            );
            return Failure::Unavailable;
        }
        tracing::warn!("{} sync failed: {error:#}", id.label());
        let first = self.warned.lock().is_ok_and(|mut w| w.insert(id));
        if first {
            notify(format!("{} sync failed: {error}", id.label()));
        }
        Failure::Other
    }

    /// The mapping for one episode or movie: the cached series resolution
    /// when there is one, else resolved on its own.
    async fn resolution_for(
        &self,
        session: &SessionRef,
        item: &BaseItem,
    ) -> Result<Option<EpisodeResolution>> {
        if let Some(series_id) = &item.series_id {
            let cached = self
                .cache
                .lock()
                .ok()
                .and_then(|c| c.get(series_id).cloned());
            if let Some(found) =
                cached.and_then(|c| c.iter().find(|r| r.episode_id == item.id).cloned())
            {
                return Ok(Some(found));
            }
        }
        let index = mapping::index().await?;
        resolve::resolve_item(&session.client, &session.user_id, item, &index).await
    }

    /// Series page: resolves (cached per series id for this run) — needs the session.
    pub async fn series_status(
        &'static self,
        series_id: String,
    ) -> Result<Arc<Vec<EpisodeResolution>>> {
        let cached = self
            .cache
            .lock()
            .ok()
            .and_then(|c| c.get(&series_id).cloned());
        if let Some(cached) = cached {
            return Ok(cached);
        }
        let session = self.session().context("no session")?;
        let index = mapping::index().await?;
        let resolved = Arc::new(
            resolve::resolve_series(&session.client, &session.user_id, &series_id, &index).await?,
        );
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(series_id, resolved.clone());
        }
        Ok(resolved)
    }

    /// Drops the cache (after a logout/login).
    pub fn clear_cache(&self) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.clear();
        }
        if let Ok(mut ids) = self.show_ids.lock() {
            ids.clear();
        }
        self.invalidate_lists();
    }

    /// Fetches fresh tracking state from online for one series and syncs the
    /// local caches and `library_watched` table in `overrides.db`.
    pub async fn sync_series_now(&'static self, series_id: String) -> Result<String> {
        let session = self.session().context("no Emby session")?;
        let active = self.active();
        if active.is_empty() {
            anyhow::bail!("No tracking service is logged in and enabled");
        }
        if let Ok(mut cache) = self.cache.lock() {
            cache.remove(&series_id);
        }
        if let Ok(mut ids) = self.show_ids.lock() {
            ids.remove(&series_id);
        }
        self.invalidate_lists();

        let mut summary = String::from("Tracking refreshed from online");
        if active.contains(&ServiceId::Trakt) {
            let series = session.client.item(&session.user_id, &series_id).await?;
            let show = ShowIds::from_provider_ids(&series.provider_ids);
            if let Ok(mut known) = self.show_ids.lock() {
                known.insert(series_id.clone(), show.clone());
            }
            let state = if show.tvdb.is_some() || show.tmdb.is_some() || show.imdb.is_some() {
                self.trakt.refresh_show(&show).await?
            } else {
                None
            };
            let episodes = session
                .client
                .series_episodes(&series_id, &session.user_id)
                .await?;
            if let Some(server_id) = session.server_id.clone() {
                let (on_trakt, pending) =
                    sync_series_library_db(server_id, session.user_id.clone(), episodes, state)
                        .await?;
                summary = format!(
                    "Synced {} with Trakt: {on_trakt} watched, {pending} pending",
                    series.name
                );
            }
        }
        announce_synced();
        Ok(summary)
    }

    /// The sync markers read the services again next time.
    fn invalidate_lists(&self) {
        if let Ok(mut lists) = self.lists.lock() {
            lists.clear();
            self.lists_epoch.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The sync markers of some episodes of one series (the items need
    /// their `ProviderIds`), by episode id: a chip per logged-in, enabled
    /// service. One read per distinct entry (AniList batches them), cached
    /// until the next flush that sent something. Trakt's chip never waits
    /// for AniBridge; only the MAL / AniList / Kitsu chips do.
    pub async fn episode_markers(
        &'static self,
        series_id: &str,
        series_name: &str,
        episodes: &[BaseItem],
    ) -> Result<HashMap<String, Vec<Chip>>> {
        let active = self.active();
        if active.is_empty() {
            return Ok(HashMap::new());
        }
        let session = self.session().context("no session")?;
        let queued = queued_pairs(&session).await;
        let resolved = if active.iter().any(|id| id.uses_mapping()) {
            match self.series_status(series_id.to_string()).await {
                // A show AniBridge doesn't know at all gets no mapping chips
                // (a non-anime show would show "not matched" on every episode).
                Ok(resolved) if show_known(&resolved) => Some(resolved),
                Ok(_) => None,
                Err(e) => {
                    tracing::debug!("sync markers: {series_id} not resolved: {e:#}");
                    None
                }
            }
        } else {
            None
        };
        let resolution_of = |episode_id: &str| {
            resolved
                .as_ref()
                .and_then(|all| all.iter().find(|r| r.episode_id == episode_id))
        };

        let mut reads: HashMap<ServiceId, std::result::Result<HashMap<u32, EntryInfo>, String>> =
            HashMap::new();
        for &id in active.iter().filter(|id| id.uses_mapping()) {
            let mut entries: BTreeMap<u32, EntryKey> = BTreeMap::new();
            for r in episodes.iter().filter_map(|e| resolution_of(&e.id)) {
                if let Resolution::Matched(found) = &r.resolution
                    && let Some(target) = target_of(id, found)
                {
                    entries.entry(target.id).or_insert(EntryKey {
                        id: target.id,
                        anilist: found.anilist.map(|a| a.id),
                    });
                }
            }
            if entries.is_empty() {
                // Nothing to read, but the unmatched episodes still get
                // their chip (the details page asks for one episode).
                reads.insert(id, Ok(HashMap::new()));
                continue;
            }
            let read = self
                .read_entries(id, entries.into_values().collect())
                .await
                .map_err(|e| self.read_failure(id, &e));
            reads.insert(id, read);
        }
        let trakt = if active.contains(&ServiceId::Trakt) {
            // The same ids the chips look up below.
            let wanted: Vec<ShowIds> = episodes
                .iter()
                .map(|e| ShowIds::from_provider_ids(&e.provider_ids))
                .collect();
            Some(self.trakt_read(&session, series_id, &wanted).await)
        } else {
            None
        };

        let mut markers = HashMap::new();
        for episode in episodes {
            let mut chips = Vec::new();
            for id in markers::ORDER.into_iter().filter(|id| active.contains(id)) {
                let pending = queued.contains(&(episode.id.clone(), id));
                let chip = if id == ServiceId::Trakt {
                    let Some(outcome) = &trakt else {
                        continue;
                    };
                    let read = match outcome {
                        TraktOutcome::NoIds => TraktRead::NoIds,
                        TraktOutcome::Unknown => TraktRead::Unknown,
                        TraktOutcome::Failed(why) => TraktRead::Failed(why),
                        TraktOutcome::Show(state) => TraktRead::Show(state),
                    };
                    let number = |n: Option<i32>| n.and_then(|n| u32::try_from(n).ok());
                    markers::trakt_chip(
                        series_name,
                        number(episode.parent_index_number).unwrap_or(0),
                        number(episode.index_number).unwrap_or(0),
                        pending,
                        read,
                        &ShowIds::from_provider_ids(&episode.provider_ids),
                        episode_count(episode),
                    )
                } else {
                    let (Some(resolution), Some(read)) =
                        (resolution_of(&episode.id), reads.get(&id))
                    else {
                        continue;
                    };
                    let read = match read {
                        Ok(entries) => Read::Entries(entries),
                        Err(why) => Read::Failed(why),
                    };
                    markers::mapping_chip(id, &resolution.resolution, pending, read)
                };
                chips.push(chip);
            }
            markers.insert(episode.id.clone(), chips);
        }
        Ok(markers)
    }

    /// The sync markers of one movie (it needs its `ProviderIds`): Trakt's
    /// watched-or-not, and MAL / AniList / Kitsu only when AniBridge knows
    /// the movie (an anime movie); most movies aren't, and get no chip.
    pub async fn movie_markers(&'static self, movie: &BaseItem) -> Result<Vec<Chip>> {
        let active = self.active();
        if active.is_empty() {
            return Ok(Vec::new());
        }
        let session = self.session().context("no session")?;
        let queued = queued_pairs(&session).await;
        let ids = ShowIds::from_provider_ids(&movie.provider_ids);
        let matched = if active.iter().any(|id| id.uses_mapping()) {
            match mapping::index().await {
                Ok(index) => match resolve::resolve_movie(&index, &ids) {
                    Resolution::Matched(found) => Some(found),
                    Resolution::Skipped { .. } => None,
                },
                Err(e) => {
                    tracing::debug!("sync markers: movie {} not resolved: {e:#}", movie.id);
                    None
                }
            }
        } else {
            None
        };
        let mut chips = Vec::new();
        for id in markers::ORDER.into_iter().filter(|id| active.contains(id)) {
            let pending = queued.contains(&(movie.id.clone(), id));
            if id == ServiceId::Trakt {
                let list = self.service(ServiceId::Trakt).watched_movies().await;
                let read = match &list {
                    Ok(list) => MovieRead::List(list),
                    Err(e) => {
                        let why = self.read_failure(ServiceId::Trakt, e);
                        chips.push(markers::trakt_movie_chip(
                            &movie.name,
                            pending,
                            MovieRead::Failed(&why),
                            &ids,
                        ));
                        continue;
                    }
                };
                chips.push(markers::trakt_movie_chip(&movie.name, pending, read, &ids));
                continue;
            }
            let Some(found) = &matched else {
                continue;
            };
            let Some(target) = target_of(id, found) else {
                continue;
            };
            let key = EntryKey {
                id: target.id,
                anilist: found.anilist.map(|a| a.id),
            };
            let read = self
                .read_entries(id, vec![key])
                .await
                .map_err(|e| self.read_failure(id, &e));
            let read = match &read {
                Ok(entries) => Read::Entries(entries),
                Err(why) => Read::Failed(why),
            };
            chips.push(markers::mapping_chip_for(
                id,
                &Resolution::Matched(found.clone()),
                pending,
                read,
                true,
            ));
        }
        Ok(chips)
    }

    /// Whether AniBridge knows the show of an episode (the series resolution
    /// is cached); `true` when that can't be told, so a skip still shows.
    async fn series_known(&self, session: &SessionRef, series_id: &str) -> bool {
        let cached = self
            .cache
            .lock()
            .ok()
            .and_then(|c| c.get(series_id).cloned());
        if let Some(cached) = cached {
            return show_known(&cached);
        }
        let resolved = async {
            let index = mapping::index().await?;
            resolve::resolve_series(&session.client, &session.user_id, series_id, &index).await
        }
        .await;
        match resolved {
            Ok(resolved) => {
                let known = show_known(&resolved);
                if let Ok(mut cache) = self.cache.lock() {
                    cache.insert(series_id.to_string(), Arc::new(resolved));
                }
                known
            }
            Err(e) => {
                tracing::debug!("tracking: {series_id} not resolved: {e:#}");
                true
            }
        }
    }

    /// The entries of one mapping service: from the session's copy where
    /// there is one, the rest in one read.
    async fn read_entries(
        &self,
        id: ServiceId,
        keys: Vec<EntryKey>,
    ) -> Result<HashMap<u32, EntryInfo>> {
        let mut found = HashMap::new();
        let mut missing = Vec::new();
        let epoch = self.lists_epoch.load(Ordering::SeqCst);
        if let Ok(lists) = self.lists.lock() {
            for key in keys {
                match lists.get(&(id, key.id)) {
                    Some(info) => {
                        found.insert(key.id, info.clone());
                    }
                    None => missing.push(key),
                }
            }
        }
        if !missing.is_empty() {
            let fetched = self.service(id).entries(&missing).await?;
            store_if_current(&self.lists, &self.lists_epoch, epoch, id, &fetched);
            found.extend(fetched);
        }
        Ok(found)
    }

    /// Trakt's watched list for the series (its ids are read once).
    /// `episodes`: the ids the caller will look up (see `Trakt::show_state`).
    async fn trakt_read(
        &self,
        session: &SessionRef,
        series_id: &str,
        episodes: &[ShowIds],
    ) -> TraktOutcome {
        let cached = self
            .show_ids
            .lock()
            .ok()
            .and_then(|ids| ids.get(series_id).cloned());
        let ids = match cached {
            Some(ids) => ids,
            None => match session.client.item(&session.user_id, series_id).await {
                Ok(series) => {
                    let ids = ShowIds::from_provider_ids(&series.provider_ids);
                    if let Ok(mut known) = self.show_ids.lock() {
                        known.insert(series_id.to_string(), ids.clone());
                    }
                    ids
                }
                Err(e) => return TraktOutcome::Failed(self.read_failure(ServiceId::Trakt, &e)),
            },
        };
        if ids.tvdb.is_none() && ids.tmdb.is_none() && ids.imdb.is_none() {
            return TraktOutcome::NoIds;
        }
        match self.trakt.show_state(&ids, false, episodes).await {
            Ok(Some(state)) => TraktOutcome::Show(state),
            Ok(None) => TraktOutcome::Unknown,
            Err(e) => TraktOutcome::Failed(self.read_failure(ServiceId::Trakt, &e)),
        }
    }

    /// A short reason for a chip's tooltip; a lost login is reported as usual.
    fn read_failure(&self, id: ServiceId, error: &anyhow::Error) -> String {
        if error.chain().any(|c| c.is::<LoggedOut>()) {
            self.report(id, error);
            return "logged out".to_string();
        }
        if is_network(error) {
            return "offline".to_string();
        }
        tracing::debug!("{} marker read failed: {error:#}", id.label());
        error.to_string().chars().take(80).collect()
    }
}

/// Syncs `library_watched` in `overrides.db` for one series against Trakt's
/// freshly-fetched `ShowState`, returning `(on_trakt, pending)` counts.
async fn sync_series_library_db(
    server_id: String,
    user_id: String,
    episodes: Vec<BaseItem>,
    state: Option<trakt::ShowState>,
) -> Result<(usize, usize)> {
    tokio::task::spawn_blocking(move || {
        let mut played_rows = Vec::new();
        let mut on_trakt = Vec::new();
        let mut pending = Vec::new();
        let mut no_ids = Vec::new();
        let mut forget = Vec::new();

        for episode in &episodes {
            let played = episode.user_data.as_ref().is_some_and(|d| d.played);
            if !played {
                forget.push(episode.id.clone());
                continue;
            }
            played_rows.push(PlayedRow {
                item_id: episode.id.clone(),
                series_id: episode.series_id.clone(),
                played_at: last_played(episode),
            });
            let ids = ShowIds::from_provider_ids(&episode.provider_ids);
            let watched = state
                .as_ref()
                .and_then(|s| s.episode_watched(&ids, episode_count(episode)));
            match watched {
                Some(true) => on_trakt.push(episode.id.clone()),
                Some(false) => pending.push(episode.id.clone()),
                None if state.is_some() => no_ids.push(episode.id.clone()),
                None => pending.push(episode.id.clone()),
            }
        }

        let now = tokens::now();
        let db = Db::open_default()?;
        let scope = LibraryScope {
            server_id: &server_id,
            user_id: &user_id,
        };
        db.record_played(scope, &played_rows, now)?;
        db.set_library_state(scope, &on_trakt, TraktState::OnTrakt, now)?;
        db.set_library_state(scope, &pending, TraktState::Pending, now)?;
        db.set_library_state(scope, &no_ids, TraktState::NoIds, now)?;
        for id in &forget {
            db.forget_library_item(scope, id)?;
        }
        Ok((on_trakt.len(), pending.len()))
    })
    .await
    .context("series library sync task failed")?
}

/// How many episodes the item covers (a file can hold `S01E01-E02`).
fn episode_count(item: &BaseItem) -> u32 {
    match (item.index_number, item.index_number_end) {
        (Some(first), Some(last)) if last > first => u32::try_from(last - first + 1).unwrap_or(1),
        _ => 1,
    }
}

/// The series' external ids (read once per `shows`).
async fn series_ids(
    session: &SessionRef,
    series_id: &str,
    shows: &mut HashMap<String, ShowIds>,
) -> Result<ShowIds> {
    if let Some(ids) = shows.get(series_id) {
        return Ok(ids.clone());
    }
    let series = session.client.item(&session.user_id, series_id).await?;
    let ids = ShowIds::from_provider_ids(&series.provider_ids);
    shows.insert(series_id.to_string(), ids.clone());
    Ok(ids)
}

/// The series and (season, number) an episode that was watched anchors the
/// Trakt backfill at; `None` for movies, specials and unwatching.
fn backfill_anchor(item: &BaseItem, watched: bool) -> Option<(String, (u32, u32))> {
    if !watched || item.item_type != "Episode" {
        return None;
    }
    Some((item.series_id.clone()?, position(item)?))
}

/// (season, number) of a regular-season episode.
fn position(item: &BaseItem) -> Option<(u32, u32)> {
    let season = u32::try_from(item.parent_index_number?)
        .ok()
        .filter(|season| *season >= 1)?;
    Some((season, u32::try_from(item.index_number?).ok()?))
}

/// The episodes a backfill considers: before `upto` and played in Emby.
fn backfill_candidates(upto: (u32, u32), episodes: &[BaseItem]) -> impl Iterator<Item = &BaseItem> {
    episodes
        .iter()
        .filter(move |e| position(e).is_some_and(|at| at < upto))
        .filter(|e| e.user_data.as_ref().is_some_and(|data| data.played))
}

/// The episodes before `upto` that Emby marks played and Trakt doesn't list:
/// only ones Trakt's numbering can translate (by their ids), so a backfill
/// never adds a duplicate. Played at Emby's `LastPlayedDate`, else at the
/// release date. Only adds.
fn backfill_entries(
    upto: (u32, u32),
    episodes: &[BaseItem],
    show: &ShowIds,
    state: &trakt::ShowState,
) -> Vec<HistoryEntry> {
    backfill_candidates(upto, episodes)
        .filter_map(|e| {
            let item = TraktItem::from_item(e)?;
            let ids = ShowIds::from_provider_ids(&e.provider_ids);
            let count = episode_count(e);
            (state.episode_watched(&ids, count) == Some(false)).then(|| HistoryEntry {
                item,
                watched_at: last_played(e),
                episode: Some(ShowEpisode {
                    show: show.clone(),
                    ids,
                    count,
                }),
            })
        })
        .collect()
}

/// When Emby says the item was last played (unix seconds).
fn last_played(item: &BaseItem) -> Option<i64> {
    item.user_data
        .as_ref()
        .and_then(|data| data.last_played_date.as_deref())
        .and_then(|text| gtk::glib::DateTime::from_iso8601(text, None).ok())
        .map(|date| date.to_unix())
}

/// The episode as Trakt's watched list wants it: the series' ids and the
/// episode's own (Trakt numbers differently, so ids translate it); `None`
/// without a series.
async fn show_episode(
    session: &SessionRef,
    item: &BaseItem,
    shows: &mut HashMap<String, ShowIds>,
) -> Result<Option<ShowEpisode>> {
    let Some(series_id) = item.series_id.as_deref() else {
        return Ok(None);
    };
    let show = series_ids(session, series_id, shows).await?;
    Ok(Some(ShowEpisode {
        show,
        ids: ShowIds::from_provider_ids(&item.provider_ids),
        count: episode_count(item),
    }))
}

/// How often the retry loop ticks: the Trakt interval, at most 15 minutes.
fn tick_every(trakt_sync_minutes: u32) -> Duration {
    let minutes = match trakt_sync_minutes {
        0 => TICK_MAX_MINUTES,
        m => m.min(TICK_MAX_MINUTES),
    };
    Duration::from_secs(u64::from(minutes) * 60)
}

/// Whether queued Trakt rows are due: never at 0 (quit only), else once the
/// interval has passed since the last send (or none was sent yet).
fn sync_due(minutes: u32, since_last: Option<Duration>) -> bool {
    if minutes == 0 {
        return false;
    }
    since_last.is_none_or(|d| d >= Duration::from_secs(u64::from(minutes) * 60))
}

/// Whether a row's Trakt part goes out in this flush. Startup and quit send
/// every row. A regular flush sends when the interval is due, and always for
/// a row left from an earlier run, so "Only when quitting" never holds a row
/// past the next start; with that setting a row is also due once it has
/// waited `QUIT_ONLY_MAX_HOLD`.
fn trakt_part_due(
    kind: FlushKind,
    interval_due: bool,
    minutes: u32,
    created_at: i64,
    session_started: i64,
    now: i64,
) -> bool {
    match kind {
        FlushKind::Startup | FlushKind::Quit => true,
        FlushKind::Regular => {
            interval_due
                || created_at < session_started
                || (minutes == 0 && now.saturating_sub(created_at) >= QUIT_ONLY_MAX_HOLD)
        }
    }
}

/// What a failed Emby read of a queued item means for its row.
fn item_failure(network: bool, status: Option<u16>) -> ItemFailure {
    if network {
        return ItemFailure::Offline;
    }
    match status {
        Some(401 | 403) => ItemFailure::SessionLost,
        Some(404) => ItemFailure::Gone,
        _ => ItemFailure::Failed,
    }
}

/// Queued updates per service, in `active`'s order.
fn per_service(
    pairs: &HashSet<(String, ServiceId)>,
    active: &[ServiceId],
) -> Vec<(ServiceId, usize)> {
    active
        .iter()
        .map(|&id| (id, pairs.iter().filter(|(_, s)| *s == id).count()))
        .collect()
}

/// The non-zero counts as "mal 1, trakt 2", or "none".
fn counts_text(counts: &[(ServiceId, usize)]) -> String {
    let parts: Vec<String> = counts
        .iter()
        .filter(|&&(_, n)| n > 0)
        .map(|(id, n)| format!("{} {n}", id.key()))
        .collect();
    if parts.is_empty() {
        "none".to_string()
    } else {
        parts.join(", ")
    }
}

/// "sent: …; still queued: …" from the per-service counts before and after
/// a sync.
fn sync_summary(before: &[(ServiceId, usize)], after: &[(ServiceId, usize)]) -> String {
    let sent: Vec<(ServiceId, usize)> = before
        .iter()
        .map(|&(id, n)| {
            let left = after.iter().find(|&&(a, _)| a == id).map_or(0, |&(_, m)| m);
            (id, n.saturating_sub(left))
        })
        .collect();
    format!(
        "sent: {}; still queued: {}",
        counts_text(&sent),
        counts_text(after)
    )
}

/// The quit sync's time: `QUIT_BUDGET` for a window the user closed; after a
/// termination signal what is left of `deadline`, less `QUIT_MARGIN`.
pub fn quit_budget(since_signal: Option<Duration>, deadline: Duration) -> Duration {
    match since_signal {
        None => QUIT_BUDGET,
        Some(elapsed) => deadline
            .saturating_sub(elapsed)
            .saturating_sub(QUIT_MARGIN)
            .min(QUIT_BUDGET),
    }
}

/// Drops a settled queue row, or saves what is left of it (a row that
/// keeps failing is dropped after `MAX_ATTEMPTS`).
fn finish_row(row: &QueuedUpdate, name: &str, state: &RowState) {
    let attempts = row.attempts + i64::from(state.failed);
    if state.remaining.is_empty() {
        drop_row(row.id);
    } else if attempts >= MAX_ATTEMPTS {
        tracing::warn!("tracking: giving up on {name} after {attempts} attempts");
        drop_row(row.id);
    } else {
        let left = keys(&state.remaining);
        if let Err(e) =
            Db::open_default().and_then(|db| db.update_tracking(row.id, &left, attempts))
        {
            tracing::warn!("tracking queue update failed: {e:#}");
        }
    }
}

/// What reading a show's progress on Trakt came to.
enum TraktOutcome {
    NoIds,
    Unknown,
    Failed(String),
    Show(trakt::ShowState),
}

/// (episode id, service) of every queued update on the current server.
async fn queued_pairs(session: &SessionRef) -> HashSet<(String, ServiceId)> {
    let Some(server_id) = session.server_id.clone() else {
        return HashSet::new();
    };
    let rows = tokio::task::spawn_blocking(move || {
        Db::open_default().and_then(|db| db.tracking_queue(&server_id))
    })
    .await;
    let Ok(Ok(rows)) = rows else {
        return HashSet::new();
    };
    rows.iter()
        .flat_map(|row| {
            row.services
                .split(',')
                .filter_map(ServiceId::from_key)
                .map(|id| (row.item_id.clone(), id))
        })
        .collect()
}

fn keys(ids: &[ServiceId]) -> String {
    ids.iter().map(|id| id.key()).collect::<Vec<_>>().join(",")
}

/// The row's services that are still logged in and enabled.
fn row_services(row: &QueuedUpdate, active: &[ServiceId]) -> Vec<ServiceId> {
    row.services
        .split(',')
        .filter_map(ServiceId::from_key)
        .filter(|id| active.contains(id))
        .collect()
}

/// Writes a queue row now (sqlite on the caller's thread, so it survives
/// an immediate quit).
fn push(server_id: &str, item_id: &str, watched: bool, services: &[ServiceId]) {
    let result = Db::open_default().and_then(|db| {
        db.push_tracking(server_id, item_id, watched, &keys(services), tokens::now())
    });
    if let Err(e) = result {
        tracing::warn!("tracking queue write failed: {e:#}");
    }
}

fn drop_row(id: i64) {
    if let Err(e) = Db::open_default().and_then(|db| db.delete_tracking(id)) {
        tracing::warn!("tracking queue delete failed: {e:#}");
    }
}

fn unmatched_text(item: &BaseItem) -> String {
    if item.item_type == "Movie" {
        return format!("Tracking: {} isn't matched, skipped", item.name);
    }
    format!(
        "Tracking: {} S{}E{} isn't matched, skipped",
        item.series_name.as_deref().unwrap_or(&item.name),
        item.parent_index_number.unwrap_or_default(),
        item.index_number.unwrap_or_default(),
    )
}

/// What a service entry's target is for a match (Kitsu goes by MAL's, else
/// AniList's with a tagged id, see `KITSU_ANILIST_TAG`).
pub(super) fn target_of(id: ServiceId, found: &Match) -> Option<Target> {
    match id {
        ServiceId::Mal => found.mal,
        ServiceId::Kitsu => found.mal.or_else(|| {
            found.anilist.map(|t| Target {
                id: t.id | KITSU_ANILIST_TAG,
                ..t
            })
        }),
        ServiceId::AniList => found.anilist,
        ServiceId::Trakt => None,
    }
}

/// The episode that stands for one service entry in a bulk change.
#[derive(Debug, PartialEq, Eq)]
struct EntryUpdate<'a> {
    entry: u32,
    /// The episode number inside the entry.
    episode: u32,
    episode_id: &'a str,
}

/// Groups the matched episodes by the entry they land on: the highest
/// episode of each when marking watched (the list rules lift the progress
/// to it), the lowest when marking unwatched (progress becomes one less).
fn entry_updates<'a>(
    covered: &[&'a EpisodeResolution],
    id: ServiceId,
    direction: Direction,
) -> Vec<EntryUpdate<'a>> {
    let mut picks: BTreeMap<u32, EntryUpdate<'a>> = BTreeMap::new();
    for r in covered {
        let Resolution::Matched(found) = &r.resolution else {
            continue;
        };
        let Some(target) = target_of(id, found) else {
            continue;
        };
        let better = |old: &EntryUpdate| match direction {
            Direction::Watched => target.episode > old.episode,
            Direction::Unwatched => target.episode < old.episode,
        };
        if picks.get(&target.id).is_none_or(better) {
            picks.insert(
                target.id,
                EntryUpdate {
                    entry: target.id,
                    episode: target.episode,
                    episode_id: &r.episode_id,
                },
            );
        }
    }
    picks.into_values().collect()
}

fn route_text(route: Route) -> &'static str {
    match route {
        Route::SeasonAniDb | Route::SeriesIds | Route::ItemIds | Route::MovieLookup => "item IDs",
        Route::TvdbLookup => "TVDB lookup",
        Route::TmdbLookup => "TMDB lookup",
    }
}

/// "E5", "E13–E24" for sorted episode numbers, contiguous runs joined.
fn episode_runs(numbers: &[u32]) -> String {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &n in numbers {
        match runs.last_mut() {
            Some((_, end)) if n <= *end + 1 => *end = n.max(*end),
            _ => runs.push((n, n)),
        }
    }
    runs.iter()
        .map(|&(start, end)| {
            if start == end {
                format!("E{start}")
            } else {
                format!("E{start}–E{end}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether AniBridge knows the show: some episode resolves, or an id on its
/// items points into AniBridge (a season id it rejected as another show's).
/// A non-anime show is unknown: it gets no mapping chips, status line or
/// skip toasts. Pure, tested.
pub fn show_known(resolved: &[EpisodeResolution]) -> bool {
    resolved.iter().any(|r| match &r.resolution {
        Resolution::Matched(_) => true,
        Resolution::Skipped {
            suspect_season_anidb,
            ..
        } => suspect_season_anidb.is_some(),
    })
}

/// "Tracking: MAL ✓ · AniList ✓ (item IDs) · S3 E13–E24 not matched"; `None`
/// when no mapping service is active or AniBridge doesn't know the show.
/// Pure, tested.
pub fn status_line(resolved: &[EpisodeResolution], active: &[ServiceId]) -> Option<String> {
    let mapping: Vec<ServiceId> = active
        .iter()
        .copied()
        .filter(|id| id.uses_mapping())
        .collect();
    if mapping.is_empty() {
        return None;
    }
    if !show_known(resolved) {
        return None;
    }
    let regular: Vec<&EpisodeResolution> = resolved.iter().filter(|r| r.season >= 1).collect();
    if regular.is_empty() {
        return None;
    }
    let matches: Vec<&Match> = regular
        .iter()
        .filter_map(|r| match &r.resolution {
            Resolution::Matched(found) => Some(found),
            Resolution::Skipped { .. } => None,
        })
        .collect();
    if matches.is_empty() {
        return Some("Tracking: not matched".to_string());
    }
    let hit: Vec<bool> = mapping
        .iter()
        .map(|&id| matches.iter().any(|found| target_of(id, found).is_some()))
        .collect();
    let route = matches
        .iter()
        .find(|found| mapping.iter().any(|&id| target_of(id, found).is_some()))
        .map(|found| route_text(found.route));
    let last_hit = hit.iter().rposition(|&hit| hit);
    let mut parts: Vec<String> = Vec::new();
    for (at, &id) in mapping.iter().enumerate() {
        parts.push(match (hit[at], route) {
            (true, Some(route)) if Some(at) == last_hit => {
                format!("{} ✓ ({route})", id.short())
            }
            (true, _) => format!("{} ✓", id.short()),
            (false, _) => format!("{} ✗", id.short()),
        });
    }
    let mut missing: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for r in &regular {
        if matches!(r.resolution, Resolution::Skipped { silent: false, .. }) {
            missing.entry(r.season).or_default().push(r.episode);
        }
    }
    for (season, mut numbers) in missing {
        numbers.sort_unstable();
        numbers.dedup();
        parts.push(format!("S{season} {} not matched", episode_runs(&numbers)));
    }
    let mut suspects: BTreeMap<u32, u32> = BTreeMap::new();
    for r in &regular {
        let suspect = match &r.resolution {
            Resolution::Matched(found) => found.suspect_season_anidb,
            Resolution::Skipped {
                suspect_season_anidb,
                ..
            } => *suspect_season_anidb,
        };
        if let Some(anidb) = suspect {
            suspects.entry(r.season).or_insert(anidb);
        }
    }
    for (season, anidb) in suspects {
        parts.push(format!("S{season} AniDB {anidb} ignored"));
    }
    Some(format!("Tracking: {}", parts.join(" · ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn services_listeners_run_until_they_return_false() {
        use std::cell::Cell;
        use std::rc::Rc;

        let kept = Rc::new(Cell::new(0));
        let gone = Rc::new(Cell::new(0));
        let added = Rc::new(Cell::new(0));
        on_services_changed({
            let kept = kept.clone();
            move || {
                kept.set(kept.get() + 1);
                true
            }
        });
        on_services_changed({
            let (gone, added) = (gone.clone(), added.clone());
            move || {
                gone.set(gone.get() + 1);
                // Registering from inside a run must not panic on the borrowed list.
                let added = added.clone();
                on_services_changed(move || {
                    added.set(added.get() + 1);
                    true
                });
                false
            }
        });
        run_services_listeners();
        run_services_listeners();
        assert_eq!((kept.get(), gone.get(), added.get()), (2, 1, 1));
    }

    #[test]
    fn stale_read_is_not_cached_after_invalidation() {
        let lists = Mutex::new(HashMap::new());
        let epoch = AtomicU64::new(0);
        let info = EntryInfo {
            title: "x".into(),
            entry: None,
            total: None,
            airing: false,
        };
        let fetched = HashMap::from([(7u32, info)]);
        let seen = epoch.load(Ordering::SeqCst);
        assert!(store_if_current(
            &lists,
            &epoch,
            seen,
            ServiceId::Mal,
            &fetched
        ));
        assert_eq!(lists.lock().unwrap().len(), 1);
        // A flush drops the cache while another read is in flight.
        lists.lock().unwrap().clear();
        epoch.fetch_add(1, Ordering::SeqCst);
        assert!(!store_if_current(
            &lists,
            &epoch,
            seen,
            ServiceId::Mal,
            &fetched
        ));
        assert!(lists.lock().unwrap().is_empty());
        let now = epoch.load(Ordering::SeqCst);
        assert!(store_if_current(
            &lists,
            &epoch,
            now,
            ServiceId::Mal,
            &fetched
        ));
    }

    fn t(id: u32, episode: u32) -> Option<Target> {
        Some(Target {
            id,
            episode,
            extrapolated: false,
        })
    }

    fn matched(
        season: u32,
        episode: u32,
        mal: Option<Target>,
        anilist: Option<Target>,
    ) -> EpisodeResolution {
        EpisodeResolution {
            episode_id: format!("s{season}e{episode}"),
            season,
            episode,
            resolution: Resolution::Matched(Match {
                mal,
                anilist,
                route: Route::SeasonAniDb,
                suspect_season_anidb: None,
            }),
        }
    }

    fn skipped(season: u32, episode: u32, suspect: Option<u32>) -> EpisodeResolution {
        EpisodeResolution {
            episode_id: format!("s{season}e{episode}"),
            season,
            episode,
            resolution: Resolution::Skipped {
                silent: false,
                suspect_season_anidb: suspect,
            },
        }
    }

    /// Dr. Stone season 4: E1–12, E13–24 and E25–37 are three entries.
    fn dr_stone_four() -> Vec<EpisodeResolution> {
        (1..=37)
            .map(|episode| {
                let (mal, anilist, number) = match episode {
                    1..=12 => (57592, 172019, episode),
                    13..=24 => (61322, 189117, episode - 12),
                    _ => (62568, 199221, episode - 24),
                };
                matched(4, episode, t(mal, number), t(anilist, number))
            })
            .collect()
    }

    fn all_services() -> Vec<ServiceId> {
        ServiceId::ALL.to_vec()
    }

    #[test]
    fn dr_stone_marked_played_updates_three_entries() {
        let resolved = dr_stone_four();
        let covered: Vec<&EpisodeResolution> = resolved.iter().collect();
        for id in [ServiceId::Mal, ServiceId::AniList, ServiceId::Kitsu] {
            let picks = entry_updates(&covered, id, Direction::Watched);
            let episodes: Vec<u32> = picks.iter().map(|p| p.episode).collect();
            assert_eq!(episodes, [12, 12, 13], "{id:?}");
            let ids: Vec<&str> = picks.iter().map(|p| p.episode_id).collect();
            assert_eq!(ids, ["s4e12", "s4e24", "s4e37"], "{id:?}");
        }
        assert!(entry_updates(&covered, ServiceId::Trakt, Direction::Watched).is_empty());
    }

    #[test]
    fn dr_stone_marked_unplayed_uses_each_entrys_first_episode() {
        let resolved = dr_stone_four();
        let covered: Vec<&EpisodeResolution> = resolved.iter().collect();
        let picks = entry_updates(&covered, ServiceId::Mal, Direction::Unwatched);
        let ids: Vec<&str> = picks.iter().map(|p| p.episode_id).collect();
        assert_eq!(ids, ["s4e1", "s4e13", "s4e25"]);
        assert!(picks.iter().all(|p| p.episode == 1));
    }

    #[test]
    fn entries_without_a_target_for_the_service_are_left_out() {
        let resolved = [matched(1, 1, t(5, 1), None), skipped(1, 2, None)];
        let covered: Vec<&EpisodeResolution> = resolved.iter().collect();
        assert_eq!(
            entry_updates(&covered, ServiceId::Mal, Direction::Watched).len(),
            1
        );
        assert!(entry_updates(&covered, ServiceId::AniList, Direction::Watched).is_empty());
    }

    #[test]
    fn trakt_sync_is_due_after_the_interval() {
        let mins = |m: u64| Some(Duration::from_secs(m * 60));
        assert!(sync_due(15, None));
        assert!(!sync_due(15, mins(14)));
        assert!(sync_due(15, mins(15)));
        assert!(!sync_due(0, None));
        assert!(!sync_due(0, mins(10_000)));
    }

    #[test]
    fn retry_ticks_at_most_every_fifteen_minutes() {
        assert_eq!(tick_every(5), Duration::from_secs(300));
        assert_eq!(tick_every(60), Duration::from_secs(900));
        assert_eq!(tick_every(0), Duration::from_secs(900));
    }

    #[test]
    fn status_line_all_matched() {
        let resolved = vec![
            matched(1, 1, t(1, 1), t(2, 1)),
            matched(1, 2, t(1, 2), t(2, 2)),
        ];
        assert_eq!(
            status_line(&resolved, &all_services()).as_deref(),
            Some("Tracking: MAL ✓ · AniList ✓ · Kitsu ✓ (item IDs)")
        );
        assert_eq!(
            status_line(&resolved, &[ServiceId::Mal, ServiceId::AniList]).as_deref(),
            Some("Tracking: MAL ✓ · AniList ✓ (item IDs)")
        );
    }

    #[test]
    fn status_line_names_the_missing_part_of_a_split_season() {
        let mut resolved: Vec<EpisodeResolution> =
            (1..=12).map(|e| matched(3, e, t(1, e), t(2, e))).collect();
        resolved.extend((13..=24).map(|e| skipped(3, e, None)));
        resolved.push(skipped(3, 30, None));
        resolved.push(matched(0, 1, None, None));
        assert_eq!(
            status_line(&resolved, &[ServiceId::Mal, ServiceId::AniList]).as_deref(),
            Some("Tracking: MAL ✓ · AniList ✓ (item IDs) · S3 E13–E24, E30 not matched")
        );
    }

    #[test]
    fn status_line_flags_a_suspect_season_id_and_a_missing_service() {
        let mut found = matched(1, 1, t(1, 1), None);
        if let Resolution::Matched(m) = &mut found.resolution {
            m.suspect_season_anidb = Some(14087);
        }
        assert_eq!(
            status_line(&[found], &[ServiceId::Mal, ServiceId::AniList]).as_deref(),
            Some("Tracking: MAL ✓ (item IDs) · AniList ✗ · S1 AniDB 14087 ignored")
        );
    }

    #[test]
    fn kitsu_target_falls_back_to_a_tagged_anilist_one() {
        let found = |mal, anilist| match matched(1, 1, mal, anilist).resolution {
            Resolution::Matched(m) => m,
            Resolution::Skipped { .. } => unreachable!("matched() builds a match"),
        };
        let both = found(t(100, 5), t(200, 3));
        assert_eq!(target_of(ServiceId::Kitsu, &both), t(100, 5));
        let anilist_only = found(None, t(200, 3));
        assert_eq!(target_of(ServiceId::Mal, &anilist_only), None);
        let kitsu = target_of(ServiceId::Kitsu, &anilist_only).expect("anilist fallback");
        assert_eq!(kitsu.id, 200 | KITSU_ANILIST_TAG);
        assert_eq!((kitsu.episode, kitsu.extrapolated), (3, false));
        assert_eq!(target_of(ServiceId::Kitsu, &found(None, None)), None);
    }

    #[test]
    fn status_line_nothing_matched_or_no_mapping_service() {
        let resolved = vec![skipped(1, 1, Some(7))];
        assert_eq!(
            status_line(&resolved, &[ServiceId::Kitsu]).as_deref(),
            Some("Tracking: not matched")
        );
        assert_eq!(status_line(&resolved, &[ServiceId::Trakt]), None);
        assert_eq!(status_line(&resolved, &[]), None);
    }

    #[test]
    fn a_show_unknown_to_anibridge_has_no_mapping_status() {
        let unknown = vec![skipped(1, 1, None), skipped(1, 2, None)];
        assert!(!show_known(&unknown));
        assert!(!show_known(&[]));
        assert_eq!(status_line(&unknown, &all_services()), None);
        // one episode that resolves, or an id pointing into AniBridge, makes it known
        let mut known = unknown.clone();
        known.push(matched(1, 3, t(1, 3), None));
        assert!(show_known(&known));
        assert!(status_line(&known, &all_services()).is_some());
        assert!(show_known(&[skipped(1, 1, Some(14087))]));
    }

    #[test]
    fn episode_runs_join_contiguous_numbers() {
        assert_eq!(episode_runs(&[5]), "E5");
        assert_eq!(episode_runs(&[1, 2, 3, 7]), "E1–E3, E7");
    }

    #[test]
    fn a_file_covering_several_episodes_counts_them() {
        let mut item = BaseItem {
            index_number: Some(3),
            ..Default::default()
        };
        assert_eq!(episode_count(&item), 1);
        item.index_number_end = Some(4);
        assert_eq!(episode_count(&item), 2);
        item.index_number_end = Some(3);
        assert_eq!(episode_count(&item), 1);
    }

    fn emby_episode(
        season: i32,
        number: i32,
        tvdb: u32,
        played: bool,
        date: Option<&str>,
    ) -> BaseItem {
        serde_json::from_value(serde_json::json!({
            "Id": format!("e{season}x{number}"),
            "Type": "Episode",
            "ParentIndexNumber": season,
            "IndexNumber": number,
            "ProviderIds": {"Tvdb": tvdb.to_string()},
            "UserData": {"Played": played, "LastPlayedDate": date},
        }))
        .unwrap()
    }

    #[test]
    fn backfill_adds_only_earlier_played_translatable_episodes_trakt_lacks() {
        let seasons = r#"[{"number":1,"episodes":[
            {"season":1,"number":1,"ids":{"tvdb":901}},
            {"season":1,"number":2,"ids":{"tvdb":902}},
            {"season":1,"number":3,"ids":{"tvdb":903}},
            {"season":1,"number":5,"ids":{"tvdb":905}},
            {"season":1,"number":7,"ids":{"tvdb":907}}]}]"#;
        let progress = r#"{"seasons":[{"number":1,"episodes":[{"number":3,"completed":true}]}]}"#;
        let state = trakt::ShowState {
            watched: Arc::new(trakt::watched_from_progress(
                &serde_json::from_str(progress).unwrap(),
            )),
            episodes: Arc::new(trakt::episode_map_from_seasons(
                &serde_json::from_str(seasons).unwrap(),
            )),
        };
        let episodes = [
            emby_episode(0, 1, 900, true, None),
            emby_episode(1, 1, 901, true, Some("2026-10-01T10:00:00.0000000Z")),
            emby_episode(1, 2, 902, true, None),
            // Trakt already has it.
            emby_episode(1, 3, 903, true, None),
            // Trakt's numbering can't translate it: skipped, never guessed.
            emby_episode(1, 4, 904, true, None),
            // Not played.
            emby_episode(1, 5, 905, false, None),
            // The anchor itself and later ones.
            emby_episode(1, 7, 907, true, None),
            emby_episode(1, 8, 908, true, None),
        ];
        let show = ShowIds {
            tvdb: Some(9),
            ..Default::default()
        };
        let entries = backfill_entries((1, 7), &episodes, &show, &state);
        let tvdb: Vec<Option<u32>> = entries.iter().map(|e| e.item.ids.tvdb).collect();
        assert_eq!(tvdb, [Some(901), Some(902)]);
        assert_eq!(entries[0].watched_at, Some(1_790_848_800));
        assert_eq!(entries[1].watched_at, None);
        assert_eq!(
            entries[0].episode.as_ref().map(|e| e.show.tvdb),
            Some(Some(9))
        );
    }

    #[test]
    fn backfill_anchors_only_watched_regular_episodes() {
        let item = emby_episode(2, 4, 1, true, None);
        let mut item = item;
        item.series_id = Some("s".into());
        assert_eq!(
            backfill_anchor(&item, true),
            Some(("s".to_string(), (2, 4)))
        );
        assert_eq!(backfill_anchor(&item, false), None);
        item.parent_index_number = Some(0);
        assert_eq!(backfill_anchor(&item, true), None);
    }

    #[test]
    fn startup_and_quit_send_every_trakt_row() {
        for kind in [FlushKind::Startup, FlushKind::Quit] {
            assert!(
                trakt_part_due(kind, false, 5, 1_000, 500, 1_000),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn regular_flush_sends_trakt_when_due_or_left_over() {
        let started = 1_000;
        // The interval is due.
        assert!(trakt_part_due(
            FlushKind::Regular,
            true,
            5,
            started,
            started,
            started
        ));
        // A row from an earlier run.
        assert!(trakt_part_due(
            FlushKind::Regular,
            false,
            5,
            started - 1,
            started,
            started
        ));
        // A row from this run, interval not due: held.
        assert!(!trakt_part_due(
            FlushKind::Regular,
            false,
            5,
            started,
            started,
            started + 10
        ));
        assert!(!trakt_part_due(
            FlushKind::Regular,
            false,
            0,
            started + 5,
            started,
            started + 10
        ));
    }

    #[test]
    fn quit_only_holds_a_row_at_most_an_hour() {
        let started = 1_000;
        let created = started + 10;
        let held = created + QUIT_ONLY_MAX_HOLD - 60;
        let due = created + QUIT_ONLY_MAX_HOLD;
        assert!(!trakt_part_due(
            FlushKind::Regular,
            false,
            0,
            created,
            started,
            held
        ));
        assert!(trakt_part_due(
            FlushKind::Regular,
            false,
            0,
            created,
            started,
            due
        ));
        // An interval setting is left to its interval.
        assert!(!trakt_part_due(
            FlushKind::Regular,
            false,
            5,
            created,
            started,
            due
        ));
    }

    #[test]
    fn item_failures_keep_or_drop_the_row() {
        assert_eq!(item_failure(true, Some(500)), ItemFailure::Offline);
        assert_eq!(item_failure(false, Some(401)), ItemFailure::SessionLost);
        assert_eq!(item_failure(false, Some(403)), ItemFailure::SessionLost);
        assert_eq!(item_failure(false, Some(404)), ItemFailure::Gone);
        assert_eq!(item_failure(false, Some(500)), ItemFailure::Failed);
        assert_eq!(item_failure(false, None), ItemFailure::Failed);
    }

    #[test]
    fn per_service_counts_in_active_order() {
        let pairs = HashSet::from([
            ("a".to_string(), ServiceId::Trakt),
            ("b".to_string(), ServiceId::Trakt),
            ("a".to_string(), ServiceId::Mal),
        ]);
        assert_eq!(
            per_service(&pairs, &[ServiceId::Mal, ServiceId::Trakt]),
            vec![(ServiceId::Mal, 1), (ServiceId::Trakt, 2)]
        );
    }

    #[test]
    fn sync_summary_words_sent_and_left() {
        let before = [(ServiceId::Mal, 1), (ServiceId::Trakt, 2)];
        assert_eq!(
            sync_summary(&before, &[(ServiceId::Mal, 0), (ServiceId::Trakt, 1)]),
            "sent: mal 1, trakt 1; still queued: trakt 1"
        );
        assert_eq!(
            sync_summary(&before, &[(ServiceId::Mal, 0), (ServiceId::Trakt, 0)]),
            "sent: mal 1, trakt 2; still queued: none"
        );
        assert_eq!(
            sync_summary(&before, &before),
            "sent: none; still queued: mal 1, trakt 2"
        );
    }

    #[test]
    fn quit_budget_fits_the_signal_deadline() {
        let five = Duration::from_secs(5);
        assert_eq!(quit_budget(None, five), QUIT_BUDGET);
        assert_eq!(
            quit_budget(Some(Duration::ZERO), five),
            Duration::from_secs(4)
        );
        assert_eq!(
            quit_budget(Some(Duration::from_millis(4_600)), five),
            Duration::ZERO
        );
        assert_eq!(
            quit_budget(Some(Duration::ZERO), Duration::from_secs(60)),
            Duration::from_secs(10)
        );
    }
}
