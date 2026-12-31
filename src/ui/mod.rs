//! The browse UI: one `Ui` per logged-in session, owning the navigation
//! stack that Home, Library, Series, Details, Search and the player live in.

mod album;
pub mod app_menu;
mod card;
mod category_tile;
mod details;
mod downloads;
mod drag_scroll;
mod favorites;
mod frame_probe;
mod gamepad;
mod hero;
mod history;
mod home;
pub mod icons;
mod image_disk_cache;
pub(crate) mod images;
mod legend;
mod library;
mod library_page;
mod live;
pub mod login;
mod marquee;
mod music;
mod player_menu;
mod player_notice;
pub mod player_page;
mod playlists;
mod preferences;
mod profile;
mod rows;
mod scrub_preview;
mod search;
mod search_names;
mod series;
mod settle;
mod side_by_side;
mod standalone;
mod stick_scroll;
mod subtitle_picker;
mod svp_settings;
mod sync_markers;
mod tracking_prefs;
mod version_picker;
pub use standalone::present as present_standalone;
mod updates;
pub mod window;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gio, glib};

use crate::config::Settings;
use crate::emby::EmbyClient;
use crate::emby::models::BaseItem;
use crate::playback::{PlaybackSession, Quality};
use crate::player::Player;
use player_page::{Handlers, PlayerPage};

/// Songs in an Instant Mix.
const INSTANT_MIX_SIZE: usize = 100;

/// Builds a toast whose title is never parsed as Pango markup.
pub fn make_toast(message: &str) -> adw::Toast {
    adw::Toast::builder()
        .title(message)
        .use_markup(false)
        .timeout(TOAST_SECONDS)
        .build()
}

/// How long notices stay on screen.
pub const TOAST_SECONDS: u32 = 3;

/// An authenticated connection to the server, shared by every page.
#[derive(Clone)]
pub struct Session {
    pub client: Arc<EmbyClient>,
    pub user_id: String,
    /// Which server it is (downloads are matched per server); set once known.
    pub server_id: Option<String>,
}

#[derive(Clone)]
pub struct Ui {
    inner: Rc<Inner>,
}

struct Inner {
    session: Session,
    nav: adw::NavigationView,
    /// Holds `nav` plus the music player's bar and Now Playing sheet.
    root: adw::BottomSheet,
    music: crate::music::MusicPlayer,
    music_panel: RefCell<Option<music::MusicPanel>>,
    toasts: adw::ToastOverlay,
    player: Player,
    player_page: PlayerPage,
    playback: RefCell<Option<Rc<PlaybackSession>>>,
    /// Bumped by every stop or new play, so a session that finishes
    /// loading after the user moved on is dropped instead of attached.
    load_generation: Cell<u64>,
    /// Bumped whenever watch state may have changed (playback stopped, an
    /// item marked watched or favourite), so pages showing it reload.
    data_generation: Cell<u64>,
    /// Each page's reload hook, so the visible one refreshes at once.
    reloaders: RefCell<Vec<Reloader>>,
    /// A web link (trailer) is playing outside any Emby session.
    playing_link: Cell<bool>,
    /// Reveals and focuses Home's search box.
    search_starter: RefCell<Option<Rc<dyn Fn()>>>,
    live: live::Live,
    on_logout: Box<dyn Fn(bool)>,
}

impl Ui {
    /// `on_logout(expired)` runs when the user logs out, or with `true`
    /// when the server rejects the stored token.
    pub fn new(
        session: Session,
        toasts: adw::ToastOverlay,
        player: Player,
        player_page: PlayerPage,
        on_logout: impl Fn(bool) + 'static,
    ) -> Self {
        let music =
            crate::music::MusicPlayer::new(session.client.clone(), session.user_id.clone(), player);
        let ui = Ui {
            inner: Rc::new(Inner {
                session,
                nav: adw::NavigationView::new(),
                root: adw::BottomSheet::new(),
                music,
                music_panel: RefCell::new(None),
                toasts,
                player,
                player_page,
                playback: RefCell::new(None),
                load_generation: Cell::new(0),
                data_generation: Cell::new(0),
                reloaders: RefCell::new(Vec::new()),
                playing_link: Cell::new(false),
                search_starter: RefCell::new(None),
                live: live::Live::default(),
                on_logout: Box::new(on_logout),
            }),
        };
        crate::tracking::tracker::get().set_session(crate::tracking::tracker::SessionRef {
            client: ui.inner.session.client.clone(),
            user_id: ui.inner.session.user_id.clone(),
            server_id: ui.inner.session.server_id.clone(),
        });
        crate::tracking::tracker::set_notifier({
            let toasts = ui.inner.toasts.downgrade();
            move |message: &str| {
                if let Some(toasts) = toasts.upgrade() {
                    toasts.add_toast(make_toast(message));
                }
            }
        });
        sync_markers::connect_synced();
        frame_probe::attach(&ui.inner.nav);
        // The download badges' first scan, off the main thread.
        crate::downloads::refresh_ids_in_background();
        let home = home::page(&ui);
        track_transitions(&home);
        ui.inner.nav.add(&home);

        // `nav.home` is reachable from every page's header (see `add_header_buttons`).
        let actions = gio::SimpleActionGroup::new();
        let home = gio::SimpleAction::new("home", None);
        let nav = ui.inner.nav.downgrade();
        home.connect_activate(move |_, _| {
            if let Some(nav) = nav.upgrade() {
                nav.pop_to_tag("home");
            }
        });
        actions.add_action(&home);
        ui.inner.nav.insert_action_group("nav", Some(&actions));
        ui.inner.root.set_content(Some(&ui.inner.nav));
        let panel = music::attach(&ui, &ui.inner.music, &ui.inner.root);
        ui.inner.music_panel.replace(Some(panel));
        ui.inner.live.start(&ui);
        ui
    }

    pub fn widget(&self) -> &adw::BottomSheet {
        &self.inner.root
    }

    pub fn music(&self) -> &crate::music::MusicPlayer {
        &self.inner.music
    }

    /// Closes the music panel if it's open; false when it wasn't.
    pub fn close_now_playing(&self) -> bool {
        match self.music_panel() {
            Some(panel) if panel.is_open() => {
                panel.close();
                true
            }
            _ => false,
        }
    }

