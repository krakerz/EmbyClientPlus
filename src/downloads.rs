//! Titles downloaded for offline playback: the original file, Emby's
//! metadata beside it (`<file>.emby.json`), its artwork (`<file>.jpg`) and
//! its external subtitles (`<name>.<language>[.forced].<format>`, the
//! naming mpv reads language and forced from).
//! The folder is the index: whatever has a `.emby.json` is a download.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::config::DownloadQuality;
use crate::emby::EmbyClient;
use crate::emby::models::BaseItem;
use crate::update::Progress;

const META_SUFFIX: &str = ".emby.json";

/// The metadata key naming the quality a download was transcoded to.
const QUALITY_KEY: &str = "EmbyClientPlusQuality";

/// Audio bitrate asked of a transcode, in kbps (see
/// `EmbyClient::transcoded_download_url`); part of the size estimate.
const TRANSCODE_AUDIO_KBPS: u64 = 192;

/// A downloaded title.
#[derive(Debug, Clone)]
pub struct Download {
    pub item: BaseItem,
    pub file: PathBuf,
    pub image: Option<PathBuf>,
}

impl Download {
    pub fn size(&self) -> u64 {
        std::fs::metadata(&self.file).map_or(0, |m| m.len())
    }

    /// The quality this copy was transcoded to (its serde name, see
    /// `config::DownloadQuality`); `None` for the original file.
    pub fn quality(&self) -> Option<String> {
        let meta: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(meta_path(&self.file)).ok()?).ok()?;
        meta[QUALITY_KEY].as_str().map(str::to_string)
    }
}

/// Where downloads go: Preferences, else `~/Videos/Emby Client+`.
pub fn folder() -> PathBuf {
    let chosen = crate::config::Settings::load()
        .unwrap_or_default()
        .downloads
        .folder;
    if let Some(folder) = chosen.filter(|f| !f.is_empty()) {
        return PathBuf::from(folder);
    }
    let videos = directories::UserDirs::new()
        .and_then(|dirs| dirs.video_dir().map(Path::to_path_buf))
        .or_else(|| directories::BaseDirs::new().map(|d| d.home_dir().join("Videos")))
        .unwrap_or_else(|| PathBuf::from("."));
    videos.join(crate::APP_NAME)
}

/// Everything downloaded, series by series in episode order, then movies.
pub fn list() -> Vec<Download> {
    let mut found = Vec::new();
    collect(&folder(), &mut found, 0);
    found.sort_by_key(|d| sort_key(&d.item));
    found
}

fn sort_key(item: &BaseItem) -> (String, i32, i32, String) {
    (
        item.series_name
            .clone()
            .unwrap_or_else(|| item.name.clone())
            .to_lowercase(),
        item.parent_index_number.unwrap_or(0),
        item.index_number.unwrap_or(0),
        item.name.to_lowercase(),
    )
}

fn collect(dir: &Path, found: &mut Vec<Download>, depth: usize) {
    // Series/Season/files: a few levels is plenty.
    if depth > 4 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for path in entries.filter_map(|e| e.ok().map(|e| e.path())) {
        if path.is_dir() {
            collect(&path, found, depth + 1);
        } else if let Some(download) = read(&path) {
            found.push(download);
        }
    }
}

/// The download whose metadata is `meta`, if its file is there too.
fn read(meta: &Path) -> Option<Download> {
    let name = meta.file_name()?.to_str()?;
    let file = meta.with_file_name(name.strip_suffix(META_SUFFIX)?);
    if !file.is_file() {
        return None;
    }
    let item: BaseItem = serde_json::from_str(&std::fs::read_to_string(meta).ok()?).ok()?;
    let image = Some(image_path(&file)).filter(|p| p.is_file());
    Some(Download { item, file, image })
}

fn meta_path(file: &Path) -> PathBuf {
    let mut name = file.file_name().unwrap_or_default().to_os_string();
    name.push(META_SUFFIX);
    file.with_file_name(name)
}

fn image_path(file: &Path) -> PathBuf {
    let mut name = file.file_name().unwrap_or_default().to_os_string();
    name.push(".jpg");
    file.with_file_name(name)
}

/// A download still to do, saved so it survives the app closing (even
/// abruptly): queued ones carry on at the next start, paused ones wait.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Pending {
    pub user_id: String,
    pub id: String,
    pub name: String,
    pub item_type: String,
    pub series_id: Option<String>,
    pub series_name: Option<String>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub paused: bool,
    /// Never `Ask` here: the picker has answered by the time it's queued.
    #[serde(default)]
    pub quality: DownloadQuality,
}

impl Pending {
    pub fn new(user_id: &str, item: &BaseItem, paused: bool, quality: DownloadQuality) -> Self {
        Pending {
            user_id: user_id.to_string(),
            id: item.id.clone(),
            name: item.name.clone(),
            item_type: item.item_type.clone(),
            series_id: item.series_id.clone(),
            series_name: item.series_name.clone(),
            season: item.parent_index_number,
            episode: item.index_number,
            paused,
            quality,
        }
    }

    /// Enough of the item to queue and label it.
    pub fn item(&self) -> BaseItem {
        BaseItem {
            id: self.id.clone(),
            name: self.name.clone(),
            item_type: self.item_type.clone(),
            series_id: self.series_id.clone(),
            series_name: self.series_name.clone(),
            parent_index_number: self.season,
            index_number: self.episode,
            ..Default::default()
        }
    }
}

fn pending_path() -> Result<PathBuf> {
    Ok(crate::config::config_dir()?.join("download-queue.json"))
}

fn load_all_pending() -> Vec<Pending> {
    pending_path().map_or_else(|_| Vec::new(), |path| load_list(&path))
}

