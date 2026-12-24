//! Handoff from the browse UI to the player: negotiates a stream with Emby,
//! loads it into mpv with the right tracks and SVP state, and keeps the
//! server's session/resume state current.

pub mod markers;
pub mod tracks;

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gtk::glib;

use crate::config::{FrameGenBackend, Settings};
use crate::db::{Db, ItemType, TitleOverride};
use crate::emby::EmbyClient;
use crate::emby::models::{BaseItem, MediaSource, ProgressRequest, StoppedRequest};
use crate::emby::playback_info::StreamRequest;
use crate::frame_gen::resolve_backend;
use crate::player::{Player, SubtitleFile, Track, TrackKind};
use crate::runtime::{block_on_timeout, spawn_detached, spawn_tokio};
use crate::ui::Session;
use markers::{Markers, neighbours};
use tracks::{SUBTITLES_OFF, SubtitleStart};

/// Emby positions are in 100ns ticks.
pub const TICKS_PER_SECOND: i64 = 10_000_000;

const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);
/// How long closing the window may wait for the final Stopped report.
const STOP_REPORT_TIMEOUT: Duration = Duration::from_secs(2);

/// Stream quality: the original file, or a server transcode capped at a
/// bitrate (kbps). Picked per session, not remembered (it's about the
/// network); the configured default applies at the start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quality {
    #[default]
    Original,
    Kbps(u32),
}

/// The choices offered, best first (the same steps as Emby's web player).
pub const QUALITIES: [Quality; 13] = [
    Quality::Original,
    Quality::Kbps(40_000),
    Quality::Kbps(20_000),
    Quality::Kbps(10_000),
    Quality::Kbps(8_000),
    Quality::Kbps(6_000),
    Quality::Kbps(4_000),
    Quality::Kbps(3_000),
    Quality::Kbps(2_000),
    Quality::Kbps(1_500),
    Quality::Kbps(1_000),
    Quality::Kbps(720),
    Quality::Kbps(420),
];

impl Quality {
    /// "Original", "10 Mbps", "720p · 4 Mbps", "360p · 720 kbps".
    pub fn label(self) -> String {
        let Quality::Kbps(kbps) = self else {
            return "Original".to_string();
        };
        let rate = if kbps >= 1_000 {
            let mbps = f64::from(kbps) / 1_000.0;
            format!("{} Mbps", format!("{mbps:.1}").trim_end_matches(".0"))
        } else {
            format!("{kbps} kbps")
        };
        match self.max_height() {
            Some(height) => format!("{height}p · {rate}"),
            None => rate,
        }
    }

    /// From config's bitrate cap in kbps (0 = original).
    pub fn from_kbps(kbps: u32) -> Self {
        if kbps == 0 {
            Quality::Original
        } else {
            Quality::Kbps(kbps)
        }
    }

    pub fn kbps(self) -> u32 {
        match self {
            Quality::Original => 0,
            Quality::Kbps(kbps) => kbps,
        }
    }

    fn max_bitrate(self) -> Option<i64> {
        match self {
            Quality::Original => None,
            Quality::Kbps(kbps) => Some(i64::from(kbps) * 1_000),
        }
    }

    /// The tallest picture worth sending at this bitrate; above ~6 Mbps
    /// the source size is fine. Without a cap the server squeezes 1080p
    /// into the bitrate, which looks far worse than a smaller picture.
    pub fn max_height(self) -> Option<u32> {
        match self.kbps() {
            0 | 6_000.. => None,
            3_000..6_000 => Some(720),
            1_500..3_000 => Some(480),
            700..1_500 => Some(360),
            _ => Some(240),
        }
    }

    fn play_method(self) -> &'static str {
        match self {
            Quality::Original => "DirectStream",
            Quality::Kbps(_) => "Transcode",
        }
    }
}

/// A row in the audio/subtitle menus.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackEntry {
    pub id: i64,
    pub label: String,
    pub selected: bool,
}

/// What [`PlaybackSession::start_local`] plays.
pub struct LocalMedia {
    /// A file path or URL.
    pub target: String,
    /// Stands in for an Emby item: name, chapters, episode numbers.
    pub item: BaseItem,
    pub previous: Option<BaseItem>,
    pub next: Option<BaseItem>,
    /// Where per-title choices (SVP, tracks, volume, shaders) are kept.
    pub override_key: String,
    /// The server a downloaded title came from: progress and watched state
    /// still go there (when it's reachable). `None` for plain files.
    pub client: Option<Arc<EmbyClient>>,
    /// Subtitle files to load with it (a download's saved subtitles).
    pub subtitle_files: Vec<String>,
}

/// Where a session's video comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Streamed from the Emby server.
    Server,
    /// A downloaded copy of an Emby title (progress still reported).
    Download,
    /// A file opened in the standalone player.
    File,
    /// A web link (a trailer, a video page).
    Link,
}

/// One playing item, from load until it's stopped or replaced.
pub struct PlaybackSession {
    /// `None` for local files and links: nothing is reported anywhere.
    client: Option<Arc<EmbyClient>>,
    pub origin: Origin,
    player: Player,
    /// The item with its chapters.
    pub item: BaseItem,
    pub markers: Markers,
    pub previous: Option<BaseItem>,
    pub next: Option<BaseItem>,
    pub quality: Quality,
    /// Episodes remember choices per series, everything else per item.
    override_key: String,
    override_type: ItemType,
    source: MediaSource,
    play_session_id: String,
    /// Emby subtitle streams loaded as separate files: (stream index, url).
    external_subtitles: Vec<(i32, String)>,
    last_ticks: Cell<i64>,
    timer: RefCell<Option<glib::SourceId>>,
    stopped: Cell<bool>,
    /// Played to its end: the final report says so, not the last tick.
    ended: Cell<bool>,
    /// HDR source: SVP stays off unless the title explicitly enables it.
    pub hdr: bool,
    /// Shader groups found when playback started (none for music).
    shader_groups: Vec<crate::shaders::Group>,
    /// The volume this title started at, so only real changes are saved.
    start_volume: Cell<f64>,
    /// This title's intro mode (see TitleOverride::auto_skip).
    auto_skip: Cell<Option<bool>>,
    /// The library's language defaults (server titles only).
    library_defaults: Option<TitleOverride>,
}