    /// The music panel (Now Playing + queue), for the controller.
    pub fn music_panel(&self) -> Option<music::MusicPanel> {
        self.inner.music_panel.borrow().clone()
    }

    pub fn session(&self) -> &Session {
        &self.inner.session
    }

    pub fn client(&self) -> Arc<EmbyClient> {
        self.inner.session.client.clone()
    }

    pub fn user_id(&self) -> String {
        self.inner.session.user_id.clone()
    }

    pub fn server_id(&self) -> Option<&str> {
        self.inner.session.server_id.as_deref()
    }

    pub fn toast_overlay(&self) -> &adw::ToastOverlay {
        &self.inner.toasts
    }

    pub fn toast(&self, message: &str) {
        self.inner.toasts.add_toast(make_toast(message));
    }

    /// Reports a failed request: an expired token logs out, anything else
    /// becomes a toast.
    pub fn report_error(&self, context: &str, error: &anyhow::Error) {
        tracing::warn!("{context}: {error:#}");
        if crate::emby::is_unauthorized(error) {
            (self.inner.on_logout)(true);
        } else {
            self.toast(&format!("{context}: {error}"));
        }
    }

    /// The server's live link: messages and what its plugins offer.
    pub fn live(&self) -> &live::Live {
        &self.inner.live
    }

    pub fn logout(&self) {
        (self.inner.on_logout)(false);
    }

    fn push(&self, page: &adw::NavigationPage) {
        // Hooked before the push so its first `showing` already counts.
        track_transitions(page);
        self.inner.nav.push(page);
    }

    /// Opens whatever page fits the item: series overview, playable item
    /// details, or a folder/library listing.
    pub fn open(&self, item: &BaseItem) {
        // A song plays right away, with its album as the queue.
        if item.is_audio() {
            return self.play_song(item);
        }
        self.push(&self.page_for(item));
    }

    fn page_for(&self, item: &BaseItem) -> adw::NavigationPage {
        // An upcoming episode can have no id of its own; if we know its
        // series, open the series instead of a broken details page.
        if item.id.is_empty()
            && let Some(series_id) = &item.series_id
        {
            let series = BaseItem {
                id: series_id.clone(),
                name: item.series_name.clone().unwrap_or_default(),
                item_type: "Series".into(),
                ..Default::default()
            };
            return series::page(self, &series);
        }
        match item.item_type.as_str() {
            "Series" => series::page(self, item),
            "Person" => library_page::person(self, item),
            "Genre" | "Tag" => library_page::category(self, item),
            "MusicAlbum" => album::page(self, item),
            "MusicArtist" => library_page::artist(self, item),
            "Playlist" => playlists::page(self, item),
            "Season" => match &item.series_id {
                Some(series_id) => {
                    let series = BaseItem {
                        id: series_id.clone(),
                        name: item.series_name.clone().unwrap_or_default(),
                        item_type: "Series".into(),
                        ..Default::default()
                    };
                    series::page(self, &series)
                }
                None => library_page::page(self, item),
            },
            _ if item.is_playable() => details::page(self, item),
            _ => library_page::page(self, item),
        }
    }

    /// Results for `term`, on their own page (refinable there).
    pub fn open_search(&self, term: &str) {
        self.push(&search::page(self, term));
    }

    /// Opens the search box in Home's header (going Home first), then runs
    /// `after`. From another page it opens once Home's slide is over: the
    /// header's reveal and the focus change mid-slide drop frames.
    pub fn start_search(&self, after: impl FnOnce() + 'static) {
        let home = self.inner.nav.find_page("home");
        // Tracked before the pop, so this slide already holds the job back.
        if let Some(home) = &home {
            track_transitions(home);
        }
        self.inner.nav.pop_to_tag("home");
        let Some(start) = self.inner.search_starter.borrow().clone() else {
            return;
        };
        let open = move || {
            let _probe = frame_probe::note("home.search");
            start();
            after();
        };
        match home {
            Some(home) => when_settled(&home, "home.search", open),
            None => open(),
        }
    }

    fn set_search_starter(&self, start: impl Fn() + 'static) {
        self.inner.search_starter.replace(Some(Rc::new(start)));
    }

    pub fn open_favorites(&self) {
        self.push(&favorites::page(self));
    }

    pub fn open_history(&self) {
        self.push(&history::page(self));
    }

    pub fn data_generation(&self) -> u64 {
        self.inner.data_generation.get()
    }

    /// Watch state changed: reload the visible page now; the others reload
    /// when they're shown again.
    pub fn data_changed(&self) {
        let generation = self.inner.data_generation.get() + 1;
        self.inner.data_generation.set(generation);
        let visible = self.inner.nav.visible_page();
        let reloaders: Vec<Reloader> = {
            let mut list = self.inner.reloaders.borrow_mut();
            list.retain(|r| r.page.upgrade().is_some());
            list.clone()
        };
        for reloader in reloaders {
            if reloader.page.upgrade() == visible {
                reloader.seen.set(generation);
                (reloader.reload)();
            }
        }
    }

    /// Marks `item` watched/unwatched on the server, then refreshes; the
    /// tracking services follow (unwatched only with "Also sync unwatched").
    /// A season or series syncs every episode it covers.
    pub fn set_played(&self, item: &BaseItem, played: bool) {
        let (client, user_id, id) = (self.client(), self.user_id(), item.id.clone());
        self.update_item_refreshing(
            Some(item.id.clone()),
            async move { client.set_played(&user_id, &id, played).await },
            if played {
                "Marked as watched"
            } else {
                "Marked as unwatched"
            },
        );
        crate::tracking::tracker::get().on_watch_change(
            item,
            if played {
                crate::tracking::Direction::Watched
            } else {
                crate::tracking::Direction::Unwatched
            },
            crate::tracking::tracker::Source::Manual,
        );
    }

    pub fn set_favorite(&self, item: &BaseItem, favorite: bool) {
        let (client, user_id, id) = (self.client(), self.user_id(), item.id.clone());
        self.update_item_refreshing(
            Some(item.id.clone()),
            async move { client.set_favorite(&user_id, &id, favorite).await },
            if favorite {
                "Added to favourites"
            } else {
                "Removed from favourites"
            },
        );
    }