/// The JSON list in `path` (empty if there's none). One that can't be
/// parsed is set aside as `<name>.bad`, so the next save doesn't wipe
/// what's in it.
pub fn load_list<T: serde::de::DeserializeOwned>(path: &Path) -> Vec<T> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    match serde_json::from_str(&text) {
        Ok(list) => list,
        Err(e) => {
            let mut name = path.file_name().unwrap_or_default().to_os_string();
            name.push(".bad");
            let bad = path.with_file_name(name);
            tracing::warn!(
                "{} is unreadable ({e}); keeping it as {}",
                path.display(),
                bad.display()
            );
            if let Err(e) = std::fs::rename(path, &bad) {
                tracing::warn!("couldn't set {} aside: {e}", path.display());
            }
            Vec::new()
        }
    }
}

/// `user_id`'s saved downloads, in order.
pub fn load_pending(user_id: &str) -> Vec<Pending> {
    load_all_pending()
        .into_iter()
        .filter(|p| p.user_id == user_id)
        .collect()
}

/// Replaces `user_id`'s saved downloads with `pending`.
pub fn save_pending(user_id: &str, pending: &[Pending]) {
    let mut all = load_all_pending();
    all.retain(|p| p.user_id != user_id);
    all.extend(pending.iter().cloned());
    let result = (|| -> Result<()> {
        let path = pending_path()?;
        crate::config::write_atomic(&path, serde_json::to_string_pretty(&all)?.as_bytes())
            .with_context(|| format!("writing {}", path.display()))
    })();
    if let Err(e) = result {
        tracing::warn!("couldn't save the download queue: {e:#}");
    }
}

/// Whether a download from `held` (its saved server id) is one of the
/// current server `current`'s. Item ids are only unique per server; a
/// download from before server ids were saved (`None`) keeps matching, and
/// so does anything while the current server is unknown.
fn same_server(held: Option<&str>, current: Option<&str>) -> bool {
    match (held, current) {
        (Some(held), Some(current)) => held == current,
        _ => true,
    }
}

/// The downloaded items' ids with the servers they came from, so lists can
/// badge every card cheaply. Served as is (no file I/O on the main thread,
/// which would stutter a page slide) and rescanned on a worker thread at most
/// every few seconds and after each download or delete; those patch it at
/// once.
type IdMap = HashMap<String, Vec<Option<String>>>;

struct IdCache {
    map: Option<Arc<IdMap>>,
    scanned_at: Option<Instant>,
    scanning: bool,
    /// Patched since the last scan began: scan (again) to catch up.
    stale: bool,
}

static IDS: Mutex<IdCache> = Mutex::new(IdCache {
    map: None,
    scanned_at: None,
    scanning: false,
    stale: false,
});
const IDS_FRESH_FOR: Duration = Duration::from_secs(5);

fn scan_ids() -> IdMap {
    let mut map = IdMap::new();
    for d in list() {
        map.entry(d.item.id).or_default().push(d.item.server_id);
    }
    map
}

fn needs_rescan(cache: &IdCache, now: Instant) -> bool {
    !cache.scanning
        && (cache.stale
            || cache
                .scanned_at
                .is_none_or(|at| now.saturating_duration_since(at) >= IDS_FRESH_FOR))
}