impl PlaybackSession {
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        session: Session,
        player: Player,
        item: &BaseItem,
        start_ticks: i64,
        quality: Quality,
        audio_stream_index: Option<i32>,
        rewind: bool,
        wanted: impl Fn() -> bool,
    ) -> Result<Rc<Self>> {
        let start_ticks = resume_start(start_ticks, rewind);
        let client = session.client.clone();
        let user_id = session.user_id.clone();
        let item_id = item.id.clone();
        let series_id = item.series_id.clone();
        let request = StreamRequest {
            start_ticks,
            max_bitrate: quality.max_bitrate(),
            max_height: quality.max_height(),
            audio_stream_index,
            media_source_id: chosen_version(&item_id),
        };
        let wanted_source = request.media_source_id.clone();
        let (item, episodes, info) = spawn_tokio({
            let client = client.clone();
            async move {
                let episodes = async {
                    match &series_id {
                        Some(series_id) => client.series_episodes(series_id, &user_id).await,
                        None => Ok(Vec::new()),
                    }
                };
                let (item, episodes, info) = tokio::join!(
                    client.item_with_chapters(&user_id, &item_id),
                    episodes,
                    client.get_playback_info(&user_id, &item_id, &request),
                );
                // Neighbours are a nicety; playback goes ahead without them.
                let episodes = episodes.unwrap_or_else(|e| {
                    tracing::warn!("episode list failed: {e:#}");
                    Vec::new()
                });
                Ok::<_, anyhow::Error>((item?, episodes, info?))
            }
        })
        .await?;

        let source = pick_source(info.media_sources, wanted_source.as_deref())
            .context("Emby returned no playable media source for this item")?;
        let mut external_audio = None;
        let mut web_captions = None;
        let url = match quality {
            // Trailers and other links elsewhere play from their own URL.
            _ if source.is_remote => {
                let path = source.path.clone().context("this item has no address")?;
                let options =
                    crate::remote::Options::from_settings(&Settings::load().unwrap_or_default());
                let stream = spawn_tokio(async move {
                    tokio::task::spawn_blocking(move || {
                        crate::remote::resolve_link(&path, &options)
                    })
                    .await?
                })
                .await?;
                external_audio = stream.audio;
                web_captions = stream.subtitle;
                stream.url
            }
            Quality::Original => client.direct_stream_url(&item.id, &source.id)?,
            Quality::Kbps(_) => client.resolve_transcoding_url(&without_burned_subtitles(
                source
                    .transcoding_url
                    .as_deref()
                    .context("Emby didn't offer a transcode for this item")?,
            )),
        };
        let subtitle_files = subtitle_files(&client, &item.id, &source, quality)?;
        let external_subtitles: Vec<(i32, String)> = subtitle_files
            .iter()
            .map(|(index, file)| (*index, file.url.clone()))
            .collect();
        let hdr = crate::emby::models::is_hdr(&source.media_streams);
        let (previous, next) = neighbours(&episodes, &item.id);
        let (override_key, override_type) = title_key(&item);
        let auto_skip = remembered_for(&override_key).and_then(|o| o.auto_skip);
        let library_defaults = if source.is_remote {
            None
        } else {
            library_defaults_for(&client, &session.user_id, &item.id, &override_key).await
        };

        // Nothing to sharpen or upscale in music.
        let shader_groups = if item.is_audio() {
            Vec::new()
        } else {
            crate::shaders::groups()
        };
        let session = Rc::new(PlaybackSession {
            client: Some(client),
            origin: Origin::Server,
            player,
            markers: Markers::from_chapters(&item.chapters),
            item,
            previous,
            next,
            quality,
            override_key,
            override_type,
            source,
            play_session_id: info.play_session_id,
            external_subtitles,
            last_ticks: Cell::new(start_ticks),
            timer: RefCell::new(None),
            stopped: Cell::new(false),
            ended: Cell::new(false),
            hdr,
            shader_groups,
            start_volume: Cell::new(player.volume()),
            auto_skip: Cell::new(auto_skip),
            library_defaults,
        });

        // The user moved on while this loaded: leave mpv to the newer start.
        if !wanted() {
            anyhow::bail!("superseded by a newer start");
        }
        session.set_up_player()?;
        let subtitles: Vec<SubtitleFile> = subtitle_files
            .into_iter()
            .map(|(_, file)| file)
            .chain(web_captions.map(SubtitleFile::plain))
            .collect();
        player.load_at(
            &url,
            start_ticks as f64 / TICKS_PER_SECOND as f64,
            subtitles,
            external_audio.as_deref(),
        )?;
        session.report_playing();
        session.start_progress_timer();
        Ok(session)
    }

    /// Plays a local file, or a link (a video page through yt-dlp), with
    /// the same player setup as an Emby title but no server: `media` says
    /// what it is and where per-title choices are kept.
    pub async fn start_local(
        player: Player,
        media: LocalMedia,
        start_ticks: i64,
        rewind: bool,
        wanted: impl Fn() -> bool,
    ) -> Result<Rc<Self>> {
        let start_ticks = resume_start(start_ticks, rewind);
        let target = media.target.clone();
        let subtitle_files = media.subtitle_files.clone();
        let options = crate::remote::Options::from_settings(&Settings::load().unwrap_or_default());
        let stream = spawn_tokio(async move {
            tokio::task::spawn_blocking(move || crate::remote::resolve(&target, &options)).await?
        })
        .await?;
        // A download keeps the server's description of its file, so HDR and
        // the track labels work as when streaming; plain files have none.
        let source = match media.item.media_sources.first() {
            Some(source) => MediaSource {
                is_remote: false,
                ..source.clone()
            },
            None => MediaSource {
                id: media.item.id.clone(),
                ..Default::default()
            },
        };
        let hdr = crate::emby::models::is_hdr(&source.media_streams);
        let origin = if media.client.is_some() {
            Origin::Download
        } else if media.target.contains("://") {
            Origin::Link
        } else {
            Origin::File
        };
        let auto_skip = remembered_for(&media.override_key).and_then(|o| o.auto_skip);
        let session = Rc::new(PlaybackSession {
            client: media.client,
            origin,
            player,
            markers: Markers::from_chapters(&media.item.chapters),
            item: media.item,
            previous: media.previous,
            next: media.next,
            quality: Quality::Original,
            override_key: media.override_key,
            override_type: ItemType::Series,
            source,
            play_session_id: String::new(),
            external_subtitles: Vec::new(),
            last_ticks: Cell::new(start_ticks),
            timer: RefCell::new(None),
            stopped: Cell::new(false),
            ended: Cell::new(false),
            hdr,
            shader_groups: crate::shaders::groups(),
            start_volume: Cell::new(player.volume()),
            auto_skip: Cell::new(auto_skip),
            library_defaults: None,
        });
        // The user moved on while this loaded: leave mpv to the newer start.
        if !wanted() {
            anyhow::bail!("superseded by a newer start");
        }
        session.set_up_player()?;
        let subtitles: Vec<SubtitleFile> = stream
            .subtitle
            .map(SubtitleFile::plain)
            .into_iter()
            .chain(subtitle_files.into_iter().map(SubtitleFile::beside_video))
            .collect();
        player.load_at(
            &stream.url,
            start_ticks as f64 / TICKS_PER_SECOND as f64,
            subtitles,
            stream.audio.as_deref(),
        )?;
        if session.client.is_some() {
            session.report_playing();
            session.start_progress_timer();
        }
        Ok(session)
    }

    /// Reports the position to Emby every so often while playing.
    fn start_progress_timer(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local(PROGRESS_INTERVAL, move || match weak.upgrade() {
            Some(session) => {
                session.report_progress(Some("TimeUpdate"));
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
        self.timer.replace(Some(timer));
    }

    /// SVP, smoothing, picture quality, volume and shaders for this title,
    /// before its file loads.
    fn set_up_player(&self) -> Result<()> {
        let (player, settings) = (self.player, Settings::load().unwrap_or_default());
        // Nothing to interpolate in music.
        let svp = self.svp_enabled() && !self.item.is_audio();
        if svp && settings.frame_gen.auto_start_svp() {
            crate::svp::ensure_running();
        }
        player.set_svp(settings.frame_gen.socket(), svp)?;
        apply_smoothing(player, svp);
        if let Err(e) = player.apply_video(&settings.video) {
            tracing::warn!("{e:#}");
        }
        crate::player::diag::apply_display_rate(player);
        // Each title keeps its own volume (music keeps the player's).
        if !self.item.is_audio() {
            let volume = self
                .remembered()
                .and_then(|o| o.volume)
                .unwrap_or(settings.playback.default_volume);
            if let Err(e) = player.set_volume(volume) {
                tracing::warn!("{e:#}");
            }
            self.start_volume.set(volume);
        }
        self.apply_shaders();
        // Size is a preference; timing belongs to one file and starts at 0.
        if let Err(e) = player
            .set_subtitle_scale(settings.subtitles.scale)
            .and_then(|()| player.set_subtitle_delay(0.0))
        {
            tracing::warn!("{e:#}");
        }
        Ok(())
    }

    /// Whether this streams from an Emby server (else a download, a local
    /// file or a link), so a lower quality can be asked for.
    pub fn is_from_server(&self) -> bool {
        self.origin == Origin::Server
    }

    /// Picks the starting audio/subtitle tracks once mpv has loaded the
    /// file: the title's remembered choice, else the configured languages.
    /// The Emby media source, for its trickplay thumbnails; `None` for web
    /// links, which have none.
    pub fn trickplay_source(&self) -> Option<&str> {
        (!self.source.is_remote).then_some(self.source.id.as_str())
    }

    pub fn apply_initial_tracks(&self) {
        // Web trailers come with their tracks chosen (captions as set in
        // Preferences); Emby knows nothing about them.
        if self.source.is_remote {
            return;
        }
        let tracks = self.player.tracks();
        let remembered = self.remembered();
        let prefs = crate::account::playback();
        let wanted =
            crate::library_langs::merge(remembered.as_ref(), self.library_defaults.as_ref());
        let audio = tracks::initial_audio(
            &tracks,
            wanted.audio.as_deref(),
            &prefs.audio_language,
            prefs.play_default_audio,
        );
        if let Some(id) = audio
            && let Err(e) = self.player.set_audio(id)
        {
            tracing::warn!("{e:#}");
        }
        // The audio that will play: just chosen, else the file's own pick.
        let audio_language = tracks
            .iter()
            .filter(|t| t.kind == Some(TrackKind::Audio))
            .find(|t| audio.map_or(t.selected, |id| t.id == id))
            .and_then(|t| t.lang.clone());
        let subtitle = tracks::initial_subtitle(
            &tracks,
            wanted.subtitle.as_deref(),
            wanted.forced_only,
            &prefs.subtitle_language,
            prefs.subtitle_mode,
            audio_language.as_deref(),
        );
        let result = match subtitle {
            SubtitleStart::Keep => Ok(()),
            SubtitleStart::Off => self.player.set_subtitle(None),
            SubtitleStart::Select(id) => self.player.set_subtitle(Some(id)),
        };
        if let Err(e) = result {
            tracing::warn!("{e:#}");
        }
    }

    /// Menu entries for one track kind, labelled from Emby when possible.
    pub fn track_entries(&self, kind: TrackKind) -> Vec<TrackEntry> {
        self.player
            .tracks()
            .into_iter()
            .filter(|t| t.kind == Some(kind))
            .map(|track| TrackEntry {
                id: track.id,
                label: tracks::track_label(&track, self.emby_stream(&track)),
                selected: track.selected,
            })
            .collect()
    }

    fn emby_stream(&self, track: &Track) -> Option<&crate::emby::models::MediaStream> {
        // A transcode's HLS stream indexes don't match the source file's.
        if self.quality != Quality::Original && !track.external {
            return None;
        }
        tracks::emby_stream(track, &self.source.media_streams, &self.external_subtitles)
    }

    /// The user picked an audio track: switch, remember its language for
    /// this title, tell Emby.
    pub fn select_audio(&self, id: i64) {
        if let Err(e) = self.player.set_audio(id) {
            tracing::warn!("{e:#}");
            return;
        }
        let lang = self.track(TrackKind::Audio, id).and_then(|t| t.lang);
        // The account can say not to remember (Emby's own setting).
        if lang.is_some() && crate::account::playback().remember_audio {
            self.remember(|o| o.audio_language = lang);
        }
        self.report_progress(Some("AudioTrackChange"));
    }

    /// `None` turns subtitles off (remembered as such).
    pub fn select_subtitle(&self, id: Option<i64>) {
        if let Err(e) = self.player.set_subtitle(id) {
            tracing::warn!("{e:#}");
            return;
        }
        let track = id.and_then(|id| self.track(TrackKind::Subtitle, id));
        let language = match &track {
            Some(track) => track.lang.clone(),
            None => Some(SUBTITLES_OFF.to_string()),
        };
        if language.is_some() && crate::account::playback().remember_subtitles {
            let forced = track.as_ref().is_some_and(|t| t.forced);
            self.remember(|o| {
                o.subtitle_language = language;
                o.subtitle_forced_only = Some(forced);
            });
        }
        self.report_progress(Some("SubtitleTrackChange"));
    }

    fn track(&self, kind: TrackKind, id: i64) -> Option<Track> {
        self.player
            .tracks()
            .into_iter()
            .find(|t| t.kind == Some(kind) && t.id == id)
    }

    /// Emby `MediaStream.Index` of the playing audio, to keep it across a
    /// quality change.
    pub fn audio_stream_index(&self) -> Option<i32> {
        let track = self
            .player
            .tracks()
            .into_iter()
            .find(|t| t.kind == Some(TrackKind::Audio) && t.selected)?;
        self.emby_stream(&track).map(|s| s.index)
    }

    /// The title's remembered picture aspect and extra zoom.
    pub fn picture(&self) -> (crate::player::Aspect, f64) {
        let remembered = self.remembered();
        let aspect = remembered
            .as_ref()
            .and_then(|o| o.aspect_mode.as_deref())
            .and_then(crate::player::Aspect::from_name)
            .unwrap_or_default();
        (aspect, remembered.and_then(|o| o.zoom).unwrap_or(0.0))
    }

    pub fn remember_picture(&self, aspect: crate::player::Aspect, zoom: f64) {
        self.remember(|o| {
            o.aspect_mode = Some(aspect.name().to_string());
            o.zoom = Some(zoom);
        });
    }

    pub fn svp_enabled(&self) -> bool {
        let default = Settings::load()
            .unwrap_or_default()
            .frame_gen
            .default_backend;
        let remembered = self.remembered().and_then(|o| o.frame_gen_backend);
        if self.hdr {
            // SVP's 8-bit path bands HDR and costs a lot at 4K, so HDR needs
            // an explicit opt-in per title.
            return remembered == Some(FrameGenBackend::Svp);
        }
        resolve_backend(default, remembered) == FrameGenBackend::Svp
    }

    pub fn set_svp(&self, enabled: bool) {
        if let Err(e) = self.player.set_svp(&svp_socket(), enabled) {
            tracing::warn!("{e:#}");
            return;
        }
        apply_smoothing(self.player, enabled);
        let backend = if enabled {
            FrameGenBackend::Svp
        } else {
            FrameGenBackend::Off
        };
        self.remember(|o| o.frame_gen_backend = Some(backend));
    }

    /// The shader groups shown in the player, each with its preset in
    /// effect for this title (`None`: off).
    pub fn shaders(&self) -> Vec<(crate::shaders::Group, Option<String>)> {
        let settings = Settings::load().unwrap_or_default().shaders;
        let title = self.shader_choices();
        crate::shaders::active(&self.shader_groups, &settings, &title)
            .into_iter()
            .map(|(group, preset)| (group.clone(), preset.map(|p| p.id.clone())))
            .collect()
    }

    /// Remembers the current volume for this title, once it differs from
    /// what the title started at.
    pub fn remember_volume(&self) {
        let volume = self.player.volume().round();
        if self.item.is_audio() || (volume - self.start_volume.get()).abs() < 0.5 {
            return;
        }
        self.start_volume.set(volume);
        self.remember(|o| o.volume = Some(volume));
    }

    pub fn auto_skip(&self) -> Option<bool> {
        self.auto_skip.get()
    }

    /// `None` goes back to the Preferences/Emby intro mode.
    pub fn set_auto_skip(&self, mode: Option<bool>) {
        self.auto_skip.set(mode);
        self.remember(|o| o.auto_skip = mode);
    }

    /// Picks `preset` ("" for off) for `group`, for this title from now on.
    pub fn set_shader(&self, group: &str, preset: &str) {
        let mut choices = self.shader_choices();
        choices.insert(group.to_string(), preset.to_string());
        self.remember(|o| o.shaders = Some(crate::shaders::encode_choices(&choices)));
        self.apply_shaders();
    }

    fn shader_choices(&self) -> crate::shaders::Choices {
        self.remembered()
            .and_then(|o| o.shaders)
            .map(|text| crate::shaders::decode_choices(&text))
            .unwrap_or_default()
    }

    fn apply_shaders(&self) {
        let settings = Settings::load().unwrap_or_default();
        let title = self.shader_choices();
        let active = crate::shaders::active(&self.shader_groups, &settings.shaders, &title);
        let files = crate::shaders::chain(&active, settings.video.upscale_any_size);
        if let Err(e) = self.player.set_shaders(&files) {
            tracing::warn!("{e:#}");
        }
    }

    fn remembered(&self) -> Option<TitleOverride> {
        remembered_for(&self.override_key)
    }

    fn remember(&self, change: impl FnOnce(&mut TitleOverride)) {
        remember_for(&self.override_key, self.override_type, change);
    }

    pub fn position_ticks(&self) -> i64 {
        if !self.ended.get()
            && let Some(seconds) = self.player.position()
        {
            self.last_ticks.set(seconds_to_ticks(seconds));
        }
        self.last_ticks.get()
    }

    /// mpv hit the end of the file: the position is now gone, so the
    /// runtime stands in for it (up to a progress interval later than the
    /// last tick).
    pub fn mark_ended(&self) {
        let end = self
            .item
            .run_time_ticks
            .filter(|&ticks| ticks > 0)
            .or_else(|| self.player.duration().map(seconds_to_ticks));
        if let Some(end) = end {
            self.last_ticks.set(end);
        }
        self.ended.set(true);
    }

    /// Reports the current state; `event` is Emby's `EventName`
    /// (`TimeUpdate`, `Pause`, `Unpause`, `VolumeChange`, ...).
    pub fn report_progress(&self, event: Option<&'static str>) {
        if self.stopped.get() {
            return;
        }
        match event {
            Some("Pause") => self.track_scrobble(crate::tracking::ScrobbleAction::Pause),
            Some("Unpause") => self.track_scrobble(crate::tracking::ScrobbleAction::Start),
            _ => {}
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let request = self.progress_request(event);
        spawn_detached(async move {
            if let Err(e) = client.report_progress(&request).await {
                tracing::warn!("progress report failed: {e:#}");
            }
        });
    }

    fn report_playing(&self) {
        self.track_scrobble(crate::tracking::ScrobbleAction::Start);
        let Some(client) = self.client.clone() else {
            return;
        };
        let request = self.progress_request(None);
        spawn_detached(async move {
            if let Err(e) = client.report_playing(&request).await {
                tracing::warn!("playing report failed: {e:#}");
            }
        });
    }

    fn progress_request(&self, event: Option<&'static str>) -> ProgressRequest {
        let selected = |kind| {
            let track = self
                .player
                .tracks()
                .into_iter()
                .find(|t| t.kind == Some(kind) && t.selected)?;
            self.emby_stream(&track).map(|s| s.index)
        };
        ProgressRequest {
            item_id: self.item.id.clone(),
            media_source_id: self.source.id.clone(),
            play_session_id: self.play_session_id.clone(),
            position_ticks: self.position_ticks(),
            is_paused: self.player.is_paused(),
            is_muted: self.player.is_muted(),
            volume_level: self.player.volume().round() as i32,
            can_seek: true,
            play_method: self.quality.play_method(),
            audio_stream_index: selected(TrackKind::Audio),
            // Emby uses -1 for "subtitles off".
            subtitle_stream_index: selected(TrackKind::Subtitle).or(Some(-1)),
            event_name: event,
        }
    }

    /// Watched share of the runtime, 0–100 (`None` without a runtime).
    fn percent(&self, position_ticks: i64) -> Option<f32> {
        let runtime = self.item.run_time_ticks.filter(|&ticks| ticks > 0)?;
        Some((position_ticks as f64 * 100.0 / runtime as f64).clamp(0.0, 100.0) as f32)
    }

    /// Emby titles (streamed or downloaded) feed the tracking services.
    fn tracks(&self) -> bool {
        matches!(self.origin, Origin::Server | Origin::Download)
    }

    /// Trakt's live scrobble.
    fn track_scrobble(&self, action: crate::tracking::ScrobbleAction) {
        if self.tracks() {
            let progress = self.percent(self.position_ticks()).unwrap_or(0.0);
            crate::tracking::tracker::get().scrobble(&self.item, action, progress);
        }
    }

    /// The end of playback: past the played threshold counts as watched,
    /// also for a download played offline (queued until the server is back).
    fn track_stop(&self, position_ticks: i64) {
        if self.tracks() {
            let progress = if self.ended.get() {
                100.0
            } else {
                self.percent(position_ticks).unwrap_or(0.0)
            };
            crate::tracking::tracker::get().playback_stopped(&self.item, progress);
        }
    }

    /// Stops mpv and tells Emby where playback ended, which becomes the
    /// item's resume point (or marks it watched near the end). Safe to
    /// call more than once.
    pub fn stop(&self) {
        if let Some(report) = self.stop_without_reporting() {
            spawn_detached(report);
        }
    }

    /// [`stop`](Self::stop), but waits (briefly) for the report to reach
    /// Emby, for when the app is about to exit.
    pub fn stop_and_wait(&self) {
        if let Some(report) = self.stop_without_reporting()
            && block_on_timeout(report, STOP_REPORT_TIMEOUT).is_none()
        {
            tracing::warn!("stopped report timed out on exit");
        }
    }

    /// Stops mpv; returns the pending Stopped report the first time.
    fn stop_without_reporting(&self) -> Option<impl Future<Output = ()> + Send + 'static> {
        if self.stopped.replace(true) {
            return None;
        }
        if let Some(timer) = self.timer.take() {
            timer.remove();
        }
        let position_ticks = self.position_ticks();
        self.track_stop(position_ticks);
        if let Err(e) = self.player.stop() {
            tracing::warn!("{e:#}");
        }
        // Lets SVP Manager go rather than wait on an idle player; the next
        // playback opens the socket again (`set_up_player`).
        if let Err(e) = self.player.set_svp(&svp_socket(), false) {
            tracing::warn!("{e:#}");
        }
        let request = StoppedRequest {
            item_id: self.item.id.clone(),
            media_source_id: self.source.id.clone(),
            play_session_id: self.play_session_id.clone(),
            position_ticks,
        };
        let client = self.client.clone()?;
        Some(async move {
            if let Err(e) = client.report_stopped(&request).await {
                tracing::warn!("stopped report failed: {e:#}");
            }
        })
    }
}

/// Subtitles mpv should load as separate files. A direct stream already
/// carries embedded tracks, so only Emby's external files are added; a
/// transcode carries none, so every text track is fetched as a file.
fn subtitle_files(
    client: &EmbyClient,
    item_id: &str,
    source: &MediaSource,
    quality: Quality,
) -> Result<Vec<(i32, SubtitleFile)>> {
    let mut files = Vec::new();
    for stream in &source.media_streams {
        if stream.stream_type != "Subtitle" {
            continue;
        }
        let wanted = match quality {
            Quality::Original => stream.is_external,
            Quality::Kbps(_) => stream.is_external || stream.is_text_subtitle_stream,
        };
        if !wanted {
            continue;
        }
        let url = match (&stream.delivery_url, stream.is_external) {
            (Some(delivery_url), true) => client.resolve_transcoding_url(delivery_url),
            _ => {
                let format = subtitle_format(stream.codec.as_deref());
                client.subtitle_url(item_id, &source.id, stream.index, format)?
            }
        };
        files.push((
            stream.index,
            SubtitleFile {
                url,
                title: stream.display_title.clone(),
                lang: stream.language.clone(),
                select: false,
            },
        ));
    }
    Ok(files)
}

/// Emby ignores `SubtitleStreamIndex: -1` and still burns the default
/// subtitle into the transcode (`SubtitleStreamIndex=N&SubtitleMethod=Encode`
/// in the URL), which doubles up with the track mpv renders. Dropping the
/// two parameters gets a clean picture.
fn without_burned_subtitles(url: &str) -> String {
    let Some((path, query)) = url.split_once('?') else {
        return url.to_string();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|param| {
            let key = param.split('=').next().unwrap_or_default();
            !key.eq_ignore_ascii_case("SubtitleStreamIndex")
                && !key.eq_ignore_ascii_case("SubtitleMethod")
        })
        .collect();
    format!("{path}?{}", kept.join("&"))
}

/// File extension Emby serves a subtitle codec as.
fn subtitle_format(codec: Option<&str>) -> &'static str {
    match codec.map(str::to_ascii_lowercase).as_deref() {
        Some("ass") => "ass",
        Some("ssa") => "ssa",
        Some("webvtt" | "vtt") => "vtt",
        _ => "srt",
    }
}

/// "Smooth motion without SVP": mpv's frame blending, only for titles with
/// SVP off. With the setting off it's never touched (only switched back off
/// if an earlier playback turned it on).
fn apply_smoothing(player: Player, svp: bool) {
    let wanted = Settings::load()
        .unwrap_or_default()
        .frame_gen
        .smooth_without_svp
        && !svp;
    if (wanted || player.smooth_motion())
        && let Err(e) = player.set_smooth_motion(wanted)
    {
        tracing::warn!("{e:#}");
    }
}

/// Where a resume really starts: the configured seconds earlier, so you
/// see again what you saw last (Emby's "rewind on resume").
fn rewound(start_ticks: i64, rewind_seconds: u32) -> i64 {
    if start_ticks <= 0 {
        return start_ticks;
    }
    (start_ticks - i64::from(rewind_seconds) * TICKS_PER_SECOND).max(0)
}

/// Where playback starts: rewound only for a real resume, not for a
/// restart at the same spot (a quality change).
fn resume_start(start_ticks: i64, rewind: bool) -> i64 {
    if rewind {
        rewound(
            start_ticks,
            crate::account::playback().resume_rewind_seconds,
        )
    } else {
        start_ticks
    }
}

thread_local! {
    /// Versions chosen on details pages (item id → media source id), for
    /// this run of the app.
    static VERSIONS: RefCell<std::collections::HashMap<String, String>> = RefCell::default();
}

/// The version chosen for `item_id`, if one was.
pub fn chosen_version(item_id: &str) -> Option<String> {
    VERSIONS.with(|versions| versions.borrow().get(item_id).cloned())
}

/// Plays `source_id` for `item_id` from now on (`None`: Emby's default).
pub fn choose_version(item_id: &str, source_id: Option<String>) {
    VERSIONS.with(|versions| {
        let mut versions = versions.borrow_mut();
        match source_id {
            Some(id) => versions.insert(item_id.to_string(), id),
            None => versions.remove(item_id),
        };
    });
}

/// The wanted version if Emby offered it, else Emby's first.
fn pick_source(
    sources: Vec<crate::emby::models::MediaSource>,
    wanted: Option<&str>,
) -> Option<crate::emby::models::MediaSource> {
    let position = wanted
        .and_then(|id| sources.iter().position(|s| s.id == id))
        .unwrap_or(0);
    sources.into_iter().nth(position)
}

/// What a title's remembered choices are stored under: the series for
/// episodes (one choice for the whole show), else the item itself.
pub fn title_key(item: &BaseItem) -> (String, ItemType) {
    match &item.series_id {
        Some(series_id) => (series_id.clone(), ItemType::Series),
        None => (item.id.clone(), ItemType::Movie),
    }
}

thread_local! {
    /// Library id per title key, so later episodes skip the request.
    static LIBRARY_OF: RefCell<std::collections::HashMap<String, Option<String>>> =
        RefCell::new(std::collections::HashMap::new());
}

/// The language defaults of the library `item_id` lives in. A failed
/// lookup is logged and gives None: it never holds up playback.
async fn library_defaults_for(
    client: &Arc<EmbyClient>,
    user_id: &str,
    item_id: &str,
    key: &str,
) -> Option<TitleOverride> {
    let cached = LIBRARY_OF.with(|m| m.borrow().get(key).cloned());
    let library = match cached {
        Some(library) => library,
        None => {
            let (client, user_id, item_id) =
                (client.clone(), user_id.to_string(), item_id.to_string());
            let found = spawn_tokio(async move { client.library_of(&user_id, &item_id).await })
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!("library lookup failed: {e:#}");
                    None
                });
            LIBRARY_OF.with(|m| m.borrow_mut().insert(key.to_string(), found.clone()));
            found
        }
    };
    library.and_then(|id| crate::library_langs::defaults(&id))
}