    fn update_item(
        &self,
        request: impl std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
        done: &'static str,
    ) {
        self.update_item_refreshing(None, request, done);
    }

    /// Like `update_item`; with `refresh` (an item id) the card of that item
    /// on screen is redrawn from the server's copy.
    fn update_item_refreshing(
        &self,
        refresh: Option<String>,
        request: impl std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
        done: &'static str,
    ) {
        let ui = self.clone();
        glib::spawn_future_local(async move {
            match crate::runtime::spawn_tokio(request).await {
                Ok(()) => {
                    ui.toast(done);
                    ui.data_changed();
                    // Cards already on screen show the new state without a
                    // reload.
                    if let Some(id) = refresh {
                        let (client, user_id) = (ui.client(), ui.user_id());
                        match crate::runtime::spawn_tokio(async move {
                            client.item(&user_id, &id).await
                        })
                        .await
                        {
                            Ok(fresh) => library::refresh_item(&ui, &fresh),
                            Err(e) => tracing::debug!("couldn't refetch the updated item: {e:#}"),
                        }
                    }
                }
                Err(e) => ui.report_error("Couldn't update the item", &e),
            }
        });
    }

    /// Plays `items` from `start` in the music player (never the video
    /// player: no SVP, browsing carries on).
    pub fn play_music(&self, items: Vec<BaseItem>, start: usize, shuffle: bool) {
        self.stop_playback();
        if self.player_visible() {
            self.inner.nav.pop();
        }
        self.inner.music.play(items, start, shuffle);
    }

    /// Plays everything `item` stands for (album, artist, playlist).
    pub fn play_collection(&self, item: &BaseItem, shuffle: bool) {
        self.with_tracks(item, move |ui, tracks| ui.play_music(tracks, 0, shuffle));
    }

    /// Queues `item`'s tracks after the current one (`next`) or at the end.
    pub fn queue_music(&self, item: &BaseItem, next: bool) {
        let name = item.name.clone();
        self.with_tracks(item, move |ui, tracks| {
            let music = ui.music();
            if !music.is_active() {
                return ui.play_music(tracks, 0, false);
            }
            if next {
                // Each goes right after the current track: insert backwards.
                for track in tracks.into_iter().rev() {
                    music.play_next(track);
                }
            } else {
                for track in tracks {
                    music.add(track);
                }
            }
            ui.toast(&if next {
                format!("{name} plays next")
            } else {
                format!("Added {name} to the queue")
            });
        });
    }

    /// Plays Emby's Instant Mix of songs like `item`.
    pub fn play_instant_mix(&self, item: &BaseItem) {
        let ui = self.clone();
        let id = item.id.clone();
        glib::spawn_future_local(async move {
            let (client, user_id) = (ui.client(), ui.user_id());
            let mix = crate::runtime::spawn_tokio(async move {
                client.instant_mix(&user_id, &id, INSTANT_MIX_SIZE).await
            })
            .await;
            match mix {
                Ok(tracks) if tracks.is_empty() => ui.toast("No Instant Mix for this one"),
                Ok(tracks) => ui.play_music(tracks, 0, false),
                Err(e) => ui.report_error("Couldn't make an Instant Mix", &e),
            }
        });
    }

    pub fn add_to_playlist(&self, item: &BaseItem) {
        playlists::add_dialog(self, item);
    }

    fn with_tracks(&self, item: &BaseItem, then: impl FnOnce(&Ui, Vec<BaseItem>) + 'static) {
        let ui = self.clone();
        let item = item.clone();
        glib::spawn_future_local(async move {
            let (client, user_id) = (ui.client(), ui.user_id());
            let tracks = crate::runtime::spawn_tokio(async move {
                playlists::tracks_of(&client, &user_id, &item).await
            })
            .await;
            match tracks {
                Ok(tracks) if tracks.is_empty() => ui.toast("Nothing to play here"),
                Ok(tracks) => then(&ui, tracks),
                Err(e) => ui.report_error("Couldn't load the tracks", &e),
            }
        });
    }

    /// Plays one song with the rest of its album queued around it.
    fn play_song(&self, song: &BaseItem) {
        let Some(album_id) = song.album_id.clone() else {
            return self.play_music(vec![song.clone()], 0, false);
        };
        let ui = self.clone();
        let song = song.clone();
        glib::spawn_future_local(async move {
            let (client, user_id) = (ui.client(), ui.user_id());
            let tracks = crate::runtime::spawn_tokio(async move {
                client.album_tracks(&user_id, &album_id).await
            })
            .await;
            match tracks {
                Ok(tracks) if !tracks.is_empty() => {
                    let start = tracks.iter().position(|t| t.id == song.id).unwrap_or(0);
                    ui.play_music(tracks, start, false);
                }
                Ok(_) => ui.play_music(vec![song], 0, false),
                Err(e) => ui.report_error("Couldn't load the album", &e),
            }
        });
    }

    /// Plays `item` from `start_ticks` in the player page (songs go to the
    /// music player instead).
    pub fn play(&self, item: &BaseItem, start_ticks: i64) {
        if item.is_audio() {
            return self.play_song(item);
        }
        // Downloaded: from disk, offline or not.
        if let Some(download) = crate::downloads::find(self.server_id(), &item.id) {
            return self.start_download(&download, start_ticks, true);
        }
        // The current session's quality carries over to the next episode;
        // otherwise the configured default applies.
        let quality = self
            .inner
            .playback
            .borrow()
            .as_ref()
            .map(|session| session.quality)
            .unwrap_or_else(|| {
                Quality::from_kbps(
                    Settings::load()
                        .unwrap_or_default()
                        .playback
                        .bitrate_cap_kbps(),
                )
            });
        self.play_with(item, start_ticks, quality, None, true);
    }