/// Rescans the downloads for [`is_downloaded`] on a worker thread, unless a
/// scan is already running.
pub fn refresh_ids_in_background() {
    {
        let mut cache = IDS.lock().unwrap_or_else(|e| e.into_inner());
        if cache.scanning {
            return;
        }
        cache.scanning = true;
        cache.stale = false;
    }
    let spawned = std::thread::Builder::new()
        .name("download-ids".into())
        .spawn(|| {
            loop {
                let map = scan_ids();
                let mut cache = IDS.lock().unwrap_or_else(|e| e.into_inner());
                // A download finished or was deleted mid-scan: the scan may
                // have missed it, and the patched map is right meanwhile.
                if cache.stale {
                    cache.stale = false;
                    continue;
                }
                cache.map = Some(Arc::new(map));
                cache.scanned_at = Some(Instant::now());
                cache.scanning = false;
                break;
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("couldn't start the download scan: {e}");
        IDS.lock().unwrap_or_else(|e| e.into_inner()).scanning = false;
    }
}

/// Whether the item `item_id` of server `server_id` is downloaded.
pub fn is_downloaded(server_id: Option<&str>, item_id: &str) -> bool {
    let (ids, rescan) = {
        let cache = IDS.lock().unwrap_or_else(|e| e.into_inner());
        (cache.map.clone(), needs_rescan(&cache, Instant::now()))
    };
    let ids = match ids {
        Some(ids) => {
            if rescan {
                refresh_ids_in_background();
            }
            ids
        }
        // Before the login scan is done (the first Home, with no slide to
        // stutter): scan now, so the first cards have their badges.
        None => {
            let ids = Arc::new(scan_ids());
            let mut cache = IDS.lock().unwrap_or_else(|e| e.into_inner());
            if cache.map.is_none() {
                cache.map = Some(ids.clone());
                cache.scanned_at = Some(Instant::now());
            }
            ids
        }
    };
    ids.get(item_id)
        .is_some_and(|held| held.iter().any(|h| same_server(h.as_deref(), server_id)))
}

/// `map` with one more download of `id` from `server`.
fn added(map: &IdMap, id: &str, server: Option<&str>) -> IdMap {
    let mut map = map.clone();
    map.entry(id.to_string())
        .or_default()
        .push(server.map(str::to_string));
    map
}

/// `map` with one download of `id` from `server` fewer.
fn removed(map: &IdMap, id: &str, server: Option<&str>) -> IdMap {
    let mut map = map.clone();
    if let Some(held) = map.get_mut(id) {
        if let Some(at) = held.iter().position(|h| h.as_deref() == server) {
            held.remove(at);
        }
        if held.is_empty() {
            map.remove(id);
        }
    }
    map
}

/// Patches the badge map for a finished download, then rescans.
fn note_added(item: &BaseItem) {
    patch_ids(|map| added(map, &item.id, item.server_id.as_deref()));
}

/// Patches the badge map for a deleted download, then rescans.
fn note_removed(item: &BaseItem) {
    patch_ids(|map| removed(map, &item.id, item.server_id.as_deref()));
}

fn patch_ids(patch: impl FnOnce(&IdMap) -> IdMap) {
    {
        let mut cache = IDS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(map) = &cache.map {
            cache.map = Some(Arc::new(patch(map)));
        }
        cache.stale = true;
    }
    refresh_ids_in_background();
}

/// The download of the item `item_id` of server `server_id`, if there is one.
pub fn find(server_id: Option<&str>, item_id: &str) -> Option<Download> {
    list()
        .into_iter()
        .find(|d| d.item.id == item_id && same_server(d.item.server_id.as_deref(), server_id))
}

/// The downloaded episodes before and after `download` in its series.
pub fn neighbours(download: &Download) -> (Option<Download>, Option<Download>) {
    let Some(series) = &download.item.series_id else {
        return (None, None);
    };
    let server = download.item.server_id.as_deref();
    let episodes: Vec<Download> = list()
        .into_iter()
        .filter(|d| {
            d.item.series_id.as_ref() == Some(series)
                && same_server(d.item.server_id.as_deref(), server)
        })
        .collect();
    let Some(index) = episodes.iter().position(|d| d.file == download.file) else {
        return (None, None);
    };
    let previous = index.checked_sub(1).and_then(|i| episodes.get(i).cloned());
    (previous, episodes.get(index + 1).cloned())
}

/// A file or folder name safe on every OS: no path separators, characters
/// Windows forbids or control characters, no trailing dots or spaces, and
/// no reserved device name (`CON`, `NUL.txt`...).
fn clean(text: &str) -> String {
    let mapped: String = text
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let mut name = mapped
        .trim_matches(' ')
        .trim_end_matches([' ', '.'])
        .to_string();
    if name.is_empty() {
        return "_".to_string();
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_uppercase();
    let numbered = |prefix: &str| {
        stem.strip_prefix(prefix)
            .is_some_and(|n| matches!(n.as_bytes(), [b'1'..=b'9']))
    };
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") || numbered("COM") || numbered("LPT")
    {
        name.insert(0, '_');
    }
    name
}

/// An item or server id fit for a file name. Emby ids are digits, hex or
/// GUIDs, which pass unchanged; anything else (`../`) from a rogue server
/// can't steer the path.
fn file_id(id: &str) -> String {
    let id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    if id.is_empty() { "_".to_string() } else { id }
}

/// The file extension for a download in its original form, from the
/// server's container name (or its file's). Server text, so anything but a
/// short alphanumeric word falls back to `mkv`: `mkv/../../x` must not
/// become part of the path.
fn source_extension(source: &serde_json::Value) -> String {
    source["Container"]
        .as_str()
        .and_then(|c| c.split(',').next())
        .or_else(|| {
            source["Path"]
                .as_str()
                .and_then(|p| Path::new(p).extension()?.to_str())
        })
        .filter(|ext| {
            (1..=8).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        })
        .map_or_else(|| "mkv".to_string(), str::to_ascii_lowercase)
}

/// Refuses a download path that would leave the downloads folder: the last
/// guard in case server text ever slips past the name cleaning.
fn ensure_inside(root: &Path, path: &Path) -> Result<()> {
    let inside = path.strip_prefix(root).is_ok_and(|rest| {
        rest.components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    });
    anyhow::ensure!(
        inside,
        "refusing to write {} outside the downloads folder",
        path.display()
    );
    Ok(())
}

/// Where `item` goes under the downloads folder, without its extension:
/// `Series/Season 1/S01E04 - Name`, or `Name (Year)` for anything else.
fn relative_path(item: &BaseItem) -> PathBuf {
    match (
        &item.series_name,
        item.parent_index_number,
        item.index_number,
    ) {
        (Some(series), season, episode) if item.item_type == "Episode" => {
            // Unnumbered episodes stay under their series too, or two shows'
            // "Special" would land on one file.
            let series = PathBuf::from(clean(series));
            match (season, episode) {
                (None, None) => series.join(clean(&item.name)),
                (season, episode) => {
                    let season = season.unwrap_or(0);
                    let name = match episode {
                        Some(episode) => format!("S{season:02}E{episode:02} - {}", item.name),
                        None => item.name.clone(),
                    };
                    series.join(format!("Season {season}")).join(clean(&name))
                }
            }
        }
        _ => PathBuf::from(clean(&match item.production_year {
            Some(year) => format!("{} ({year})", item.name),
            None => item.name.clone(),
        })),
    }
}

/// `file`, or, when it's another item's download (or any file we didn't
/// make) `<name> (<item id>).<ext>`, so a later download never replaces an
/// earlier one that happens to share its name. Another server's item with
/// the same id gets `<name> (<server id>-<item id>).<ext>`.
fn claim(file: PathBuf, server_id: Option<&str>, item_id: &str) -> PathBuf {
    let ours = |path: &Path| -> bool {
        let meta: Option<serde_json::Value> = std::fs::read_to_string(meta_path(path))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok());
        meta.is_some_and(|m| {
            m["Id"].as_str() == Some(item_id) && same_server(m["ServerId"].as_str(), server_id)
        })
    };
    let tagged = |tag: &str| {
        let stem = file.file_stem().unwrap_or_default().to_string_lossy();
        let name = match file.extension() {
            Some(ext) => format!("{stem} ({tag}).{}", ext.to_string_lossy()),
            None => format!("{stem} ({tag})"),
        };
        file.with_file_name(name)
    };
    let mut candidates = vec![file.clone(), tagged(&file_id(item_id))];
    if let Some(server) = server_id {
        candidates.push(tagged(&partial_key(Some(server), item_id)));
    }
    let last = candidates.len() - 1;
    candidates
        .into_iter()
        .enumerate()
        .find(|(i, path)| *i == last || !path.exists() || ours(path))
        .map(|(_, path)| path)
        .unwrap_or(file)
}

/// Not enough room on the disk for a download (it never started).
#[derive(Debug)]
pub struct NotEnoughSpace {
    pub needed: u64,
    pub free: u64,
}

impl std::fmt::Display for NotEnoughSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "not enough disk space: needs {:.1} GB, {:.1} GB free",
            self.needed as f64 / 1e9,
            self.free as f64 / 1e9
        )
    }
}

