//! Server images into `gtk::Picture`s: fetched and decoded off the main
//! thread, kept in a per-process memory cache.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use gtk::prelude::*;
use gtk::{gdk, glib};
use tokio::sync::Semaphore;

use super::{Ui, image_disk_cache};
use crate::emby::EmbyClient;
use crate::emby::browse::ImageRef;
use crate::runtime::spawn_tokio;

/// Concurrent image downloads; a full library grid binds dozens at once.
/// The Emby client's reqwest pool has no per-host cap, so all of them run.
const MAX_CONCURRENT_FETCHES: usize = 12;

/// Background refreshes of old disk copies have their own, smaller limit, so
/// they never queue ahead of images waiting to be shown.
const MAX_CONCURRENT_REFRESHES: usize = 2;

/// Key under which a picture remembers the image it last asked for (a
/// [`Requested`]), so a slow response for a recycled grid cell doesn't
/// overwrite a newer one, and a fetch still queued for it can be skipped.
const REQUESTED_KEY: &str = "embyclientplus-requested-image";

/// Decoded textures are kept up to the user's budget (width x height x 4
/// bytes each); a poster is ~0.5 MB but a hero backdrop can be tens of MB.
fn memory_budget(mb: u32) -> usize {
    (mb as usize).saturating_mul(1024 * 1024)
}

fn configured_memory_budget() -> usize {
    let mb = crate::config::Settings::load()
        .unwrap_or_default()
        .storage
        .image_memory_mb;
    memory_budget(mb)
}

thread_local! {
    static CACHE: RefCell<TextureCache> =
        RefCell::new(TextureCache::with_budget(configured_memory_budget()));
}

/// Applies a new memory budget now; a smaller one drops the oldest textures.
pub fn set_memory_budget(mb: u32) {
    CACHE.with(|cache| cache.borrow_mut().set_budget(memory_budget(mb)));
}

type TextureCache = ByteLru<gdk::Texture>;

/// Memory cache that evicts the least recently used entries once their
/// total size passes the budget.
struct ByteLru<V> {
    /// Value, size in bytes, last-use tick.
    entries: HashMap<String, (V, usize, u64)>,
    total: usize,
    tick: u64,
    budget: usize,
}

impl<V> ByteLru<V> {
    fn with_budget(budget: usize) -> Self {
        ByteLru {
            entries: HashMap::new(),
            total: 0,
            tick: 0,
            budget,
        }
    }
}

impl<V: Clone> ByteLru<V> {
    fn get(&mut self, key: &str) -> Option<V> {
        self.tick += 1;
        let (value, _, used) = self.entries.get_mut(key)?;
        *used = self.tick;
        Some(value.clone())
    }

    fn insert(&mut self, key: String, value: V, bytes: usize) {
        self.tick += 1;
        if let Some((_, old, _)) = self.entries.insert(key, (value, bytes, self.tick)) {
            self.total -= old;
        }
        self.total += bytes;
        self.evict();
    }

    fn set_budget(&mut self, budget: usize) {
        self.budget = budget;
        self.evict();
    }

    /// The newest entry stays even when it alone is over budget.
    fn evict(&mut self) {
        while self.total > self.budget && self.entries.len() > 1 {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, _, used))| *used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some((_, bytes, _)) = self.entries.remove(&oldest) {
                self.total -= bytes;
            }
        }
    }
}

impl ByteLru<gdk::Texture> {
    fn insert_texture(&mut self, key: String, texture: gdk::Texture) {
        let bytes = texture.width().max(0) as usize * texture.height().max(0) as usize * 4;
        self.insert(key, texture, bytes);
    }
}

/// Trims the on-disk image cache, off the main thread.
pub fn prune_disk_cache() {
    std::thread::spawn(image_disk_cache::prune);
}