    fn play_with(
        &self,
        item: &BaseItem,
        start_ticks: i64,
        quality: Quality,
        audio_stream_index: Option<i32>,
        rewind: bool,
    ) {
        self.inner.music.stop();
        self.stop_playback();
        let page = &self.inner.player_page;
        page.prepare(item, quality, self.player_handlers());
        if self.inner.nav.visible_page().as_ref() != Some(page.page()) {
            self.push(page.page());
        }

        let ui = self.clone();
        let item = item.clone();
        let load = self.inner.load_generation.get();
        glib::spawn_future_local(async move {
            let started = PlaybackSession::start(
                ui.session().clone(),
                ui.inner.player,
                &item,
                start_ticks,
                quality,
                audio_stream_index,
                rewind,
                || ui.load_is_current(load),
            )
            .await;
            if !ui.load_is_current(load) {
                // Backed out or replaced while loading: Emby still gets the
                // Stopped for a session it was told started.
                if let Ok(session) = started {
                    session.stop();
                }
                return;
            }
            match started {
                Ok(session) => ui.attach_session(session),
                Err(e) if e.downcast_ref::<crate::remote::NeedsYtDlp>().is_some() => {
                    ui.open_in_browser(
                        e.downcast_ref::<crate::remote::NeedsYtDlp>()
                            .map(|n| n.0.clone()),
                    );
                    ui.pop_player_page();
                }
                // Streaming a downloaded title failed (offline, say): back
                // to the file.
                Err(e) if let Some(download) = crate::downloads::find(ui.server_id(), &item.id) => {
                    tracing::warn!("streaming a downloaded title failed: {e:#}");
                    ui.toast("Couldn't stream it, playing the download instead");
                    ui.start_download(&download, start_ticks, rewind);
                }
                Err(e) if quality != Quality::Original => {
                    tracing::warn!("transcode failed: {e:#}");
                    ui.toast("Transcoding failed, playing the original instead");
                    ui.play_with(&item, start_ticks, Quality::Original, None, rewind);
                }
                Err(e) => {
                    ui.report_error("Playback failed", &e);
                    ui.pop_player_page();
                }
            }
        });
    }

    fn load_is_current(&self, load: u64) -> bool {
        self.inner.load_generation.get() == load
    }

    /// Makes `session` the playing one, stopping any it replaces.
    fn attach_session(&self, session: Rc<PlaybackSession>) {
        if let Some(old) = self.inner.playback.replace(Some(session.clone())) {
            old.stop();
        }
        self.inner.player_page.attach(session, Some(&self.client()));
    }

    /// Backs out of a failed load, but only if the player page is what's
    /// showing (the user may have gone elsewhere meanwhile).
    fn pop_player_page(&self) {
        if self.inner.nav.visible_page().as_ref() == Some(self.inner.player_page.page()) {
            self.inner.nav.pop();
        }
    }

    /// Callbacks the player page uses to drive playback.
    fn player_handlers(&self) -> Handlers {
        let play = self.downgrade();
        let stopped = self.downgrade();
        let quality = self.downgrade();
        let toast = self.downgrade();
        Handlers {
            play: Box::new(move |item| {
                if let Some(ui) = play.upgrade() {
                    ui.play(item, item.resume_ticks());
                }
            }),
            change_quality: Box::new(move |chosen| {
                if let Some(ui) = quality.upgrade() {
                    ui.change_quality(chosen);
                }
            }),
            stopped: Box::new(move || {
                if let Some(ui) = stopped.upgrade() {
                    ui.stop_playback();
                }
            }),
            toast: Box::new(move |message| {
                if let Some(ui) = toast.upgrade() {
                    ui.toast(message);
                }
            }),
        }
    }

    /// Restarts the current item at the same spot and audio in `quality`:
    /// streamed from the server, except Original for a downloaded title,
    /// which goes back to the file.
    fn change_quality(&self, quality: Quality) {
        let Some(session) = self.inner.playback.borrow().clone() else {
            return;
        };
        let position = session.position_ticks();
        if quality == Quality::Original
            && let Some(download) = crate::downloads::find(self.server_id(), &session.item.id)
        {
            return self.start_download(&download, position, false);
        }
        let audio = session.audio_stream_index();
        let item = session.item.clone();
        self.play_with(&item, position, quality, audio, false);
    }

    /// Plays a downloaded title from its file. Progress still goes to the
    /// server, when it's reachable. Previous/next are the series' real
    /// neighbours when the server answers (each then plays from disk if
    /// downloaded, else streams); offline, the other downloaded episodes.
    pub fn play_download(&self, download: &crate::downloads::Download, start_ticks: i64) {
        self.start_download(download, start_ticks, true);
    }

    /// `rewind`: `start_ticks` is a resume point (not an exact spot).
    fn start_download(
        &self,
        download: &crate::downloads::Download,
        start_ticks: i64,
        rewind: bool,
    ) {
        self.inner.music.stop();
        self.stop_playback();
        let page = &self.inner.player_page;
        page.prepare(&download.item, Quality::Original, self.player_handlers());
        if self.inner.nav.visible_page().as_ref() != Some(page.page()) {
            self.push(page.page());
        }
        let (previous, next) = crate::downloads::neighbours(download);
        let item = &download.item;
        let mut media = crate::playback::LocalMedia {
            target: download.file.to_string_lossy().into_owned(),
            item: item.clone(),
            previous: previous.map(|d| d.item),
            next: next.map(|d| d.item),
            // The same choices as when streaming it.
            override_key: item.series_id.clone().unwrap_or_else(|| item.id.clone()),
            client: Some(self.client()),
            subtitle_files: crate::downloads::subtitles_beside(&download.file)
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
        };
        let series_id = item.series_id.clone();
        let (client, user_id) = (self.client(), self.user_id());
        let ui = self.clone();
        let load = self.inner.load_generation.get();
        glib::spawn_future_local(async move {
            if let Some(series_id) = series_id {
                // Briefly: offline, the downloaded neighbours do.
                let episodes = crate::runtime::spawn_tokio(async move {
                    tokio::time::timeout(
                        std::time::Duration::from_secs(3),
                        client.series_episodes(&series_id, &user_id),
                    )
                    .await
                })
                .await;
                if let Ok(Ok(episodes)) = episodes {
                    let (previous, next) =
                        crate::playback::markers::neighbours(&episodes, &media.item.id);
                    if previous.is_some() || next.is_some() {
                        (media.previous, media.next) = (previous, next);
                    }
                }
            }
            // Backed out while the neighbours were loading.
            if !ui.load_is_current(load) {
                return;
            }
            let started =
                PlaybackSession::start_local(ui.inner.player, media, start_ticks, rewind, || {
                    ui.load_is_current(load)
                })
                .await;
            if !ui.load_is_current(load) {
                if let Ok(session) = started {
                    session.stop();
                }
                return;
            }
            match started {
                Ok(session) => ui.attach_session(session),
                Err(e) => {
                    ui.report_error("Playback failed", &e);
                    ui.pop_player_page();
                }
            }
        });
    }