impl std::error::Error for NotEnoughSpace {}

/// Kept free beside downloads, so the disk never fills up completely.
const SPACE_RESERVE: u64 = 1_000_000_000;

/// Free bytes on the disk holding `path` (or its nearest existing parent).
pub fn free_space(path: &Path) -> Option<u64> {
    let existing = path.ancestors().find(|p| p.exists())?;
    free_space_at(existing)
}

#[cfg(unix)]
fn free_space_at(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid C string and a zeroed struct for the call to fill.
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) } != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)]
    Some(stats.f_bavail as u64 * stats.f_frsize as u64)
}

#[cfg(windows)]
fn free_space_at(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free: u64 = 0;
    // SAFETY: a NUL-terminated path; the other outputs may be null.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

/// What names an item's partial file: its id, behind its server's when
/// known (item ids repeat across servers).
fn partial_key(server_id: Option<&str>, item_id: &str) -> String {
    let item_id = file_id(item_id);
    match server_id {
        Some(server) => format!("{}-{item_id}", file_id(server)),
        None => item_id,
    }
}

/// A half-finished download's file: `<file>.<key>.part`, so it can be
/// found again (to resume or discard) from the item alone.
fn partial_path(file: &Path, key: &str) -> PathBuf {
    let mut name = file.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{key}.part"));
    file.with_file_name(name)
}

/// The item's half-finished downloads anywhere under the downloads
/// folder (the item may have been renamed since it started).
fn partials(key: &str) -> Vec<PathBuf> {
    let suffix = format!(".{key}.part");
    fn walk(dir: &Path, suffix: &str, depth: usize, found: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for path in entries.filter_map(|e| e.ok().map(|e| e.path())) {
            if path.is_dir() && depth < 4 {
                walk(&path, suffix, depth + 1, found);
            } else if path.to_string_lossy().ends_with(suffix) {
                found.push(path);
            }
        }
    }
    let mut found = Vec::new();
    walk(&folder(), &suffix, 0, &mut found);
    found
}

/// Deletes the half-finished download of `item_id` (of server `server_id`),
/// if any (a cancelled one).
pub fn discard_partial(server_id: Option<&str>, item_id: &str) {
    for path in partials(&partial_key(server_id, item_id)) {
        let _ = std::fs::remove_file(path);
    }
}

/// Downloads `item_id`'s original file (or, for a quality other than
/// Original, a transcoded copy) from server `server_id` with its
/// metadata and artwork; returns where it went. `progress` and `cancelled` are shared with the
/// UI. A cancelled or interrupted download keeps its partial file, which
/// the next attempt continues; `discard` (a cancel, not a pause) deletes it.
#[expect(
    clippy::too_many_arguments,
    reason = "one flat call from the queue runner"
)]
pub async fn fetch(
    client: Arc<EmbyClient>,
    server_id: Option<String>,
    user_id: String,
    item_id: String,
    quality: DownloadQuality,
    progress: Arc<Progress>,
    cancelled: Arc<AtomicBool>,
    discard: Arc<AtomicBool>,
) -> Result<PathBuf> {
    // A transcode (Emby can't resume one by byte range) always starts over.
    let transcode = quality.transcode();
    let raw = client.item_json(&user_id, &item_id).await?;
    let mut value: serde_json::Value =
        serde_json::from_str(&raw).context("Emby sent unreadable metadata")?;
    // The meta must say which server it came from, even if the item doesn't.
    let raw = match &server_id {
        Some(server) if value["ServerId"].as_str() != Some(server) => {
            value["ServerId"] = serde_json::Value::String(server.clone());
            value.to_string()
        }
        _ => raw,
    };
    let item: BaseItem =
        serde_json::from_value(value.clone()).context("Emby sent unreadable metadata")?;
    let server_id = server_id.or_else(|| item.server_id.clone());
    let key = partial_key(server_id.as_deref(), &item.id);
    let source = &value["MediaSources"][0];
    let extension = if transcode.is_some() {
        "mkv".to_string()
    } else {
        source_extension(source)
    };
    let source_id = source["Id"].as_str().unwrap_or(&item.id).to_string();

    let root = folder();
    let base = root.join(relative_path(&item));
    let file = base.with_file_name(format!(
        "{}.{extension}",
        base.file_name().unwrap_or_default().to_string_lossy()
    ));
    ensure_inside(&root, &file)?;
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("couldn't create {}", parent.display()))?;
    }
    // Written as .part and renamed at the end, so a half download is never
    // mistaken for a finished one. An earlier attempt's partial is carried
    // on even if the item has been renamed on the server since.
    let partial = partials(&key)
        .into_iter()
        .next()
        .unwrap_or_else(|| partial_path(&file, &key));
    ensure_inside(&root, &partial)?;
    if transcode.is_some() {
        let _ = std::fs::remove_file(&partial);
    }
    let have = std::fs::metadata(&partial).map_or(0, |m| m.len());
    let size = match transcode {
        Some((kbps, _)) => item
            .run_time_ticks
            .filter(|t| *t > 0)
            .map(|ticks| estimated_transcode_size(kbps, ticks)),
        None => source["Size"].as_u64().filter(|s| *s > 0),
    };
    let mut audio_index = None;
    // Finished but never renamed (the app died in between): nothing to fetch.
    // (A transcode is never finished before it starts.)
    if transcode.is_some() || !size.is_some_and(|size| have >= size) {
        if let (Some(size), Some(free)) = (size, free_space(&file)) {
            let needed = size.saturating_sub(have);
            if needed + SPACE_RESERVE > free {
                return Err(NotEnoughSpace { needed, free }.into());
            }
        }
        if let Some((kbps, height)) = transcode {
            let streams = source["MediaStreams"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let remembered = crate::playback::remembered_for(&crate::playback::title_key(&item).0)
                .and_then(|o| o.audio_language);
            audio_index = pick_audio_index(
                &streams,
                remembered.as_deref(),
                &crate::account::playback().audio_language,
            );
            let session = uuid::Uuid::new_v4().simple().to_string();
            let url = client.transcoded_download_url(
                &item.id,
                &source_id,
                kbps,
                height,
                audio_index.and_then(|i| i32::try_from(i).ok()),
                &session,
            )?;
            if let Err(e) = client
                .download_to(
                    &url,
                    &partial,
                    &progress,
                    &cancelled,
                    false,
                    size.unwrap_or(0),
                )
                .await
            {
                // The server keeps encoding for a dropped client otherwise.
                if let Err(stop) = client.stop_encoding(&session).await {
                    tracing::warn!("couldn't stop the server's encode: {stop:#}");
                }
                let _ = std::fs::remove_file(&partial);
                return Err(e);
            }
        } else {
            let url = client.direct_stream_url(&item.id, &source_id)?;
            if let Err(e) = client
                .download_to(&url, &partial, &progress, &cancelled, true, 0)
                .await
            {
                if discard.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = std::fs::remove_file(&partial);
                }
                return Err(e);
            }
        }
    }
    // Decided now, not at the start: another download may have taken the
    // name meanwhile.
    let file = claim(file, server_id.as_deref(), &item.id);
    ensure_inside(&root, &file)?;
    std::fs::rename(&partial, &file)
        .with_context(|| format!("couldn't finish {}", file.display()))?;
    let raw = if transcode.is_some() {
        transcoded_meta(&value, audio_index, quality).to_string()
    } else {
        raw
    };
    crate::config::write_atomic(&meta_path(&file), raw.as_bytes())
        .with_context(|| format!("couldn't write the metadata for {}", file.display()))?;
    note_added(&item);
    save_subtitles(
        &client,
        &item.id,
        &source_id,
        source,
        &file,
        transcode.is_some(),
    )
    .await;
    if let Some(image) = item.landscape().or_else(|| item.poster()) {
        let url = client.url(&EmbyClient::image_path(&image, 640));
        let art = Progress::default();
        // Artwork is a nicety: a download without it still plays.
        if let Err(e) = client
            .download_to(
                &url,
                &image_path(&file),
                &art,
                &AtomicBool::new(false),
                false,
                0,
            )
            .await
        {
            tracing::warn!("couldn't save the artwork for {}: {e:#}", file.display());
        }
    }
    Ok(file)
}