/// A series' intro choices, in menu order: `None` follows the global mode.
pub const INTRO_CHOICES: [Option<bool>; 3] = [None, Some(true), Some(false)];

/// The `player.intro-mode` target for a series' intro mode.
pub fn intro_mode_name(mode: Option<bool>) -> &'static str {
    match mode {
        None => "default",
        Some(true) => "skip",
        Some(false) => "button",
    }
}

pub fn intro_mode_from_name(name: &str) -> Option<Option<bool>> {
    INTRO_CHOICES
        .into_iter()
        .find(|mode| intro_mode_name(*mode) == name)
}

/// Label of a series' intro choice; `default_label` is the `None` one.
pub fn intro_choice_label(mode: Option<bool>, default_label: &str) -> String {
    match mode {
        None => default_label.to_string(),
        Some(true) => "Always skip".to_string(),
        Some(false) => "Show Skip button".to_string(),
    }
}

/// The "follow the global mode" label, naming where that mode is set: the
/// Emby profile when signed in, Preferences in the player-only mode.
pub fn intro_default_label_for(signed_in: bool, global: crate::config::IntroSkip) -> String {
    let place = if signed_in { "Profile" } else { "Preferences" };
    format!("{place} default ({})", global.label())
}

/// [`intro_default_label_for`] for the mode in effect now.
pub fn intro_default_label() -> String {
    intro_default_label_for(
        crate::account::user().is_some(),
        crate::account::playback().intro_skip,
    )
}