/// Trims the disk cache now and returns its new size in bytes.
pub async fn prune_disk_cache_now() -> u64 {
    spawn_tokio(async {
        tokio::task::spawn_blocking(|| {
            image_disk_cache::prune();
            image_disk_cache::size()
        })
        .await
        .unwrap_or(0)
    })
    .await
}

pub fn clear_cache() {
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        *cache = TextureCache::with_budget(cache.budget);
    });
}

/// Empties the memory and on-disk image caches (the disk part off the main
/// thread). Pictures already showing stay; they re-fetch next load.
pub fn clear_all_caches() {
    clear_cache();
    std::thread::spawn(image_disk_cache::clear);
}

/// Bytes the on-disk image cache takes.
pub async fn disk_cache_size() -> u64 {
    spawn_tokio(async {
        tokio::task::spawn_blocking(image_disk_cache::size)
            .await
            .unwrap_or(0)
    })
    .await
}

/// Shows `image` (resized server-side to `max_width`) in `picture`, or
/// nothing when the item has no such image.
pub fn load(ui: &Ui, picture: &gtk::Picture, image: Option<ImageRef>, max_width: u32) {
    load_with_client(&ui.client(), picture, image, max_width);
}

/// [`load`] for page hero art: network arrivals wait for the page's slide to
/// end (newest per `key`); cache hits show at once.
pub fn load_hero(
    ui: &Ui,
    picture: &gtk::Picture,
    image: Option<ImageRef>,
    max_width: u32,
    key: &'static str,
) {
    load_inner(&ui.client(), picture, image, max_width, Some(key));
}

/// [`load`] for widgets that outlive any one `Ui` (the player page).
pub fn load_with_client(
    client: &Arc<EmbyClient>,
    picture: &gtk::Picture,
    image: Option<ImageRef>,
    max_width: u32,
) {
    load_inner(client, picture, image, max_width, None);
}

fn load_inner(
    client: &Arc<EmbyClient>,
    picture: &gtk::Picture,
    image: Option<ImageRef>,
    max_width: u32,
    settle: Option<&'static str>,
) {
    // Bigger on screen needs more pixels to stay sharp.
    let max_width = (f64::from(max_width) * super::ui_scale()).ceil() as u32;
    let path = image.map(|image| EmbyClient::image_path(&image, max_width));
    let want = set_requested(picture, path.clone());
    let Some(path) = path else {
        picture.set_paintable(None::<&gdk::Paintable>);
        return;
    };
    if let Some(texture) = CACHE.with(|cache| cache.borrow_mut().get(&path)) {
        picture.set_paintable(Some(&texture));
        return;
    }
    picture.set_paintable(None::<&gdk::Paintable>);

    let client = client.clone();
    let picture = picture.downgrade();
    glib::spawn_future_local(async move {
        let fetch_path = path.clone();
        let texture =
            spawn_tokio(async move { fetch_texture(&client, &fetch_path, &want).await }).await;
        let texture = match texture {
            Ok(texture) => texture,
            Err(e) => {
                tracing::debug!("image {path} failed: {e:#}");
                return;
            }
        };
        CACHE.with(|cache| {
            cache
                .borrow_mut()
                .insert_texture(path.clone(), texture.clone())
        });
        // Checked now too: a stale arrival must not replace the newest
        // queued one for this key.
        let Some(picture) = picture
            .upgrade()
            .filter(|picture| requested(picture).as_deref() == Some(path.as_str()))
        else {
            return;
        };
        let page = settle.and_then(|key| {
            picture
                .ancestor(adw::NavigationPage::static_type())
                .and_downcast::<adw::NavigationPage>()
                .map(|page| (key, page))
        });
        match page {
            // Uploading a big texture mid-slide drops frames.
            Some((key, page)) => {
                let picture = picture.downgrade();
                super::when_settled(&page, key, move || {
                    let _probe = super::frame_probe::note(key);
                    if let Some(picture) = picture.upgrade()
                        && requested(&picture).as_deref() == Some(path.as_str())
                    {
                        picture.set_paintable(Some(&texture));
                    }
                });
            }
            None => picture.set_paintable(Some(&texture)),
        }
    });
}