/// Subtitle formats saved beside downloads (and picked up for playback).
const SUBTITLE_EXTENSIONS: [&str; 5] = ["srt", "ass", "ssa", "vtt", "sub"];

/// Saves `source`'s external subtitles beside `file`. Embedded ones are
/// already inside the file, except with `all_text` (a transcode drops
/// them): then embedded text ones are saved too. A subtitle that fails is
/// skipped: the video still plays.
async fn save_subtitles(
    client: &EmbyClient,
    item_id: &str,
    source_id: &str,
    source: &serde_json::Value,
    file: &Path,
    all_text: bool,
) {
    let streams = source["MediaStreams"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut used: Vec<PathBuf> = Vec::new();
    for stream in streams.iter().filter(|s| {
        s["Type"].as_str() == Some("Subtitle")
            && (s["IsExternal"].as_bool() == Some(true) || (all_text && is_text_subtitle(s)))
    }) {
        let Some(index) = stream["Index"].as_i64().and_then(|i| i32::try_from(i).ok()) else {
            continue;
        };
        let format = match stream["Codec"]
            .as_str()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("ass") => "ass",
            Some("ssa") => "ssa",
            Some("webvtt" | "vtt") => "vtt",
            _ => "srt",
        };
        let language = stream["Language"].as_str().unwrap_or("und");
        let forced = stream["IsForced"].as_bool() == Some(true);
        let path = subtitle_path(file, language, forced, format, &used);
        let url = match client.subtitle_url(item_id, source_id, index, format) {
            Ok(url) => url,
            Err(e) => {
                tracing::warn!("no subtitle url: {e:#}");
                continue;
            }
        };
        let done = Progress::default();
        match client
            .download_to(&url, &path, &done, &AtomicBool::new(false), false, 0)
            .await
        {
            Ok(()) => used.push(path),
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                tracing::warn!(
                    "couldn't save subtitle {index} of {}: {e:#}",
                    file.display()
                );
            }
        }
    }
}

/// A subtitle stream in a text format (not PGS/VobSub), so it can be
/// saved as a sidecar file.
fn is_text_subtitle(stream: &serde_json::Value) -> bool {
    stream["IsTextSubtitleStream"].as_bool() == Some(true)
        && stream["Codec"].as_str().is_some_and(|c| {
            matches!(
                c.to_ascii_lowercase().as_str(),
                "srt" | "subrip" | "ass" | "ssa" | "webvtt" | "vtt" | "mov_text"
            )
        })
}

/// Bytes a transcode of `ticks` (100 ns units) of video at `video_kbps`
/// is expected to take: Emby sends no Content-Length for one.
fn estimated_transcode_size(video_kbps: u32, ticks: i64) -> u64 {
    let seconds = u64::try_from(ticks).unwrap_or(0) / 10_000_000;
    (u64::from(video_kbps) + TRANSCODE_AUDIO_KBPS) * 1000 / 8 * seconds
}