/// The choices remembered under `key` (see [`title_key`]).
pub fn remembered_for(key: &str) -> Option<TitleOverride> {
    Db::open_default()
        .and_then(|db| db.get_override(&crate::account::scope(), key))
        .unwrap_or_else(|e| {
            tracing::warn!("overrides unreadable: {e:#}");
            None
        })
}

/// Changes and saves the choices remembered under `key`.
pub fn remember_for(key: &str, item_type: ItemType, change: impl FnOnce(&mut TitleOverride)) {
    let mut entry = remembered_for(key).unwrap_or_else(|| TitleOverride {
        emby_item_id: key.to_string(),
        item_type,
        audio_language: None,
        subtitle_language: None,
        subtitle_forced_only: None,
        frame_gen_backend: None,
        frame_gen_multiplier: None,
        aspect_mode: None,
        zoom: None,
        shaders: None,
        volume: None,
        auto_skip: None,
        download_quality: None,
    });
    change(&mut entry);
    if let Err(e) =
        Db::open_default().and_then(|db| db.upsert_override(&crate::account::scope(), &entry))
    {
        tracing::warn!("could not save the title override: {e:#}");
    }
}

pub(crate) fn svp_socket() -> String {
    Settings::load()
        .unwrap_or_default()
        .frame_gen
        .socket()
        .to_string()
}