/// The image at `path`: the disk copy when there is one (an old one is
/// refreshed in the background), else fetched and stored. Runs on tokio;
/// touches no GTK.
pub async fn cached_bytes(client: &EmbyClient, path: &str) -> anyhow::Result<Vec<u8>> {
    Ok(lookup(client, path, &Want::always()).await?.0)
}

/// Where [`lookup`] got an image from.
#[derive(Debug, PartialEq, Eq)]
enum Origin {
    Disk,
    Server,
}

/// [`cached_bytes`], decoded. A disk copy that won't decode is fetched again
/// once and replaced, instead of showing nothing until it ages out.
async fn fetch_texture(
    client: &EmbyClient,
    path: &str,
    want: &Want,
) -> anyhow::Result<gdk::Texture> {
    let (bytes, origin) = lookup(client, path, want).await?;
    match decode(bytes) {
        Err(e) if origin == Origin::Disk => {
            tracing::debug!("image {path}: disk copy unreadable ({e:#}), fetching again");
            decode(fetch(client, path, want).await?)
        }
        decoded => decoded,
    }
}

fn decode(bytes: Vec<u8>) -> anyhow::Result<gdk::Texture> {
    Ok(gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes))?)
}

/// What the disk cache's copy of an image means for showing it.
#[derive(Debug, PartialEq, Eq)]
enum DiskUse {
    Show(Vec<u8>),
    /// Old: shown at once and re-fetched behind it. The URL carries the
    /// image tag, so it is still the same picture.
    ShowAndRefresh(Vec<u8>),
    Fetch,
}

fn disk_use(cached: Option<image_disk_cache::Cached>) -> DiskUse {
    match cached {
        Some(cached) if cached.fresh => DiskUse::Show(cached.bytes),
        Some(cached) => DiskUse::ShowAndRefresh(cached.bytes),
        None => DiskUse::Fetch,
    }
}

async fn lookup(client: &EmbyClient, path: &str, want: &Want) -> anyhow::Result<(Vec<u8>, Origin)> {
    let cache_key = client.url(path);
    match disk_use(read_disk(cache_key.clone()).await) {
        DiskUse::Show(bytes) => Ok((bytes, Origin::Disk)),
        DiskUse::ShowAndRefresh(bytes) => {
            refresh_in_background(client, path, cache_key);
            Ok((bytes, Origin::Disk))
        }
        DiskUse::Fetch => Ok((fetch(client, path, want).await?, Origin::Server)),
    }
}

/// Fetches `path` and stores it on disk, unless the picture that asked moved
/// on while this waited for its turn. Once started it finishes either way.
async fn fetch(client: &EmbyClient, path: &str, want: &Want) -> anyhow::Result<Vec<u8>> {
    let bytes = {
        let _permit = semaphore().acquire().await?;
        anyhow::ensure!(want.wanted(), "skipped: no longer shown");
        client.fetch_bytes(path).await?
    };
    write_disk(client.url(path), bytes).await
}

/// Re-fetches an old disk copy behind the one already shown; the rewrite
/// also resets its age. Pictures keep what they show: the next load reads
/// the new file.
fn refresh_in_background(client: &EmbyClient, path: &str, cache_key: String) {
    let Some(entry) = refreshing().begin(&cache_key) else {
        return;
    };
    let (client, path) = (client.clone(), path.to_owned());
    tokio::spawn(async move {
        let _entry = entry;
        let Ok(_permit) = refresh_semaphore().acquire().await else {
            return;
        };
        match client.fetch_bytes(&path).await {
            Ok(bytes) => {
                let _ = write_disk(cache_key, bytes).await;
            }
            Err(e) => tracing::debug!("image refresh {path} failed: {e:#}"),
        }
    });
}

async fn read_disk(cache_key: String) -> Option<image_disk_cache::Cached> {
    tokio::task::spawn_blocking(move || image_disk_cache::read(&cache_key))
        .await
        .ok()
        .flatten()
}