    pub fn open_downloads(&self) {
        self.push(&downloads::page(self));
    }

    pub fn download(&self, item: &BaseItem) {
        let target = item.clone();
        downloads::ask_quality(self, item, self.widget(), move |ui, quality| {
            downloads::start(ui, &target, quality)
        });
    }

    pub fn delete_download(&self, item: &BaseItem) {
        downloads::remove(self, item);
    }

    /// Runs the auto-download jobs now and every half hour.
    pub fn start_auto_downloads(&self) {
        downloads::start_auto(self);
    }

    pub fn auto_download(&self, item: &BaseItem, parent: &impl IsA<gtk::Widget>) {
        downloads::auto_dialog(self, item, parent);
    }

    /// The Emby item playing in the video player, if any.
    pub fn playing_item_id(&self) -> Option<String> {
        self.inner
            .playback
            .borrow()
            .as_ref()
            .map(|session| session.item.id.clone())
    }

    /// Plays a web link (a movie's YouTube trailer) without an Emby session.
    pub fn play_link(&self, title: &str, url: &str) {
        self.inner.music.stop();
        self.stop_playback();
        let item = BaseItem {
            name: title.to_string(),
            item_type: "Trailer".into(),
            ..Default::default()
        };
        let page = &self.inner.player_page;
        page.prepare(&item, Quality::Original, self.player_handlers());
        if self.inner.nav.visible_page().as_ref() != Some(page.page()) {
            self.push(page.page());
        }
        let ui = self.clone();
        let url = url.to_string();
        let load = self.inner.load_generation.get();
        glib::spawn_future_local(async move {
            let link = url.clone();
            let resolved = crate::runtime::spawn_tokio(async move {
                let options =
                    crate::remote::Options::from_settings(&Settings::load().unwrap_or_default());
                tokio::task::spawn_blocking(move || crate::remote::resolve_link(&link, &options))
                    .await?
            })
            .await;
            if !ui.load_is_current(load) {
                return;
            }
            match resolved {
                Ok(stream) => match ui.inner.player.load_at(
                    &stream.url,
                    0.0,
                    // The link's captions, shown from the start.
                    stream
                        .subtitle
                        .map(crate::player::SubtitleFile::plain)
                        .into_iter()
                        .collect(),
                    stream.audio.as_deref(),
                ) {
                    Ok(()) => ui.inner.playing_link.set(true),
                    Err(e) => {
                        ui.report_error("Playback failed", &e);
                        ui.pop_player_page();
                    }
                },
                Err(e) if e.downcast_ref::<crate::remote::NeedsYtDlp>().is_some() => {
                    ui.open_in_browser(Some(url));
                    ui.pop_player_page();
                }
                Err(e) => {
                    ui.report_error("Playback failed", &e);
                    ui.pop_player_page();
                }
            }
        });
    }

    /// Falls back to the browser for links mpv can't open without yt-dlp.
    fn open_in_browser(&self, url: Option<String>) {
        let Some(url) = url else { return };
        // Server text: only web links reach the OS's URI handlers.
        let opened = if crate::remote::is_web_link(&url) {
            gio::AppInfo::launch_default_for_uri(&url, None::<&gio::AppLaunchContext>)
                .map_err(|e| e.to_string())
        } else {
            Err("not a web link".to_string())
        };
        match opened {
            Ok(()) => self.toast("Opened in your browser; install yt-dlp to play trailers here"),
            Err(e) => self.toast(&format!("Couldn't open {url}: {e}")),
        }
    }

    /// Stops playback and waits briefly for Emby to get the final
    /// position, for window close.
    pub fn stop_playback_and_wait(&self) {
        let generation = &self.inner.load_generation;
        generation.set(generation.get() + 1);
        self.inner.music.stop_and_wait();
        if let Some(session) = self.inner.playback.take() {
            session.stop_and_wait();
        }
    }

    /// Stops the current playback session, if any, and reports it.
    pub fn stop_playback(&self) {
        let generation = &self.inner.load_generation;
        generation.set(generation.get() + 1);
        if self.inner.playing_link.replace(false)
            && let Err(e) = self.inner.player.stop()
        {
            tracing::warn!("{e:#}");
        }
        if let Some(session) = self.inner.playback.take() {
            session.stop();
            let generation = &self.inner.data_generation;
            generation.set(generation.get() + 1);
            downloads::sync_auto_soon(self);
        }
    }
}

#[derive(Clone)]
struct Reloader {
    page: glib::WeakRef<adw::NavigationPage>,
    reload: Rc<dyn Fn()>,
    /// The data generation this page last loaded at.
    seen: Rc<Cell<u64>>,
}

/// Like [`reload_on_change`], but also reloads every time `page` comes
/// back into view (Home: something new may have been added or watched).
fn reload_on_show(ui: &Ui, page: &adw::NavigationPage, reload: impl Fn() + 'static) {
    let reload = Rc::new(reload);
    let reloader = Reloader {
        page: page.downgrade(),
        reload: reload.clone(),
        seen: Rc::new(Cell::new(ui.data_generation())),
    };
    ui.inner.reloaders.borrow_mut().push(reloader);
    // The first showing is the page's initial load, done by its builder.
    let first = Cell::new(true);
    page.connect_showing(move |_| {
        if !first.replace(false) {
            reload();
        }
    });
}

const SETTLE_KEY: &str = "embyclientplus-settle";

type SettleState = Rc<RefCell<settle::Settle<Box<dyn FnOnce()>>>>;