fn seconds_to_ticks(seconds: f64) -> i64 {
    (seconds * TICKS_PER_SECOND as f64) as i64
}

#[cfg(test)]
mod tests {
    #[test]
    fn intro_default_label_names_the_place_and_mode() {
        use super::intro_default_label_for;
        use crate::config::IntroSkip;
        assert_eq!(
            intro_default_label_for(true, IntroSkip::AutoSkip),
            "Profile default (Skip automatically)"
        );
        assert_eq!(
            intro_default_label_for(false, IntroSkip::ShowButton),
            "Preferences default (Show a Skip button)"
        );
    }

    #[test]
    fn intro_mode_names_round_trip() {
        use super::{INTRO_CHOICES, intro_mode_from_name, intro_mode_name};
        for mode in INTRO_CHOICES {
            assert_eq!(intro_mode_from_name(intro_mode_name(mode)), Some(mode));
        }
        assert_eq!(intro_mode_from_name("nope"), None);
    }

    #[test]
    fn rewinds_only_a_real_resume() {
        use super::{TICKS_PER_SECOND, resume_start, rewound};
        let sec = TICKS_PER_SECOND;
        assert_eq!(rewound(100 * sec, 5), 95 * sec);
        assert_eq!(rewound(3 * sec, 5), 0);
        assert_eq!(rewound(0, 5), 0);
        // A quality restart keeps the exact spot.
        assert_eq!(resume_start(100 * sec, false), 100 * sec);
    }