/// Stores `bytes` on disk and hands them back.
async fn write_disk(cache_key: String, bytes: Vec<u8>) -> anyhow::Result<Vec<u8>> {
    let bytes = tokio::task::spawn_blocking(move || {
        image_disk_cache::write(&cache_key, &bytes);
        bytes
    })
    .await?;
    Ok(bytes)
}

fn semaphore() -> &'static Semaphore {
    static SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();
    SEMAPHORE.get_or_init(|| Semaphore::new(MAX_CONCURRENT_FETCHES))
}

fn refresh_semaphore() -> &'static Semaphore {
    static SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();
    SEMAPHORE.get_or_init(|| Semaphore::new(MAX_CONCURRENT_REFRESHES))
}

fn refreshing() -> &'static InFlight {
    static REFRESHING: OnceLock<InFlight> = OnceLock::new();
    REFRESHING.get_or_init(InFlight::default)
}

/// Keys with work running, so the same work isn't started twice.
#[derive(Default)]
struct InFlight(Mutex<HashSet<String>>);

impl InFlight {
    /// Marks `key` busy until the entry drops; `None` when it already is.
    fn begin(&self, key: &str) -> Option<InFlightEntry<'_>> {
        let mut keys = self.0.lock().ok()?;
        keys.insert(key.to_owned()).then(|| InFlightEntry {
            set: self,
            key: key.to_owned(),
        })
    }
}

struct InFlightEntry<'set> {
    set: &'set InFlight,
    key: String,
}

impl Drop for InFlightEntry<'_> {
    fn drop(&mut self) {
        if let Ok(mut keys) = self.set.0.lock() {
            keys.remove(&self.key);
        }
    }
}

/// Whether the picture that asked for an image still wants it. Callers
/// without a picture always do.
#[derive(Clone)]
struct Want(Option<Arc<AtomicBool>>);

impl Want {
    fn always() -> Self {
        Want(None)
    }

    fn wanted(&self) -> bool {
        self.0
            .as_ref()
            .is_none_or(|flag| flag.load(Ordering::Relaxed))
    }
}

/// Clears its [`Want`] when dropped: the picture went away or asked for
/// another image (grid cells recycle while scrolling).
struct WantGuard(Arc<AtomicBool>);

impl WantGuard {
    fn new() -> Self {
        WantGuard(Arc::new(AtomicBool::new(true)))
    }

    fn want(&self) -> Want {
        Want(Some(self.0.clone()))
    }
}

impl Drop for WantGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// What a picture last asked for.
struct Requested {
    path: String,
    guard: WantGuard,
}

/// Records `path` in `slot`. Asking again for the same path keeps the
/// guard, so a fetch already queued for it still counts as wanted.
fn request(slot: &mut Option<Requested>, path: Option<String>) -> Want {
    if let (Some(current), Some(path)) = (slot.as_ref(), path.as_deref())
        && current.path == path
    {
        return current.guard.want();
    }
    *slot = path.map(|path| Requested {
        path,
        guard: WantGuard::new(),
    });
    slot.as_ref()
        .map_or_else(Want::always, |requested| requested.guard.want())
}

fn set_requested(picture: &gtk::Picture, path: Option<String>) -> Want {
    // SAFETY: this key is only ever stored and read as `Option<Requested>`;
    // the stolen value is owned here and stored back.
    unsafe {
        let mut slot = picture
            .steal_data::<Option<Requested>>(REQUESTED_KEY)
            .flatten();
        let want = request(&mut slot, path);
        picture.set_data(REQUESTED_KEY, slot);
        want
    }
}

fn requested(picture: &gtk::Picture) -> Option<String> {
    // SAFETY: see `set_requested`; the path is cloned out immediately.
    unsafe {
        picture
            .data::<Option<Requested>>(REQUESTED_KEY)
            .and_then(|slot| slot.as_ref().as_ref().map(|r| r.path.clone()))
    }
}