/// Tracks `page`'s slides (once per page), so work for it can wait for them.
fn track_transitions(page: &adw::NavigationPage) -> SettleState {
    // SAFETY: this key is only ever stored and read as `SettleState`; cloned
    // out immediately.
    let known = unsafe {
        page.data::<SettleState>(SETTLE_KEY)
            .map(|state| state.as_ref().clone())
    };
    if let Some(state) = known {
        return state;
    }
    let state = SettleState::default();
    // SAFETY: see above.
    unsafe { page.set_data(SETTLE_KEY, state.clone()) };
    page.connect_showing({
        let state = state.clone();
        move |page| {
            state.borrow_mut().started(Instant::now());
            frame_probe::slide_started(page);
            arm_deadline(page, &state);
        }
    });
    page.connect_hiding({
        let state = state.clone();
        move |_| state.borrow_mut().started(Instant::now())
    });
    page.connect_shown({
        let state = state.clone();
        move |page| {
            frame_probe::slide_ended(page, false);
            let jobs = state.borrow_mut().shown();
            for job in jobs {
                job();
            }
        }
    });
    page.connect_hidden({
        let state = state.clone();
        move |page| {
            state.borrow_mut().hidden();
            frame_probe::slide_ended(page, true);
        }
    });
    state
}

fn is_visible(page: &adw::NavigationPage) -> bool {
    page.ancestor(adw::NavigationView::static_type())
        .and_downcast::<adw::NavigationView>()
        .and_then(|nav| nav.visible_page())
        .as_ref()
        == Some(page)
}

/// Safety net: runs queued work after a second when `shown` never comes, so
/// no page stays blank.
fn arm_deadline(page: &adw::NavigationPage, state: &SettleState) {
    if state.borrow_mut().arm() {
        schedule_deadline(page.downgrade(), state.clone(), settle::SAFETY_NET);
    }
}

fn schedule_deadline(
    page: glib::WeakRef<adw::NavigationPage>,
    state: SettleState,
    delay: Duration,
) {
    glib::timeout_add_local_once(delay, move || {
        let Some(page) = page.upgrade() else {
            return;
        };
        let deadline = state
            .borrow_mut()
            .deadline(is_visible(&page), Instant::now());
        match deadline {
            // A later slide of this page is still running.
            settle::Deadline::Rearm(rest) => schedule_deadline(page.downgrade(), state, rest),
            settle::Deadline::Run(jobs) => {
                if !jobs.is_empty() {
                    tracing::debug!("settle: {} job(s) ran without a shown signal", jobs.len());
                }
                for job in jobs {
                    job();
                }
            }
        }
    });
}

/// Runs `f` now if `page` is visible and not sliding, else after its next
/// `shown` (only the newest `f` per `key`).
pub(super) fn when_settled(
    page: &adw::NavigationPage,
    key: &'static str,
    f: impl FnOnce() + 'static,
) {
    submit_settled(page, Some(key), Box::new(f));
}

/// Resolves once `page` is visible and not sliding, or once it's dropped;
/// callers re-check liveness after it. The future holds no page, so one popped
/// while waiting can still be freed.
pub(super) fn settled(page: &adw::NavigationPage) -> impl Future<Output = ()> + use<> {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    // Never coalesced: two waiters on one page both get through.
    submit_settled(
        page,
        None,
        Box::new(move || {
            let _ = tx.send(());
        }),
    );
    async move {
        let _ = rx.await;
    }
}

fn submit_settled(page: &adw::NavigationPage, key: Option<&'static str>, job: Box<dyn FnOnce()>) {
    let state = track_transitions(page);
    let jobs = state.borrow_mut().submit(key, job, is_visible(page));
    if jobs.is_empty() {
        arm_deadline(page, &state);
    }
    for job in jobs {
        job();
    }
}

/// Re-runs `reload` when watch state changed: immediately if `page` is
/// visible, otherwise when it's shown again (e.g. after playback).
fn reload_on_change(ui: &Ui, page: &adw::NavigationPage, reload: impl Fn() + 'static) {
    let reloader = Reloader {
        page: page.downgrade(),
        reload: Rc::new(reload),
        seen: Rc::new(Cell::new(ui.data_generation())),
    };
    ui.inner.reloaders.borrow_mut().push(reloader.clone());
    let ui = ui.downgrade();
    page.connect_showing(move |_| {
        if let Some(ui) = ui.upgrade() {
            let generation = ui.data_generation();
            if reloader.seen.replace(generation) != generation {
                (reloader.reload)();
            }
        }
    });
}

/// Weak handle for closures stored inside widgets the `Ui` owns.
#[derive(Clone)]
pub struct WeakUi(std::rc::Weak<Inner>);

impl WeakUi {
    pub fn upgrade(&self) -> Option<Ui> {
        self.0.upgrade().map(|inner| Ui { inner })
    }
}

impl Ui {
    pub fn downgrade(&self) -> WeakUi {
        WeakUi(Rc::downgrade(&self.inner))
    }
}

/// A page with a header bar over scrollable content.
fn scrolled_page(
    title: &str,
    tag: Option<&str>,
    header: &adw::HeaderBar,
    content: &impl IsA<gtk::Widget>,
) -> adw::NavigationPage {
    let scrolled = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(content)
        .vexpand(true)
        .build();
    if tag != Some("home") {
        add_header_buttons(header);
    }
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(header);
    toolbar.set_content(Some(&scrolled));
    let page = adw::NavigationPage::new(&toolbar, title);
    if let Some(tag) = tag {
        page.set_tag(Some(tag));
    }
    page
}

const TAB_STEP_KEY: &str = "embyclientplus-tab-step";
const MENU_KEY: &str = "embyclientplus-card-menu";

type Hook<T> = Rc<dyn Fn(T)>;

/// Lets the controller's previous/next-tab buttons step through `page`'s
/// tabs or seasons.
fn set_tab_stepper(page: &adw::NavigationPage, step: impl Fn(bool) + 'static) {
    let hook: Hook<bool> = Rc::new(step);
    // SAFETY: this key is only ever stored and read as `Hook<bool>`.
    unsafe { page.set_data(TAB_STEP_KEY, hook) };
}

const FOCUS_HOOK_KEY: &str = "embyclientplus-focus-hook";

type FocusHook = Rc<dyn Fn() -> bool>;