    #[test]
    fn picks_the_chosen_version_or_the_first() {
        use crate::emby::models::MediaSource;
        let sources = || {
            ["a", "b"]
                .map(|id| MediaSource {
                    id: id.to_string(),
                    ..Default::default()
                })
                .to_vec()
        };
        assert_eq!(super::pick_source(sources(), Some("b")).unwrap().id, "b");
        assert_eq!(super::pick_source(sources(), Some("gone")).unwrap().id, "a");
        assert_eq!(super::pick_source(sources(), None).unwrap().id, "a");
        assert!(super::pick_source(Vec::new(), None).is_none());
    }
    use super::*;

    fn source() -> MediaSource {
        serde_json::from_value(serde_json::json!({
            "Id": "ms1",
            "SupportsDirectPlay": true,
            "SupportsDirectStream": true,
            "SupportsTranscoding": true,
            "MediaStreams": [
                {"Index": 0, "Type": "Video", "Codec": "hevc"},
                {"Index": 2, "Type": "Subtitle", "Codec": "ass", "IsTextSubtitleStream": true},
                {"Index": 3, "Type": "Subtitle", "Codec": "PGSSUB"},
                {"Index": 4, "Type": "Subtitle", "Codec": "subrip", "IsExternal": true,
                 "IsTextSubtitleStream": true, "DeliveryUrl": "/Videos/i/ms1/Subtitles/4/Stream.srt"}
            ]
        }))
        .unwrap()
    }