/// The on-disk copy of `image` (fetched first if needed), for handing to
/// other programs: MPRIS cover art.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // used by MPRIS
pub async fn file(
    client: Arc<EmbyClient>,
    image: ImageRef,
    max_width: u32,
) -> Option<std::path::PathBuf> {
    spawn_tokio(async move {
        let path = EmbyClient::image_path(&image, max_width);
        let file = image_disk_cache::file_for(&client.url(&path))?;
        cached_bytes(&client, &path).await.ok()?;
        file.is_file().then_some(file)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::{ByteLru, DiskUse, InFlight, Want, disk_use, image_disk_cache::Cached, request};

    #[test]
    fn fresh_shows_old_shows_and_refreshes_missing_fetches() {
        let cached = |fresh| {
            Some(Cached {
                bytes: vec![1],
                fresh,
            })
        };
        assert_eq!(disk_use(cached(true)), DiskUse::Show(vec![1]));
        assert_eq!(disk_use(cached(false)), DiskUse::ShowAndRefresh(vec![1]));
        assert_eq!(disk_use(None), DiskUse::Fetch);
    }

    #[test]
    fn in_flight_runs_one_per_key_until_it_ends() {
        let set = InFlight::default();
        let a = set.begin("a");
        assert!(a.is_some());
        assert!(set.begin("a").is_none());
        assert!(set.begin("b").is_some()); // dropped at once: b is free again
        assert!(set.begin("b").is_some());
        drop(a);
        assert!(set.begin("a").is_some());
    }

    #[test]
    fn want_lasts_until_the_picture_moves_on() {
        assert!(Want::always().wanted());
        let mut slot = None;
        let first = request(&mut slot, Some("a".into()));
        assert!(first.wanted());
        // The same image again keeps the queued fetch wanted.
        let again = request(&mut slot, Some("a".into()));
        assert!(first.wanted() && again.wanted());
        let other = request(&mut slot, Some("b".into()));
        assert!(!first.wanted() && !again.wanted() && other.wanted());
        request(&mut slot, None);
        assert!(!other.wanted() && slot.is_none());
        let last = request(&mut slot, Some("c".into()));
        drop(slot); // the picture is gone
        assert!(!last.wanted());
    }

    #[test]
    fn a_smaller_budget_drops_the_oldest_at_once() {
        let mut cache = ByteLru::<u8>::with_budget(100);
        cache.insert("a".into(), 1, 40);
        cache.insert("b".into(), 2, 40);
        cache.get("a");
        cache.set_budget(50);
        assert_eq!(cache.get("b"), None);
        assert_eq!(cache.get("a"), Some(1));
        cache.set_budget(0); // the newest entry is always kept
        assert_eq!(cache.get("a"), Some(1));
    }

    #[test]
    fn evicts_least_recently_used_past_the_byte_budget() {
        let mut cache = ByteLru::<u8>::with_budget(100);
        cache.insert("a".into(), 1, 40);
        cache.insert("b".into(), 2, 40);
        assert_eq!(cache.get("a"), Some(1)); // a is now newer than b
        cache.insert("c".into(), 3, 40);
        assert_eq!(cache.get("b"), None);
        assert_eq!(cache.get("a"), Some(1));
        assert_eq!(cache.get("c"), Some(3));
        assert_eq!(cache.total, 80);
    }

    #[test]
    fn one_big_entry_evicts_many_small_ones_and_replacing_recounts() {
        let mut cache = ByteLru::<u8>::with_budget(100);
        for (i, key) in ["a", "b", "c"].into_iter().enumerate() {
            cache.insert(key.into(), i as u8, 30);
        }
        cache.insert("big".into(), 9, 90);
        assert_eq!(cache.entries.len(), 1);
        cache.insert("big".into(), 9, 200); // alone, over budget: kept
        assert_eq!((cache.entries.len(), cache.total), (1, 200));
    }
}