/// Where the controller's cursor starts on `page` (e.g. a series' first
/// episode), instead of the first item; `focus` returns false while that
/// isn't there yet.
fn set_focus_hook(page: &adw::NavigationPage, focus: impl Fn() -> bool + 'static) {
    let hook: FocusHook = Rc::new(focus);
    // SAFETY: this key is only ever stored and read as `FocusHook`.
    unsafe { page.set_data(FOCUS_HOOK_KEY, hook) };
}

fn focus_hook(page: &adw::NavigationPage) -> Option<FocusHook> {
    // SAFETY: see `set_focus_hook`; cloned out immediately.
    unsafe {
        page.data::<FocusHook>(FOCUS_HOOK_KEY)
            .map(|hook| hook.as_ref().clone())
    }
}

const TAB_LABEL_KEY: &str = "embyclientplus-tab-label";

/// What LB/RB step through on `page`, for the controller legend.
fn set_tab_label(page: &adw::NavigationPage, label: &'static str) {
    // SAFETY: this key is only ever stored and read as `&'static str`.
    unsafe { page.set_data(TAB_LABEL_KEY, label) };
}

fn tab_label(page: &adw::NavigationPage) -> &'static str {
    // SAFETY: see `set_tab_label`; copied out immediately.
    unsafe {
        page.data::<&'static str>(TAB_LABEL_KEY)
            .map(|label| *label.as_ref())
            .unwrap_or("Tabs")
    }
}

fn tab_stepper(page: &adw::NavigationPage) -> Option<Hook<bool>> {
    // SAFETY: see `set_tab_stepper`; cloned out immediately.
    unsafe {
        page.data::<Hook<bool>>(TAB_STEP_KEY)
            .map(|hook| hook.as_ref().clone())
    }
}

/// Lets the controller's menu button open a card's context menu.
fn set_menu_opener(widget: &gtk::Widget, open: impl Fn(()) + 'static) {
    let hook: Hook<()> = Rc::new(open);
    // SAFETY: this key is only ever stored and read as `Hook<()>`.
    unsafe { widget.set_data(MENU_KEY, hook) };
}

fn menu_opener(widget: &gtk::Widget) -> Option<Hook<()>> {
    // SAFETY: see `set_menu_opener`; cloned out immediately.
    unsafe {
        widget
            .data::<Hook<()>>(MENU_KEY)
            .map(|hook| hook.as_ref().clone())
    }
}

impl Ui {
    pub fn nav(&self) -> &adw::NavigationView {
        &self.inner.nav
    }

    pub fn player_visible(&self) -> bool {
        self.inner.nav.visible_page().as_ref() == Some(self.inner.player_page.page())
    }

    pub fn player_page(&self) -> &PlayerPage {
        &self.inner.player_page
    }

    /// Steps the visible page's tabs/seasons, if it has any.
    pub fn step_tabs(&self, forward: bool) {
        if let Some(page) = self.inner.nav.visible_page()
            && let Some(step) = tab_stepper(&page)
        {
            step(forward);
        }
    }
}

/// Opens the context menu of the card `widget` belongs to, if any.
pub fn open_card_menu(widget: &gtk::Widget) -> bool {
    // The focus may be the grid cell around the card, or inside the card.
    let mut candidates = vec![widget.clone()];
    let mut child = widget.first_child();
    for _ in 0..2 {
        if let Some(c) = child {
            candidates.push(c.clone());
            child = c.first_child();
        }
    }
    let mut ancestor = widget.parent();
    while let Some(a) = ancestor {
        candidates.push(a.clone());
        ancestor = a.parent();
    }
    for candidate in candidates {
        if let Some(open) = menu_opener(&candidate) {
            open(());
            return true;
        }
    }
    false
}

/// Home beside the header's back button and Preferences at the end
/// (Start and Ctrl+, open Preferences anywhere too).
fn add_header_buttons(header: &adw::HeaderBar) {
    header.pack_start(
        &gtk::Button::builder()
            .icon_name(crate::ui::icons::HOME)
            .tooltip_text("Home")
            .action_name("nav.home")
            .build(),
    );
    header.pack_end(
        &gtk::Button::builder()
            .icon_name(crate::ui::icons::SETTINGS)
            .tooltip_text("Preferences")
            .action_name("app.preferences")
            .build(),
    );
}

/// Height of the fan-art banner on series and details pages.
const BANNER_HEIGHT: i32 = 360;

/// UI scale limits and step (Home's −/+ buttons).
pub const UI_SCALE_MIN: f64 = 0.5;
pub const UI_SCALE_MAX: f64 = 2.0;
pub const UI_SCALE_STEP: f64 = 0.1;

thread_local! {
    static UI_SCALE: Cell<f64> = const { Cell::new(1.0) };
    /// The font DPI before any scaling, in GTK's 1024ths.
    static BASE_DPI: Cell<i32> = const { Cell::new(0) };
}

/// The UI scale in effect; 1.0 as designed.
pub fn ui_scale() -> f64 {
    UI_SCALE.get()
}

/// `px` at the UI scale: artwork and card sizes go through this.
pub fn scaled(px: i32) -> i32 {
    (f64::from(px) * ui_scale()).round() as i32
}

/// Sets the UI scale: text right away (through the font DPI), artwork as
/// pages are built (see [`scaled`]).
pub fn apply_ui_scale(scale: f64) {
    let scale = scale.clamp(UI_SCALE_MIN, UI_SCALE_MAX);
    UI_SCALE.set(scale);
    let Some(settings) = gtk::Settings::default() else {
        return;
    };
    if BASE_DPI.get() == 0 {
        let dpi = settings.gtk_xft_dpi();
        BASE_DPI.set(if dpi > 0 { dpi } else { 96 * 1024 });
    }
    settings.set_gtk_xft_dpi((f64::from(BASE_DPI.get()) * scale).round() as i32);
}

/// Pins `picture` to exactly `width`×`height`. A `gtk::Picture` reports
/// its image's own size as its natural size, so without a cap the layout
/// grows it to whatever resolution the server sent.
/// The "downloaded" badge for a picture's top-right corner.
fn download_badge() -> gtk::Image {
    gtk::Image::builder()
        .icon_name(icons::DOWNLOAD)
        .halign(gtk::Align::End)
        .valign(gtk::Align::Start)
        .margin_top(6)
        .margin_end(6)
        .tooltip_text("Downloaded")
        .css_classes(["download-badge"])
        .build()
}