    fn client() -> EmbyClient {
        EmbyClient::new("http://server:8096", "device").with_token("tok")
    }

    #[test]
    fn direct_stream_only_adds_external_subtitles() {
        let files = subtitle_files(&client(), "i", &source(), Quality::Original).unwrap();
        assert_eq!(
            files,
            [(
                4,
                SubtitleFile {
                    select: false,
                    ..SubtitleFile::plain("http://server:8096/Videos/i/ms1/Subtitles/4/Stream.srt")
                }
            )]
        );
    }

    #[test]
    fn transcode_fetches_every_text_subtitle() {
        let files = subtitle_files(&client(), "i", &source(), Quality::Kbps(6_000)).unwrap();
        let indexes: Vec<i32> = files.iter().map(|(i, _)| *i).collect();
        assert_eq!(indexes, [2, 4]);
        assert_eq!(
            files[0].1.url,
            "http://server:8096/emby/Videos/i/ms1/Subtitles/2/Stream.ass?api_key=tok"
        );
    }

    #[test]
    fn burned_in_subtitle_params_are_dropped() {
        assert_eq!(
            without_burned_subtitles(
                "/videos/1/master.m3u8?DeviceId=d&SubtitleStreamIndex=2&SubtitleMethod=Encode&api_key=k"
            ),
            "/videos/1/master.m3u8?DeviceId=d&api_key=k"
        );
        assert_eq!(
            without_burned_subtitles("/videos/1/master.m3u8"),
            "/videos/1/master.m3u8"
        );
    }