/// The `Index` of the audio stream a transcode keeps: the remembered
/// language, else the account's, else the file's default, else the first.
fn pick_audio_index(
    streams: &[serde_json::Value],
    remembered: Option<&str>,
    account_language: &str,
) -> Option<i64> {
    let audio: Vec<&serde_json::Value> = streams
        .iter()
        .filter(|s| s["Type"].as_str() == Some("Audio"))
        .collect();
    let by_language = |language: &str| {
        audio.iter().find(|s| {
            s["Language"]
                .as_str()
                .is_some_and(|l| l.eq_ignore_ascii_case(language))
        })
    };
    remembered
        .filter(|l| !l.is_empty())
        .and_then(by_language)
        .or_else(|| {
            Some(account_language)
                .filter(|l| !l.is_empty())
                .and_then(by_language)
        })
        .or_else(|| {
            audio
                .iter()
                .find(|s| s["IsDefault"].as_bool() == Some(true))
        })
        .or_else(|| audio.first())
        .and_then(|s| s["Index"].as_i64())
}

/// The metadata of a transcoded copy: matroska, the video and the one
/// audio stream kept, and the quality it was made at.
fn transcoded_meta(
    value: &serde_json::Value,
    audio_index: Option<i64>,
    quality: DownloadQuality,
) -> serde_json::Value {
    let mut meta = value.clone();
    let source = &mut meta["MediaSources"][0];
    if source.is_object() {
        source["Container"] = "mkv".into();
        if let Some(streams) = source["MediaStreams"].as_array_mut() {
            streams.retain(|s| match s["Type"].as_str() {
                Some("Video") => true,
                Some("Audio") => s["Index"].as_i64() == audio_index && audio_index.is_some(),
                _ => false,
            });
        }
    }
    meta[QUALITY_KEY] = serde_json::to_value(quality).unwrap_or_default();
    meta
}

/// `<name>.<language>[.forced][.2].<format>` beside `file`, not one of `used`.
fn subtitle_path(
    file: &Path,
    language: &str,
    forced: bool,
    format: &str,
    used: &[PathBuf],
) -> PathBuf {
    let stem = file.file_stem().unwrap_or_default().to_string_lossy();
    let language: String = language
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_lowercase();
    let mut base = format!(
        "{stem}.{}",
        if language.is_empty() {
            "und"
        } else {
            &language
        }
    );
    if forced {
        base.push_str(".forced");
    }
    (1..)
        .map(|n| {
            let name = if n == 1 {
                format!("{base}.{format}")
            } else {
                format!("{base}.{n}.{format}")
            };
            file.with_file_name(name)
        })
        .find(|path| !used.contains(path))
        .expect("an unused name")
}

/// The subtitle files saved beside `file` (see [`save_subtitles`]).
pub fn subtitles_beside(file: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(stem)) = (file.parent(), file.file_stem()) else {
        return Vec::new();
    };
    let prefix = format!("{}.", stem.to_string_lossy());
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| entries.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    found.retain(|path| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        name.starts_with(&prefix)
            && path.extension().is_some_and(|ext| {
                SUBTITLE_EXTENSIONS.contains(&ext.to_string_lossy().to_lowercase().as_str())
            })
    });
    found.sort();
    found
}