/// A dialog in the app's own style, like Preferences and Profile: a
/// header bar titled `title` with the close button (which cancels), over
/// `groups`. Libadwaita's alert dialogs look different, so none are used.
fn form_dialog(title: &str, groups: &[&adw::PreferencesGroup]) -> adw::Dialog {
    let page = adw::PreferencesPage::new();
    for group in groups {
        page.add(*group);
    }
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&page));
    adw::Dialog::builder()
        .title(title)
        .content_width(520)
        .child(&toolbar)
        .build()
}

/// A dialog's action, as a button row: `suggested-action` or
/// `destructive-action`.
fn action_row(title: &str, style: &str) -> adw::ButtonRow {
    adw::ButtonRow::builder()
        .title(title)
        .css_classes([style])
        .build()
}

/// A group holding just `rows` (a dialog's actions).
fn actions_group(rows: &[&adw::ButtonRow]) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::new();
    for row in rows {
        group.add(*row);
    }
    group
}

fn fixed_picture(picture: &gtk::Picture, width: i32, height: i32) -> adw::Clamp {
    let (width, height) = (scaled(width), scaled(height));
    picture.set_size_request(width, height);
    let clamp = |orientation, size, child: &gtk::Widget| {
        adw::Clamp::builder()
            .orientation(orientation)
            // Pixels, like the size request: Clamp's default unit grows
            // with the font DPI, so a wide image (an artist's logo) got
            // more room than a portrait one, and circles became ovals.
            .unit(adw::LengthUnit::Px)
            .maximum_size(size)
            .tightening_threshold(size)
            .child(child)
            .build()
    };
    let horizontal = clamp(gtk::Orientation::Horizontal, width, picture.upcast_ref());
    clamp(gtk::Orientation::Vertical, height, horizontal.upcast_ref())
}

/// A dim type icon for `picture`, shown only while it has no image. Add it
/// as an overlay on the picture's frame.
fn placeholder_for(picture: &gtk::Picture, icon: &str) -> gtk::Image {
    let placeholder = gtk::Image::builder()
        .icon_name(icon)
        .pixel_size(48)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .can_target(false)
        .css_classes(["dim-label", "art-placeholder"])
        .visible(picture.paintable().is_none())
        .build();
    let weak = placeholder.downgrade();
    picture.connect_paintable_notify(move |picture| {
        if let Some(placeholder) = weak.upgrade() {
            placeholder.set_visible(picture.paintable().is_none());
        }
    });
    placeholder
}

/// The picture inside a [`fixed_picture`] wrapper.
fn fixed_picture_child(wrapper: &gtk::Widget) -> Option<gtk::Picture> {
    wrapper
        .downcast_ref::<adw::Clamp>()?
        .child()?
        .downcast_ref::<adw::Clamp>()?
        .child()?
        .downcast()
        .ok()
}

/// A full-width fan-art banner of fixed height.
fn banner() -> (gtk::Picture, adw::Clamp) {
    let picture = gtk::Picture::builder()
        .content_fit(gtk::ContentFit::Cover)
        .height_request(scaled(BANNER_HEIGHT))
        .hexpand(true)
        .build();
    let clamp = adw::Clamp::builder()
        .orientation(gtk::Orientation::Vertical)
        .maximum_size(scaled(BANNER_HEIGHT))
        .tightening_threshold(scaled(BANNER_HEIGHT))
        .child(&picture)
        .build();
    (picture, clamp)
}

/// Centered spinner shown while a page's first request is in flight.
fn loading() -> gtk::Widget {
    adw::Spinner::builder()
        .width_request(48)
        .height_request(48)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .vexpand(true)
        .build()
        .upcast()
}

/// Removes every child of a box.
fn clear(container: &gtk::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

/// "1 h 24 min" / "24 min" from Emby's 100ns ticks.
/// "1.4 GB", or "350 MB" under a gigabyte.
pub fn format_size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1e9)
    } else {
        format!("{:.0} MB", bytes as f64 / 1e6)
    }
}

/// "3 Oct 2026" from an Emby date ("2026-10-03T00:00:00.0000000Z").
/// `text` for a wrapping label: non-breaking spaces (from HTML `&nbsp;` in
/// metadata) become plain ones, or a paragraph can't wrap and pushes the
/// whole page wider than the window.
pub fn plain_spaces(text: &str) -> String {
    text.replace(['\u{a0}', '\u{202f}', '\u{2007}'], " ")
}

pub fn format_date(iso: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let date = iso.get(..10)?;
    let mut parts = date.split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month: usize = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    // Emby's "unknown" placeholder.
    if year < 1900 {
        return None;
    }
    Some(format!(
        "{day} {} {year}",
        MONTHS.get(month.checked_sub(1)?)?
    ))
}

fn format_runtime(ticks: i64) -> String {
    let minutes = (ticks / crate::playback::TICKS_PER_SECOND / 60).max(0);
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

/// "1:02:03" / "12:34" playback timestamp from ticks.
fn format_timestamp(ticks: i64) -> String {
    let total = (ticks / crate::playback::TICKS_PER_SECOND).max(0);
    let (h, m, s) = (total / 3600, total / 60 % 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: i64 = crate::playback::TICKS_PER_SECOND;

    #[test]
    fn date_formatting() {
        assert_eq!(
            format_date("2026-10-03T00:00:00.0000000Z").as_deref(),
            Some("3 Oct 2026")
        );
        assert_eq!(format_date("0001-01-01T00:00:00.0000000Z"), None);
        assert_eq!(format_date("garbage"), None);
    }

    #[test]
    fn runtime_formatting() {
        assert_eq!(format_runtime(24 * 60 * SECOND), "24 min");
        assert_eq!(format_runtime(120 * 60 * SECOND), "2 h");
        assert_eq!(format_runtime(84 * 60 * SECOND), "1 h 24 min");
    }

    #[test]
    fn timestamp_formatting() {
        assert_eq!(format_timestamp(754 * SECOND), "12:34");
        assert_eq!(format_timestamp(3723 * SECOND), "1:02:03");
        assert_eq!(format_timestamp(-5), "0:00");
    }
}