    #[test]
    fn quality_labels_and_bitrates() {
        assert_eq!(Quality::Original.label(), "Original");
        assert_eq!(Quality::from_kbps(0), Quality::Original);
        assert_eq!(Quality::from_kbps(6_000).kbps(), 6_000);
        assert_eq!(Quality::Kbps(6_000).max_bitrate(), Some(6_000_000));
        assert_eq!(Quality::Kbps(420).max_bitrate(), Some(420_000));
        assert_eq!(Quality::Original.play_method(), "DirectStream");
        assert_eq!(Quality::Kbps(3_000).play_method(), "Transcode");
        assert_eq!(Quality::Kbps(10_000).label(), "10 Mbps");
        assert_eq!(Quality::Kbps(4_000).label(), "720p · 4 Mbps");
        assert_eq!(Quality::Kbps(1_500).label(), "480p · 1.5 Mbps");
        assert_eq!(Quality::Kbps(720).label(), "360p · 720 kbps");
        assert_eq!(Quality::Kbps(420).label(), "240p · 420 kbps");
        assert_eq!(Quality::Kbps(6_000).max_height(), None);
        assert_eq!(Quality::Original.max_height(), None);
    }

    #[test]
    fn seconds_convert_to_ticks() {
        assert_eq!(seconds_to_ticks(1.5), 15_000_000);
    }
}