/// Removes a download: its file, metadata, artwork and subtitles, and
/// folders left empty.
pub fn delete(download: &Download) -> Result<()> {
    let subtitles = subtitles_beside(&download.file);
    std::fs::remove_file(&download.file)
        .with_context(|| format!("couldn't delete {}", download.file.display()))?;
    let _ = std::fs::remove_file(meta_path(&download.file));
    note_removed(&download.item);
    let _ = std::fs::remove_file(image_path(&download.file));
    for subtitle in subtitles {
        let _ = std::fs::remove_file(subtitle);
    }
    // Season, then series folder, when nothing else is in them.
    let root = folder();
    let mut dir = download.file.parent().map(Path::to_path_buf);
    while let Some(current) = dir.filter(|d| *d != root && d.starts_with(&root)) {
        if std::fs::remove_dir(&current).is_err() {
            break;
        }
        dir = current.parent().map(Path::to_path_buf);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn episodes_and_movies_get_tidy_paths() {
        let episode = BaseItem {
            name: "Who: Me?".into(),
            item_type: "Episode".into(),
            series_name: Some("Show".into()),
            parent_index_number: Some(1),
            index_number: Some(4),
            ..Default::default()
        };
        assert_eq!(
            relative_path(&episode),
            PathBuf::from("Show/Season 1/S01E04 - Who_ Me_")
        );
        let movie = BaseItem {
            name: "Film".into(),
            item_type: "Movie".into(),
            production_year: Some(2020),
            ..Default::default()
        };
        assert_eq!(relative_path(&movie), PathBuf::from("Film (2020)"));
    }

    #[test]
    fn names_are_safe_on_every_os() {
        assert_eq!(clean("Name ."), "Name");
        assert_eq!(clean(" a. . "), "a");
        assert_eq!(clean("a\u{0}b\tc\nd"), "abcd");
        assert_eq!(clean("a/b:c"), "a_b_c");
        assert_eq!(clean(".."), "_");
        assert_eq!(clean("CON"), "_CON");
        assert_eq!(clean("nul.txt"), "_nul.txt");
        assert_eq!(clean("Com1"), "_Com1");
        assert_eq!(clean("LPT9 (2020)"), "LPT9 (2020)");
        assert_eq!(clean("COM0"), "COM0");
        assert_eq!(clean("Console"), "Console");
    }

    #[test]
    fn unnumbered_episodes_stay_under_their_series() {
        let special = BaseItem {
            name: "Trailer".into(),
            item_type: "Episode".into(),
            series_name: Some("Show".into()),
            parent_index_number: Some(1),
            ..Default::default()
        };
        assert_eq!(
            relative_path(&special),
            PathBuf::from("Show/Season 1/Trailer")
        );
        let loose = BaseItem {
            parent_index_number: None,
            ..special
        };
        assert_eq!(relative_path(&loose), PathBuf::from("Show/Trailer"));
    }

    #[test]
    fn a_taken_name_is_made_unique_by_item_id() {
        let dir = std::env::temp_dir().join(format!("ecp-claim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("Trailer.mkv");
        assert_eq!(claim(file.clone(), None, "2"), file);
        std::fs::write(&file, "video").unwrap();
        std::fs::write(meta_path(&file), r#"{"Id":"1","Name":"Trailer"}"#).unwrap();
        assert_eq!(claim(file.clone(), None, "1"), file);
        assert_eq!(claim(file.clone(), None, "2"), dir.join("Trailer (2).mkv"));
        // Same id from another server is not the same download.
        std::fs::write(
            meta_path(&file),
            r#"{"Id":"1","ServerId":"A","Name":"Trailer"}"#,
        )
        .unwrap();
        assert_eq!(claim(file.clone(), Some("A"), "1"), file);
        assert_eq!(
            claim(file.clone(), Some("B"), "1"),
            dir.join("Trailer (1).mkv")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_unreadable_list_is_set_aside_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("ecp-lists-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("list.json");
        assert!(load_list::<String>(&path).is_empty());
        std::fs::write(&path, "[\"a\"").unwrap();
        assert!(load_list::<String>(&path).is_empty());
        assert!(!path.exists());
        assert!(dir.join("list.json.bad").is_file());
        std::fs::write(&path, "[\"a\"]").unwrap();
        assert_eq!(load_list::<String>(&path), ["a"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn subtitles_are_named_for_mpv_and_found_again() {
        let dir = std::env::temp_dir().join(format!("ecp-subs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("S01E01 - Pilot.mkv");
        let first = subtitle_path(&file, "eng", false, "srt", &[]);
        assert_eq!(first, dir.join("S01E01 - Pilot.eng.srt"));
        assert_eq!(
            subtitle_path(&file, "eng", false, "srt", std::slice::from_ref(&first)),
            dir.join("S01E01 - Pilot.eng.2.srt")
        );
        assert_eq!(
            subtitle_path(&file, "en-US", true, "ass", &[]),
            dir.join("S01E01 - Pilot.enus.forced.ass")
        );
        for name in [
            "S01E01 - Pilot.mkv",
            "S01E01 - Pilot.eng.srt",
            "S01E01 - Pilot.jpn.forced.ass",
            "S01E01 - Pilot.mkv.jpg",
            "S01E01 - Pilot 2.eng.srt",
        ] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        assert_eq!(
            subtitles_beside(&file),
            [
                dir.join("S01E01 - Pilot.eng.srt"),
                dir.join("S01E01 - Pilot.jpn.forced.ass")
            ]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn downloads_match_their_own_server_only() {
        assert!(same_server(Some("A"), Some("A")));
        assert!(!same_server(Some("A"), Some("B")));
        // Saved before server ids were kept, or server not known yet.
        assert!(same_server(None, Some("B")));
        assert!(same_server(Some("A"), None));
        assert_eq!(partial_key(Some("A"), "1"), "A-1");
        assert_eq!(partial_key(None, "1"), "1");
    }

    #[test]
    fn find_and_is_downloaded_tell_servers_apart() {
        let dir = std::env::temp_dir().join(format!("ecp-servers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut found = Vec::new();
        for (name, meta) in [
            ("a.mkv", r#"{"Id":"1","ServerId":"A","Name":"a"}"#),
            ("old.mkv", r#"{"Id":"2","Name":"old"}"#),
        ] {
            std::fs::write(dir.join(name), "v").unwrap();
            std::fs::write(meta_path(&dir.join(name)), meta).unwrap();
        }
        collect(&dir, &mut found, 0);
        let has = |server: Option<&str>, id: &str| {
            found
                .iter()
                .any(|d| d.item.id == id && same_server(d.item.server_id.as_deref(), server))
        };
        assert!(has(Some("A"), "1"));
        assert!(!has(Some("B"), "1"));
        assert!(has(Some("B"), "2"));
        assert!(has(None, "1"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn server_containers_cannot_steer_the_path() {
        let ext =
            |container: &str| source_extension(&serde_json::json!({ "Container": container }));
        for normal in ["mkv", "mp4", "avi", "ts", "m2ts", "webm"] {
            assert_eq!(ext(normal), normal);
        }
        assert_eq!(ext("MKV"), "mkv");
        assert_eq!(ext("mp4,m4v"), "mp4");
        assert_eq!(ext("mkv/../../x"), "mkv");
        assert_eq!(ext("mkv\\..\\x"), "mkv");
        assert_eq!(ext(""), "mkv");
        assert_eq!(ext("abcdefghijklmnopqrst"), "mkv");
        assert_eq!(
            source_extension(&serde_json::json!({ "Path": "D:\\Films\\Film.MP4" })),
            "mp4"
        );

        let root = PathBuf::from("downloads");
        let file = root.join(format!("Film (2020).{}", ext("mkv/../../x")));
        assert!(ensure_inside(&root, &file).is_ok());
        assert!(ensure_inside(&root, &root.join("Film (2020).mkv/../../x")).is_err());
        assert!(ensure_inside(&root, &root.join("Show/../../x.mkv")).is_err());
        assert!(ensure_inside(&root, Path::new("elsewhere/x.mkv")).is_err());
    }

    #[test]
    fn traversal_ids_are_neutralised() {
        assert_eq!(file_id("12345"), "12345");
        assert_eq!(file_id("a1b2-c3d4"), "a1b2-c3d4");
        assert_eq!(file_id("../../x"), "x");
        assert_eq!(file_id("..\\.."), "_");
        assert_eq!(partial_key(Some("../a"), "1/../2"), "a-12");
        let file = PathBuf::from("downloads/Film.mkv");
        let partial = partial_path(&file, &partial_key(Some("../.."), "../../x"));
        assert_eq!(partial, PathBuf::from("downloads/Film.mkv._-x.part"));
        assert!(ensure_inside(Path::new("downloads"), &partial).is_ok());
    }

    #[test]
    fn partial_files_carry_the_item_id() {
        let file = PathBuf::from("/x/Show/Season 1/S01E01 - Pilot.mkv");
        assert_eq!(
            partial_path(&file, "42"),
            PathBuf::from("/x/Show/Season 1/S01E01 - Pilot.mkv.42.part")
        );
        assert!(free_space(Path::new("/definitely/not/here")).is_some_and(|f| f > 0));
    }

    #[test]
    fn pending_downloads_keep_enough_to_queue_them() {
        let item = BaseItem {
            id: "7".into(),
            name: "Pilot".into(),
            item_type: "Episode".into(),
            series_name: Some("Show".into()),
            parent_index_number: Some(1),
            index_number: Some(2),
            ..Default::default()
        };
        let pending = Pending::new("u", &item, true, DownloadQuality::P720);
        let back: Pending =
            serde_json::from_str(&serde_json::to_string(&pending).unwrap()).unwrap();
        let again = back.item();
        assert!(back.paused);
        assert_eq!((again.id.as_str(), again.index_number), ("7", Some(2)));
        assert_eq!(again.series_name.as_deref(), Some("Show"));
        assert_eq!(back.quality, DownloadQuality::P720);
        // A queue saved before qualities existed loads as Original.
        let mut old = serde_json::to_value(&pending).unwrap();
        old.as_object_mut().unwrap().remove("quality");
        let old: Pending = serde_json::from_value(old).unwrap();
        assert_eq!(old.quality, DownloadQuality::Original);
    }

    #[test]
    fn transcoded_meta_keeps_one_audio_and_names_the_quality() {
        let value = serde_json::json!({
            "Id": "1",
            "MediaSources": [{
                "Container": "mp4",
                "MediaStreams": [
                    {"Type": "Video", "Index": 0},
                    {"Type": "Audio", "Index": 1, "Language": "jpn"},
                    {"Type": "Audio", "Index": 2, "Language": "eng"},
                    {"Type": "Subtitle", "Index": 3},
                ],
            }],
        });
        let meta = transcoded_meta(&value, Some(2), DownloadQuality::P1080);
        let source = &meta["MediaSources"][0];
        assert_eq!(source["Container"], "mkv");
        let kept: Vec<i64> = source["MediaStreams"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["Index"].as_i64())
            .collect();
        assert_eq!(kept, [0, 2]);
        assert_eq!(meta[QUALITY_KEY], "p1080");
    }

    #[test]
    fn transcodes_pick_audio_by_language_then_default_then_first() {
        let streams: Vec<serde_json::Value> = serde_json::from_value(serde_json::json!([
            {"Type": "Video", "Index": 0},
            {"Type": "Audio", "Index": 1, "Language": "jpn"},
            {"Type": "Audio", "Index": 2, "Language": "eng", "IsDefault": true},
        ]))
        .unwrap();
        assert_eq!(pick_audio_index(&streams, Some("JPN"), "eng"), Some(1));
        assert_eq!(pick_audio_index(&streams, None, "jpn"), Some(1));
        assert_eq!(pick_audio_index(&streams, Some("fra"), ""), Some(2));
        assert_eq!(pick_audio_index(&streams[..2], None, ""), Some(1));
        assert_eq!(pick_audio_index(&streams[..1], None, ""), None);
    }

    #[test]
    fn transcode_size_estimate_counts_video_and_audio() {
        // 1 hour at 4000 + 192 kbps.
        assert_eq!(
            estimated_transcode_size(4000, 3600 * 10_000_000),
            4192 * 1000 / 8 * 3600
        );
        assert_eq!(estimated_transcode_size(4000, -5), 0);
    }

    #[test]
    fn metadata_beside_a_file_makes_a_download() {
        let dir = std::env::temp_dir().join(format!("ecp-downloads-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("S01E01 - Pilot.mkv");
        std::fs::write(&file, "video").unwrap();
        std::fs::write(
            meta_path(&file),
            r#"{"Id":"42","Name":"Pilot","Type":"Episode","SeriesId":"7"}"#,
        )
        .unwrap();
        // Metadata without its file is ignored.
        std::fs::write(dir.join("gone.mkv.emby.json"), r#"{"Id":"1","Name":"x"}"#).unwrap();
        let mut found = Vec::new();
        collect(&dir, &mut found, 0);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].item.id, "42");
        assert_eq!(found[0].size(), 5);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn cache(scanned_at: Option<Instant>, scanning: bool, stale: bool) -> IdCache {
        IdCache {
            map: Some(Arc::new(IdMap::new())),
            scanned_at,
            scanning,
            stale,
        }
    }

    #[test]
    fn ids_rescan_when_old_or_patched_but_never_twice() {
        let now = Instant::now();
        let old = now.checked_sub(IDS_FRESH_FOR).expect("clock has run 5 s");
        assert!(
            needs_rescan(&cache(None, false, false), now),
            "never scanned"
        );
        assert!(!needs_rescan(&cache(Some(now), false, false), now), "fresh");
        assert!(
            needs_rescan(&cache(Some(old), false, false), now),
            "5 s old"
        );
        assert!(needs_rescan(&cache(Some(now), false, true), now), "stale");
        assert!(
            !needs_rescan(&cache(Some(old), true, true), now),
            "scanning"
        );
    }

    #[test]
    fn badge_map_patches_add_and_remove_one_download() {
        let map = added(&IdMap::new(), "7", Some("s1"));
        let map = added(&map, "7", Some("s2"));
        assert_eq!(
            map["7"],
            vec![Some("s1".to_string()), Some("s2".to_string())]
        );
        let map = removed(&map, "7", Some("s1"));
        assert_eq!(map["7"], vec![Some("s2".to_string())]);
        // Another server's copy, or an unknown id, is left alone.
        assert_eq!(removed(&map, "7", Some("s3")), map);
        assert_eq!(removed(&map, "8", None), map);
        assert!(removed(&map, "7", Some("s2")).is_empty());
    }
}
