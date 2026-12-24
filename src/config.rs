use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Settings {
    #[serde(default)]
    pub server: ServerSettings,
    #[serde(default)]
    pub playback: PlaybackSettings,
    #[serde(default)]
    pub audio: AudioSettings,
    #[serde(default)]
    pub subtitles: SubtitleSettings,
    #[serde(default)]
    pub frame_gen: FrameGenSettings,
    #[serde(default)]
    pub video: VideoSettings,
    #[serde(default)]
    pub shaders: ShaderSettings,
    #[serde(default)]
    pub controller: ControllerSettings,
    #[serde(default)]
    pub keyboard: KeyboardSettings,
    #[serde(default)]
    pub home: HomeSettings,
    #[serde(default)]
    pub window: WindowSettings,
    #[serde(default)]
    pub updates: UpdateSettings,
    #[serde(default)]
    pub downloads: DownloadSettings,
    #[serde(default)]
    pub tracking: TrackingSettings,
    #[serde(default)]
    pub storage: StorageSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageSettings {
    /// Oldest-used cached images are deleted past this size (MiB).
    #[serde(default = "default_image_cache_mb")]
    pub image_cache_mb: u32,
    /// Decoded artwork kept in memory, least recently used dropped past this (MiB).
    #[serde(default = "default_image_memory_mb")]
    pub image_memory_mb: u32,
    /// JPEG quality (1–100) the server encodes artwork at; 0 leaves it to the server.
    #[serde(default = "default_image_quality")]
    pub image_quality: u32,
}

impl Default for StorageSettings {
    fn default() -> Self {
        StorageSettings {
            image_cache_mb: default_image_cache_mb(),
            image_memory_mb: default_image_memory_mb(),
            image_quality: default_image_quality(),
        }
    }
}

fn default_image_quality() -> u32 {
    crate::emby::browse::DEFAULT_IMAGE_QUALITY
}

fn default_image_cache_mb() -> u32 {
    2048
}

fn default_image_memory_mb() -> u32 {
    256
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadSettings {
    /// Where downloads go; unset means `~/Videos/Emby Client+`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Downloads queued when the app last closed (even abruptly) carry on
    /// at the next start; off, they wait on the Downloads page.
    #[serde(default = "default_true")]
    pub resume_at_start: bool,
    /// Default quality for new downloads (auto-downloads too; Ask means Original there).
    #[serde(default)]
    pub quality: DownloadQuality,
}

impl Default for DownloadSettings {
    fn default() -> Self {
        DownloadSettings {
            folder: None,
            resume_at_start: true,
            quality: DownloadQuality::default(),
        }
    }
}

/// How a download is fetched: the original file, or a server transcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DownloadQuality {
    #[default]
    Original,
    P1080High,
    P1080,
    P720,
    Ask,
}

impl DownloadQuality {
    pub const ALL: [DownloadQuality; 5] = [
        DownloadQuality::Original,
        DownloadQuality::P1080High,
        DownloadQuality::P1080,
        DownloadQuality::P720,
        DownloadQuality::Ask,
    ];

    pub fn label(self) -> &'static str {
        match self {
            DownloadQuality::Original => "Original",
            DownloadQuality::P1080High => "1080p · 8 Mbps",
            DownloadQuality::P1080 => "1080p · 4 Mbps",
            DownloadQuality::P720 => "720p · 2 Mbps",
            DownloadQuality::Ask => "Ask each time",
        }
    }

    /// Video bitrate (kbps) and maximum height of the transcode; `None` for
    /// the original file and for Ask.
    pub fn transcode(self) -> Option<(u32, u32)> {
        match self {
            DownloadQuality::P1080High => Some((8000, 1080)),
            DownloadQuality::P1080 => Some((4000, 1080)),
            DownloadQuality::P720 => Some((2000, 720)),
            DownloadQuality::Original | DownloadQuality::Ask => None,
        }
    }

    /// What an unattended download uses: Ask means Original.
    pub fn resolved(self) -> Self {
        match self {
            DownloadQuality::Ask => DownloadQuality::Original,
            other => other,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateSettings {
    #[serde(default = "default_true")]
    pub check_on_start: bool,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            check_on_start: true,
        }
    }
}

/// How mpv scales and processes the picture.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoSettings {
    #[serde(default)]
    pub quality: VideoQuality,
    /// The Custom quality's scalers (mpv filter names) and debanding.
    #[serde(default = "default_upscaler")]
    pub upscaler: String,
    #[serde(default = "default_upscaler")]
    pub chroma_scaler: String,
    #[serde(default = "default_downscaler")]
    pub downscaler: String,
    #[serde(default)]
    pub deband: DebandLevel,
    /// Deinterlace sources flagged as interlaced.
    #[serde(default = "default_true")]
    pub deinterlace: bool,
    /// Decode in software instead of the GPU.
    #[serde(default)]
    pub software_decoding: bool,
    /// Run the luma upscalers whatever the video and screen sizes (skip their `//!WHEN` gates).
    #[serde(default)]
    pub upscale_any_size: bool,
    /// The refresh rate told to mpv; `None` until the user picks (see
    /// [`DisplayRate::resolve`]).
    #[serde(
        default,
        deserialize_with = "deserialize_display_rate",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_rate: Option<DisplayRate>,
}

impl Default for VideoSettings {
    fn default() -> Self {
        Self {
            quality: VideoQuality::default(),
            upscaler: default_upscaler(),
            chroma_scaler: default_upscaler(),
            downscaler: default_downscaler(),
            deband: DebandLevel::Off,
            deinterlace: true,
            software_decoding: false,
            upscale_any_size: false,
            display_rate: None,
        }
    }
}

/// What mpv is told about how often the screen shows a frame
/// (`display-fps-override`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DisplayRate {
    /// The monitor's reported rate, taken when the window enters a monitor.
    Automatic,
    /// Nothing: mpv uses what it detects itself.
    Off,
    /// A fixed rate in Hz.
    Fixed(f64),
}

impl DisplayRate {
    pub const MIN_HZ: f64 = 10.0;
    pub const MAX_HZ: f64 = 500.0;
    /// The presets of the Preferences list.
    pub const PRESETS: [f64; 10] = [
        30.0, 40.0, 45.0, 60.0, 72.0, 90.0, 120.0, 144.0, 165.0, 240.0,
    ];

    /// The setting in effect: the user's pick, else Automatic on the
    /// desktop and Off in Steam Game Mode (a frame limit makes the monitor's
    /// rate wrong there).
    pub fn resolve(chosen: Option<Self>, game_mode: bool) -> Self {
        chosen.unwrap_or(if game_mode {
            Self::Off
        } else {
            Self::Automatic
        })
    }

    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.eq_ignore_ascii_case("automatic") {
            Some(Self::Automatic)
        } else if text.eq_ignore_ascii_case("off") {
            Some(Self::Off)
        } else {
            text.parse::<f64>()
                .ok()
                .filter(|n| (Self::MIN_HZ..=Self::MAX_HZ).contains(n))
                .map(Self::Fixed)
        }
    }
}

impl Serialize for DisplayRate {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Automatic => serializer.serialize_str("automatic"),
            Self::Off => serializer.serialize_str("off"),
            Self::Fixed(hz) => serializer.serialize_str(&hz.to_string()),
        }
    }
}

/// A value this version doesn't understand counts as not chosen.
fn deserialize_display_rate<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<DisplayRate>, D::Error> {
    let text = Option::<String>::deserialize(deserializer)?;
    Ok(text.as_deref().and_then(DisplayRate::parse))
}

fn default_upscaler() -> String {
    "spline36".into()
}

fn default_downscaler() -> String {
    "mitchell".into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VideoQuality {
    /// mpv's own defaults, or the user's mpv.conf.
    #[default]
    Auto,
    Fast,
    Balanced,
    HighQuality,
    Custom,
}

impl VideoQuality {
    pub const ALL: [VideoQuality; 5] = [
        VideoQuality::Auto,
        VideoQuality::Fast,
        VideoQuality::Balanced,
        VideoQuality::HighQuality,
        VideoQuality::Custom,
    ];

    pub fn label(self) -> &'static str {
        match self {
            VideoQuality::Auto => "Auto (mpv defaults / mpv.conf)",
            VideoQuality::Fast => "Fast",
            VideoQuality::Balanced => "Balanced",
            VideoQuality::HighQuality => "High quality",
            VideoQuality::Custom => "Custom",
        }
    }
}

/// Debanding strength (mpv's deband-* options).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DebandLevel {
    #[default]
    Off,
    Light,
    Medium,
    Strong,
}

impl DebandLevel {
    pub const ALL: [DebandLevel; 4] = [
        DebandLevel::Off,
        DebandLevel::Light,
        DebandLevel::Medium,
        DebandLevel::Strong,
    ];

    pub fn label(self) -> &'static str {
        match self {
            DebandLevel::Off => "Off",
            DebandLevel::Light => "Light",
            DebandLevel::Medium => "Medium",
            DebandLevel::Strong => "Strong",
        }
    }

    /// deband-iterations, -threshold, -range, -grain. Medium is mpv's
    /// defaults, i.e. what the old on/off switch's "on" gave.
    pub fn params(self) -> (u32, u32, u32, u32) {
        match self {
            DebandLevel::Off | DebandLevel::Medium => (1, 48, 16, 32),
            DebandLevel::Light => (1, 32, 16, 16),
            DebandLevel::Strong => (2, 64, 12, 48),
        }
    }
}

/// Also reads the old on/off value (`deband = true` → Medium).
impl<'de> Deserialize<'de> for DebandLevel {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Level {
            Off,
            Light,
            Medium,
            Strong,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Stored {
            Switch(bool),
            Level(Level),
        }
        Ok(match Stored::deserialize(deserializer)? {
            Stored::Switch(false) | Stored::Level(Level::Off) => DebandLevel::Off,
            Stored::Switch(true) | Stored::Level(Level::Medium) => DebandLevel::Medium,
            Stored::Level(Level::Light) => DebandLevel::Light,
            Stored::Level(Level::Strong) => DebandLevel::Strong,
        })
    }
}

/// Shader groups (see `shaders`): which are left out of the player, and
/// each group's preset for titles without their own choice ("" = off).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ShaderSettings {
    /// Hidden rather than shown, so new custom folders appear on their own.
    #[serde(default)]
    pub hidden: Vec<String>,
    #[serde(default)]
    pub defaults: BTreeMap<String, String>,
}

impl ShaderSettings {
    pub fn shown(&self, group: &str) -> bool {
        !self.hidden.iter().any(|g| g == group)
    }
}

/// Start-up window size, applied before any fullscreen request so a cold
/// launch in gamescope never falls back to 800×600.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowSettings {
    #[serde(default = "default_width")]
    pub width: i32,
    #[serde(default = "default_height")]
    pub height: i32,
    #[serde(default)]
    pub fullscreen: FullscreenMode,
    #[serde(default)]
    pub theme: Theme,
    /// Size of everything (text, artwork) relative to the design, from
    /// Home's −/+ buttons; 1.0 as designed.
    #[serde(default = "default_ui_scale")]
    pub ui_scale: f64,
    /// Last input device used, remembered across launches.
    #[serde(default)]
    pub last_input: InputKind,
}

/// Last input device used by the user (keyboard, mouse, or gamepad).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    Keyboard,
    #[default]
    Mouse,
    Gamepad,
}

/// Colour scheme. Dark by default: SteamOS reports a light preference, so
/// following the system would make Game Mode white.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    System,
    Light,
    #[default]
    Dark,
}

impl Default for WindowSettings {
    fn default() -> Self {
        Self {
            width: default_width(),
            height: default_height(),
            fullscreen: FullscreenMode::default(),
            theme: Theme::default(),
            ui_scale: default_ui_scale(),
            last_input: InputKind::default(),
        }
    }
}

impl WindowSettings {
    pub fn start_fullscreen(&self, in_gamescope: bool) -> bool {
        match self.fullscreen {
            FullscreenMode::GamescopeOnly => in_gamescope,
            FullscreenMode::Always => true,
            FullscreenMode::Never => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FullscreenMode {
    /// Fullscreen in gamescope (Steam Game Mode), windowed elsewhere.
    #[default]
    #[serde(alias = "auto")]
    GamescopeOnly,
    /// Fullscreen everywhere, desktop included.
    Always,
    Never,
}

fn default_ui_scale() -> f64 {
    1.0
}

/// The Steam Deck's screen.
fn default_width() -> i32 {
    1280
}

fn default_height() -> i32 {
    800
}

/// Watch-progress sync (Preferences → Tracking). A service is used when
/// it's logged in and switched on here.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackingSettings {
    #[serde(default = "default_true")]
    pub mal: bool,
    #[serde(default = "default_true")]
    pub anilist: bool,
    #[serde(default = "default_true")]
    pub kitsu: bool,
    #[serde(default = "default_true")]
    pub trakt: bool,
    /// Marking an item unwatched also lowers the lists' progress and
    /// removes Trakt plays. Off: unwatching never syncs.
    #[serde(default)]
    pub sync_unwatched: bool,
    /// The Client ID of the user's own Trakt API app; empty: Trakt can't log in.
    #[serde(default)]
    pub trakt_client_id: String,
    /// Live "watching now" scrobbles on every play and pause; off saves
    /// Trakt's request quota.
    #[serde(default)]
    pub trakt_live: bool,
    /// Minutes between sends of queued Trakt updates; 0: only when quitting.
    #[serde(default = "default_trakt_sync_minutes")]
    pub trakt_sync_minutes: u32,
    /// How often the startup sync checks Trakt's calendar for newly aired
    /// episodes whose ids the stored episode numbering lacks.
    #[serde(default)]
    pub trakt_numbering_refresh: NumberingRefresh,
}

fn default_trakt_sync_minutes() -> u32 {
    15
}

/// How often the startup sync refreshes Trakt's episode numbering of airing
/// shows (Preferences → Tracking).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NumberingRefresh {
    #[default]
    EveryStart,
    Daily,
    Weekly,
    Never,
}

impl NumberingRefresh {
    pub const ALL: [NumberingRefresh; 4] = [
        NumberingRefresh::EveryStart,
        NumberingRefresh::Daily,
        NumberingRefresh::Weekly,
        NumberingRefresh::Never,
    ];

    pub fn label(self) -> &'static str {
        match self {
            NumberingRefresh::EveryStart => "At every start",
            NumberingRefresh::Daily => "Once a day",
            NumberingRefresh::Weekly => "Once a week",
            NumberingRefresh::Never => "Never",
        }
    }
}

/// An unknown value (a newer version's) reads as the default instead of
/// failing the whole settings file.
impl<'de> Deserialize<'de> for NumberingRefresh {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        Ok(match String::deserialize(deserializer)?.as_str() {
            "daily" => NumberingRefresh::Daily,
            "weekly" => NumberingRefresh::Weekly,
            "never" => NumberingRefresh::Never,
            _ => NumberingRefresh::EveryStart,
        })
    }
}

impl Default for TrackingSettings {
    fn default() -> Self {
        TrackingSettings {
            mal: true,
            anilist: true,
            kitsu: true,
            trakt: true,
            sync_unwatched: false,
            trakt_client_id: String::new(),
            trakt_live: false,
            trakt_sync_minutes: default_trakt_sync_minutes(),
            trakt_numbering_refresh: NumberingRefresh::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HomeSettings {
    /// Art on Continue Watching / Next Up cards.
    #[serde(default)]
    pub episode_art: EpisodeArt,
    /// A "More Libraries" card at the end of the Libraries row, for the
    /// libraries hidden from Home (Profile).
    #[serde(default)]
    pub show_more_libraries: bool,
    /// TV libraries' "In Progress" filter, worked out from the episodes
    /// (Emby has none for series); off leaves it out of their filters.
    #[serde(default)]
    pub series_in_progress: bool,
    /// Each episode's overview under its card in a TV library's Episodes
    /// grid (the toggle in the grid's bar).
    #[serde(default)]
    pub episode_summaries: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeArt {
    /// The episode's own still.
    #[default]
    Episode,
    /// The series' art, so a still can't spoil what happens.
    Series,
}

/// Gamepad mapping: action name → button names, only for actions changed
/// from their defaults (see `controller::bindings`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ControllerSettings {
    #[serde(default)]
    pub bindings: std::collections::BTreeMap<String, Vec<String>>,
}

/// Player keyboard shortcuts changed from their defaults (see `keys`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct KeyboardSettings {
    #[serde(default)]
    pub bindings: std::collections::BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ServerSettings {
    #[serde(default)]
    pub url: String,
    /// Logged-in user; the token itself lives in the keyring (`auth.rs`).
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub username: String,
    /// Stable per-install id so Emby sees one device across launches.
    #[serde(default)]
    pub device_id: String,
    /// Identify to the server as a web browser rather than an app on a
    /// named computer (Dashboard → Devices). Unset means on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appear_as_browser: Option<bool>,
    /// The server's version, seen at sign-in (sent in browser mode).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// The server's own id, which tells servers apart (per-title choices
    /// are kept per server and user). Unset until seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
}

impl ServerSettings {
    pub fn appear_as_browser(&self) -> bool {
        self.appear_as_browser.unwrap_or(true)
    }
}

impl ServerSettings {
    /// Generates the device id on first use; returns whether it was new
    /// (and so needs saving).
    pub fn ensure_device_id(&mut self) -> bool {
        if !self.device_id.is_empty() {
            return false;
        }
        self.device_id = uuid::Uuid::new_v4().to_string();
        true
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackSettings {
    #[serde(default)]
    pub mode: PlaybackMode,
    /// Older configs' bitrate cap in whole Mbps (0 = original); read only
    /// when `bitrate_cap_kbps` is absent. See [`Self::bitrate_cap_kbps`].
    #[serde(default)]
    pub bitrate_cap_mbps: u32,
    /// Default quality: transcode cap in kbps, 0 = the original file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_cap_kbps: Option<u32>,
    /// Load ~/.config/mpv/mpv.conf (minus options the app manages).
    #[serde(default)]
    pub use_mpv_conf: bool,
    /// What fills the black bars: "off", "blur" or "glow".
    #[serde(default = "default_bar_fill")]
    pub bar_fill: String,
    /// Web trailers (YouTube): the tallest picture to fetch.
    #[serde(default)]
    pub trailer_quality: TrailerQuality,
    /// Web trailers: show captions in the preferred subtitle language.
    #[serde(default = "default_true")]
    pub trailer_captions: bool,
    /// Keep the screen from blanking or the system sleeping while a video
    /// plays (not music, not while paused).
    #[serde(default = "default_true")]
    pub keep_screen_on: bool,
    /// Hold desktop notifications back while a video is open (Linux).
    #[serde(default)]
    pub do_not_disturb: bool,
    /// Commands that switch do-not-disturb on and off, for desktops the app
    /// doesn't know; empty means find out automatically (see `dnd`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dnd_on_command: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dnd_off_command: String,
    /// Let the player's controls hide while paused too (they stay up
    /// otherwise).
    #[serde(default)]
    pub hide_osd_when_paused: bool,
    /// Volume for titles without their own (0–130; above 100 boosts).
    #[serde(default = "default_volume")]
    pub default_volume: f64,
    /// Up Next: seconds of countdown, ending as the episode does.
    #[serde(default = "default_up_next_seconds")]
    pub up_next_seconds: u32,
    /// Up Next card's opacity, 0.2–1.0.
    #[serde(default = "default_up_next_opacity")]
    pub up_next_opacity: f64,
    // Player-only mode's own copies of Emby account settings (see
    // `account`); signed in, the account's apply instead.
    /// Play the next episode when one ends.
    #[serde(default = "default_true")]
    pub autoplay_next: bool,
    /// Seconds to go back when resuming.
    #[serde(default)]
    pub resume_rewind_seconds: u32,
    #[serde(default)]
    pub intro_skip: IntroSkip,
    /// Downloaded titles offer the Quality menu; picking a quality streams
    /// the title from the server instead (Original goes back to the file).
    #[serde(default)]
    pub download_quality_streams: bool,
    /// Show key / mouse / gamepad glyphs in the player OSD.
    #[serde(default = "default_true")]
    pub show_player_hints: bool,
}

/// Emby's `IntroSkipMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum IntroSkip {
    #[default]
    ShowButton,
    AutoSkip,
    None,
}

impl IntroSkip {
    pub const ALL: [IntroSkip; 3] = [IntroSkip::ShowButton, IntroSkip::AutoSkip, IntroSkip::None];

    pub fn label(self) -> &'static str {
        match self {
            IntroSkip::ShowButton => "Show a Skip button",
            IntroSkip::AutoSkip => "Skip automatically",
            IntroSkip::None => "Don't offer to skip",
        }
    }
}

/// Emby's `SubtitleMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SubtitleMode {
    /// The file's own default or forced subtitles.
    Default,
    /// The preferred language whenever there is one.
    #[default]
    Always,
    OnlyForced,
    None,
    /// The preferred language only when the audio is in another language.
    Smart,
    /// Like Always, preferring tracks for the hard of hearing.
    HearingImpaired,
}

impl SubtitleMode {
    pub const ALL: [SubtitleMode; 6] = [
        SubtitleMode::Default,
        SubtitleMode::Always,
        SubtitleMode::OnlyForced,
        SubtitleMode::None,
        SubtitleMode::Smart,
        SubtitleMode::HearingImpaired,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SubtitleMode::Default => "The file's default",
            SubtitleMode::Always => "Always",
            SubtitleMode::OnlyForced => "Only forced",
            SubtitleMode::None => "None",
            SubtitleMode::Smart => "Smart (foreign audio only)",
            SubtitleMode::HearingImpaired => "Hearing impaired",
        }
    }
}

fn default_volume() -> f64 {
    100.0
}

fn default_up_next_seconds() -> u32 {
    10
}

fn default_up_next_opacity() -> f64 {
    1.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TrailerQuality {
    #[default]
    Best,
    #[serde(rename = "2160p")]
    P2160,
    #[serde(rename = "1440p")]
    P1440,
    #[serde(rename = "1080p")]
    P1080,
    #[serde(rename = "720p")]
    P720,
}

impl TrailerQuality {
    pub const ALL: [TrailerQuality; 5] = [
        TrailerQuality::Best,
        TrailerQuality::P2160,
        TrailerQuality::P1440,
        TrailerQuality::P1080,
        TrailerQuality::P720,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TrailerQuality::Best => "Best available",
            TrailerQuality::P2160 => "Up to 4K",
            TrailerQuality::P1440 => "Up to 1440p",
            TrailerQuality::P1080 => "Up to 1080p",
            TrailerQuality::P720 => "Up to 720p",
        }
    }

    pub fn max_height(self) -> Option<u32> {
        match self {
            TrailerQuality::Best => None,
            TrailerQuality::P2160 => Some(2160),
            TrailerQuality::P1440 => Some(1440),
            TrailerQuality::P1080 => Some(1080),
            TrailerQuality::P720 => Some(720),
        }
    }
}

impl PlaybackSettings {
    /// The default quality's cap in kbps (0 = original), from the current
    /// setting or an older config's Mbps one.
    pub fn bitrate_cap_kbps(&self) -> u32 {
        self.bitrate_cap_kbps
            .unwrap_or(self.bitrate_cap_mbps.saturating_mul(1_000))
    }

    pub fn set_bitrate_cap_kbps(&mut self, kbps: u32) {
        self.bitrate_cap_kbps = Some(kbps);
        // Older versions read this one; keep it a sane approximation.
        self.bitrate_cap_mbps = kbps / 1_000;
    }
}

impl Default for PlaybackSettings {
    fn default() -> Self {
        Self {
            mode: PlaybackMode::default(),
            bitrate_cap_mbps: 0,
            bitrate_cap_kbps: None,
            use_mpv_conf: false,
            bar_fill: default_bar_fill(),
            trailer_quality: TrailerQuality::default(),
            trailer_captions: true,
            keep_screen_on: true,
            do_not_disturb: false,
            dnd_on_command: String::new(),
            dnd_off_command: String::new(),
            hide_osd_when_paused: false,
            default_volume: default_volume(),
            up_next_seconds: default_up_next_seconds(),
            up_next_opacity: default_up_next_opacity(),
            autoplay_next: true,
            resume_rewind_seconds: 0,
            intro_skip: IntroSkip::default(),
            download_quality_streams: false,
            show_player_hints: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackMode {
    #[default]
    DirectPlayPreferred,
    CapBitrate,
    Ask,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioSettings {
    #[serde(default = "default_language")]
    pub preferred_language: String,
    #[serde(default)]
    pub passthrough: AudioPassthrough,
    /// Player-only mode: keep the file's default audio track, whatever its
    /// language.
    #[serde(default)]
    pub play_default_track: bool,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            preferred_language: default_language(),
            passthrough: AudioPassthrough::default(),
            play_default_track: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AudioPassthrough {
    #[default]
    Auto,
    Always,
    Downmix,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleSettings {
    #[serde(default = "default_language")]
    pub preferred_language: String,
    #[serde(default = "default_true")]
    pub prefer_text_over_burnin: bool,
    /// Subtitle size (mpv's `sub-scale`, 1.0 = normal), set from the
    /// player's subtitles menu.
    #[serde(default = "default_sub_scale")]
    pub scale: f64,
    /// Player-only mode: which subtitles start.
    #[serde(default)]
    pub mode: SubtitleMode,
}

fn default_sub_scale() -> f64 {
    1.0
}

impl Default for SubtitleSettings {
    fn default() -> Self {
        Self {
            preferred_language: default_language(),
            prefer_text_over_burnin: true,
            scale: default_sub_scale(),
            mode: SubtitleMode::default(),
        }
    }
}

/// Interpolation settings themselves live in SVP Manager, which attaches
/// over mpv's IPC socket; Preferences can override a few values of its
/// Automatic profile (`svp_override`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameGenSettings {
    #[serde(default)]
    pub default_backend: FrameGenBackend,
    /// SVP's install folder; empty means its usual place (see `svp::default_dir`).
    #[serde(default)]
    pub svp_dir: String,
    /// IPC socket SVP Manager connects to (SVP's own mpv.conf uses this).
    #[serde(default = "default_svp_socket")]
    pub svp_socket: String,
    /// Start SVP Manager when SVP is wanted and it isn't running. Unset
    /// means "only in gamescope", where nothing else would start it.
    #[serde(default)]
    pub auto_start_svp: Option<bool>,
    /// mpv's own frame blending when SVP isn't interpolating.
    #[serde(default)]
    pub smooth_without_svp: bool,
    /// Which VapourSynth SVP's filter runs on (Linux, Windows). Read once
    /// at startup: a running app can't swap its Python.
    #[serde(default)]
    pub vapoursynth: VapourSynthSource,
    /// Values for SVP's Automatic profile (Preferences → SVP), written into
    /// SVP's profiles.cfg before this app starts SVP Manager. Off by default,
    /// and SVP's file is then never touched.
    #[serde(
        default,
        skip_serializing_if = "crate::svp_profile::Overrides::is_unset"
    )]
    pub svp_override: crate::svp_profile::Overrides,
}

/// What SVP's own mpv setup uses on each OS: a named pipe on Windows
/// (mpv expands the bare name to `\\.\pipe\mpvpipe`), a Unix socket elsewhere.
#[cfg(windows)]
pub const DEFAULT_SVP_SOCKET: &str = "mpvpipe";
#[cfg(not(windows))]
pub const DEFAULT_SVP_SOCKET: &str = "/tmp/mpvsocket";

fn default_svp_socket() -> String {
    DEFAULT_SVP_SOCKET.to_string()
}

impl Default for FrameGenSettings {
    fn default() -> Self {
        Self {
            default_backend: FrameGenBackend::default(),
            svp_dir: String::new(),
            svp_socket: default_svp_socket(),
            auto_start_svp: None,
            smooth_without_svp: false,
            vapoursynth: VapourSynthSource::default(),
            svp_override: crate::svp_profile::Overrides::default(),
        }
    }
}

/// True for a valid SVP socket path (abstract `@` sockets are rejected
/// because any local user can connect to them).
pub fn is_valid_svp_socket(socket: &str) -> bool {
    !socket.trim().starts_with('@')
}

impl FrameGenSettings {
    pub fn auto_start_svp(&self) -> bool {
        self.auto_start_svp
            .unwrap_or_else(crate::gamescope::detected)
    }

    /// The configured socket, falling back to the default when blank or
    /// invalid (an abstract `@` socket).
    pub fn socket(&self) -> &str {
        match self.svp_socket.trim() {
            "" => DEFAULT_SVP_SOCKET,
            socket if !is_valid_svp_socket(socket) => {
                tracing::warn!(
                    "ignoring abstract SVP socket {socket:?}; using {DEFAULT_SVP_SOCKET}"
                );
                DEFAULT_SVP_SOCKET
            }
            socket => socket,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FrameGenBackend {
    /// `lsfg_vk` was a backend before 0.2.0; old configs map it to off.
    #[serde(alias = "lsfg_vk")]
    Off,
    /// The default: SVP attaches whenever SVP Manager is running.
    #[default]
    Svp,
}

/// Where libmpv's VapourSynth comes from (packaging/vsshim picks it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VapourSynthSource {
    /// SVP's own copy, which its plugins are built against.
    #[default]
    Builtin,
    /// The one installed on the system, with SVP's as the fallback.
    System,
}

fn default_bar_fill() -> String {
    "off".to_string()
}

fn default_language() -> String {
    "eng".to_string()
}

fn default_true() -> bool {
    true
}

/// Directory holding config.toml, the SQLite override db, and any other
/// per-install state (not XDG data/cache — kept together deliberately
/// since this app has no large asset cache to separate out).
#[cfg(target_os = "linux")]
pub fn config_dir() -> Result<PathBuf> {
    project_dirs()
        .map(|dirs| dirs.config_dir().to_path_buf())
        .context("could not determine config directory (no valid $HOME?)")
}

/// Windows: `%APPDATA%\EmbyClient+`; macOS: `~/Library/Application
/// Support/EmbyClient+` — not `directories`' names, which carry the GitHub
/// account. The first start moves a folder from that older layout.
#[cfg(not(target_os = "linux"))]
pub fn config_dir() -> Result<PathBuf> {
    static DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = directories::BaseDirs::new()?.config_dir().join(APP_FOLDER);
        if !dir.exists()
            && let Some(old) = project_dirs().map(|dirs| dirs.config_dir().to_path_buf())
            && old.is_dir()
        {
            let _ = std::fs::rename(&old, &dir);
        }
        Some(dir)
    })
    .clone()
    .context("could not determine the config directory")
}

/// Where caches go: images, built-in shaders, icons, staged mpv config.
/// Windows: `%LOCALAPPDATA%\EmbyClient+\cache`; macOS:
/// `~/Library/Caches/EmbyClient+`.
pub fn cache_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        return directories::BaseDirs::new()
            .map(|dirs| dirs.data_local_dir().join(APP_FOLDER).join("cache"));
    }
    if cfg!(target_os = "macos") {
        return directories::BaseDirs::new().map(|dirs| dirs.cache_dir().join(APP_FOLDER));
    }
    project_dirs().map(|dirs| dirs.cache_dir().to_path_buf())
}

/// The folder name on Windows and macOS.
#[cfg_attr(target_os = "linux", allow(dead_code))]
const APP_FOLDER: &str = "EmbyClient+";

fn project_dirs() -> Option<ProjectDirs> {
    ProjectDirs::from("com", "krakerz", "embyclientplus")
}

fn config_file_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.toml"))
}

impl Settings {
    /// Loads settings from disk, falling back to defaults if the file
    /// doesn't exist yet (first run).
    pub fn load() -> Result<Settings> {
        let path = config_file_path()?;
        if !path.exists() {
            return Ok(Settings::default());
        }
        let contents = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        toml::from_str(&contents).with_context(|| format!("failed to parse {}", path.display()))
    }

    /// Re-reads the file, applies `change`, and writes it back, so edits
    /// from different places (login, preferences) never clobber each other.
    pub fn update(change: impl FnOnce(&mut Settings)) -> Result<Settings> {
        let mut settings = Settings::load()?;
        change(&mut settings);
        settings.save()?;
        Ok(settings)
    }

    pub fn save(&self) -> Result<()> {
        let path = config_file_path()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let contents = toml::to_string_pretty(self).context("failed to serialize settings")?;
        if std::fs::read_to_string(&path).is_ok_and(|old| old == contents) {
            return Ok(());
        }
        write_atomic(&path, contents.as_bytes())
            .with_context(|| format!("failed to write {}", path.display()))
    }
}

/// Writes `contents` to a temporary file beside `path`, then renames it over
/// `path`, so a crash or power loss mid-write leaves the old file intact.
pub fn write_atomic(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    let temp = path.with_file_name(name);
    let mut file = std::fs::File::create(&temp)?;
    file.write_all(contents)?;
    file.sync_all()?;
    drop(file);
    // Replaces an existing `path` on Windows too (MOVEFILE_REPLACE_EXISTING).
    std::fs::rename(&temp, path)
}

#[cfg(test)]
mod tests {
    use super::{DisplayRate, DownloadQuality};

    #[test]
    fn download_quality_serde_names_round_trip() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Wrap {
            quality: DownloadQuality,
        }
        let names = ["original", "p1080-high", "p1080", "p720", "ask"];
        for (quality, name) in DownloadQuality::ALL.into_iter().zip(names) {
            let text = toml::to_string(&Wrap { quality }).unwrap();
            assert_eq!(text.trim(), format!("quality = \"{name}\""));
            let back: Wrap = toml::from_str(&text).unwrap();
            assert_eq!(back.quality, quality);
        }
    }

    #[test]
    fn downloads_without_quality_load_as_original() {
        let settings: super::Settings =
            toml::from_str("[downloads]\nresume_at_start = false\n").unwrap();
        assert_eq!(settings.downloads.quality, DownloadQuality::Original);
        assert_eq!(DownloadQuality::Ask.resolved(), DownloadQuality::Original);
        assert_eq!(DownloadQuality::P720.transcode(), Some((2000, 720)));
    }

    #[test]
    fn home_without_episode_summaries_loads_off() {
        let settings: super::Settings =
            toml::from_str("[home]\nseries_in_progress = true\n").unwrap();
        assert!(!settings.home.episode_summaries);
        assert!(settings.home.series_in_progress);
    }

    #[test]
    fn numbering_refresh_serde() {
        use super::NumberingRefresh;
        let missing: super::Settings = toml::from_str("[tracking]\ntrakt = false\n").unwrap();
        assert_eq!(
            missing.tracking.trakt_numbering_refresh,
            NumberingRefresh::EveryStart
        );
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Wrap {
            every: NumberingRefresh,
        }
        let names = ["every_start", "daily", "weekly", "never"];
        for (every, name) in NumberingRefresh::ALL.into_iter().zip(names) {
            let text = toml::to_string(&Wrap { every }).unwrap();
            assert_eq!(text.trim(), format!("every = \"{name}\""));
            let back: Wrap = toml::from_str(&text).unwrap();
            assert_eq!(back.every, every);
        }
        let unknown: super::Settings = toml::from_str(
            "[tracking]\ntrakt_numbering_refresh = \"hourly\"\ntrakt_sync_minutes = 5\n",
        )
        .unwrap();
        assert_eq!(
            unknown.tracking.trakt_numbering_refresh,
            NumberingRefresh::EveryStart
        );
        assert_eq!(unknown.tracking.trakt_sync_minutes, 5);
    }

    #[test]
    fn storage_defaults_when_missing() {
        let settings: super::Settings = toml::from_str("").unwrap();
        assert_eq!(settings.storage.image_cache_mb, 2048);
        assert_eq!(settings.storage.image_memory_mb, 256);
        assert_eq!(settings.storage.image_quality, 90);
    }

    #[test]
    fn display_rate_default_follows_the_mode() {
        assert_eq!(DisplayRate::resolve(None, false), DisplayRate::Automatic);
        assert_eq!(DisplayRate::resolve(None, true), DisplayRate::Off);
        let fixed = Some(DisplayRate::Fixed(40.0));
        assert_eq!(DisplayRate::resolve(fixed, true), DisplayRate::Fixed(40.0));
        assert_eq!(
            DisplayRate::resolve(Some(DisplayRate::Automatic), true),
            DisplayRate::Automatic
        );
    }

    #[test]
    fn display_rate_serde() {
        use super::VideoSettings;
        let read = |text: &str| toml::from_str::<VideoSettings>(text).unwrap().display_rate;
        assert_eq!(read(""), None);
        assert_eq!(
            read("display_rate = \"automatic\""),
            Some(DisplayRate::Automatic)
        );
        assert_eq!(read("display_rate = \"off\""), Some(DisplayRate::Off));
        assert_eq!(
            read("display_rate = \"72\""),
            Some(DisplayRate::Fixed(72.0))
        );
        assert_eq!(read("display_rate = \"1000\""), None);
        assert_eq!(read("display_rate = \"junk\""), None);
        for rate in [
            DisplayRate::Off,
            DisplayRate::Automatic,
            DisplayRate::Fixed(59.94),
        ] {
            let video = VideoSettings {
                display_rate: Some(rate),
                ..VideoSettings::default()
            };
            let text = toml::to_string_pretty(&video).unwrap();
            assert_eq!(read(&text), Some(rate), "{text}");
        }
        let text = toml::to_string_pretty(&VideoSettings::default()).unwrap();
        assert!(!text.contains("display_rate"));
    }

    use super::*;
    #[test]
    fn deband_reads_old_switch_and_levels() {
        let read = |text: &str| toml::from_str::<VideoSettings>(text).unwrap().deband;
        assert_eq!(read("deband = true"), DebandLevel::Medium);
        assert_eq!(read("deband = false"), DebandLevel::Off);
        assert_eq!(read("deband = \"strong\""), DebandLevel::Strong);
        assert_eq!(read(""), DebandLevel::Off);
    }

    #[test]
    fn old_colour_profile_keys_are_ignored() {
        let video = toml::from_str::<VideoSettings>(
            "color_profile = \"file\"\ncolor_profile_file = \"x\"\nsoftware_decoding = true",
        )
        .unwrap();
        assert!(video.software_decoding);
    }

    #[test]
    fn defaults_round_trip_through_toml() {
        let settings = Settings::default();
        let serialized = toml::to_string_pretty(&settings).unwrap();
        let parsed: Settings = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed.playback.mode, PlaybackMode::DirectPlayPreferred);
        assert_eq!(parsed.frame_gen.default_backend, FrameGenBackend::Svp);
    }

    #[test]
    fn legacy_lsfg_config_still_parses_as_off() {
        let legacy = r#"
            [frame_gen]
            default_backend = "lsfg_vk"

            [frame_gen.lsfg_vk]
            multiplier = 3
            flow_scale = 0.8
        "#;
        let parsed: Settings = toml::from_str(legacy).unwrap();
        assert_eq!(parsed.frame_gen.default_backend, FrameGenBackend::Off);
    }

    #[test]
    fn vapoursynth_source_defaults_to_builtin() {
        let parsed: Settings = toml::from_str("[frame_gen]\ndefault_backend = \"svp\"\n").unwrap();
        assert_eq!(parsed.frame_gen.vapoursynth, VapourSynthSource::Builtin);
        let parsed: Settings = toml::from_str("[frame_gen]\nvapoursynth = \"system\"\n").unwrap();
        assert_eq!(parsed.frame_gen.vapoursynth, VapourSynthSource::System);
        let saved = toml::to_string(&parsed).unwrap();
        assert!(saved.contains("vapoursynth = \"system\""));
    }

    #[test]
    fn window_defaults_and_fullscreen_modes() {
        let window = Settings::default().window;
        assert_eq!((window.width, window.height), (1280, 800));
        assert!(window.start_fullscreen(true));
        assert!(!window.start_fullscreen(false));
        let parsed: Settings = toml::from_str("[window]\nfullscreen = \"never\"\n").unwrap();
        assert!(!parsed.window.start_fullscreen(true));
        let parsed: Settings = toml::from_str("[window]\nfullscreen = \"auto\"\n").unwrap();
        assert_eq!(parsed.window.fullscreen, FullscreenMode::GamescopeOnly);
        let parsed: Settings = toml::from_str("[window]\nfullscreen = \"always\"\n").unwrap();
        assert!(parsed.window.start_fullscreen(false));
        assert_eq!(parsed.window.width, 1280);
    }

    #[test]
    fn device_id_is_generated_once() {
        let mut server = ServerSettings::default();
        assert!(server.ensure_device_id());
        let id = server.device_id.clone();
        assert!(!server.ensure_device_id());
        assert_eq!(server.device_id, id);
    }

    #[test]
    fn partial_toml_fills_in_defaults() {
        let partial = r#"
            [server]
            url = "http://192.168.1.3:8096"

            [frame_gen]
            default_backend = "svp"
        "#;
        let parsed: Settings = toml::from_str(partial).unwrap();
        assert_eq!(parsed.server.url, "http://192.168.1.3:8096");
        assert!(parsed.server.user_id.is_empty());
        assert_eq!(parsed.frame_gen.default_backend, FrameGenBackend::Svp);
        assert_eq!(parsed.frame_gen.socket(), DEFAULT_SVP_SOCKET);
        // Untouched sections still get their defaults.
        assert_eq!(parsed.audio.preferred_language, "eng");
        assert_eq!(parsed.playback.mode, PlaybackMode::DirectPlayPreferred);
    }

    #[test]
    fn svp_socket_rejects_abstract_prefix() {
        assert!(is_valid_svp_socket("/tmp/mpvsocket"));
        assert!(is_valid_svp_socket("mpvpipe"));
        assert!(is_valid_svp_socket(""));
        assert!(!is_valid_svp_socket("@mpvsocket"));
        assert!(!is_valid_svp_socket("  @mpvsocket"));

        let mut fg = FrameGenSettings {
            svp_socket: "@mpvsocket".into(),
            ..Default::default()
        };
        assert_eq!(fg.socket(), DEFAULT_SVP_SOCKET);
        fg.svp_socket = "  ".into();
        assert_eq!(fg.socket(), DEFAULT_SVP_SOCKET);
        fg.svp_socket = "/run/user/1000/mpvsocket".into();
        assert_eq!(fg.socket(), "/run/user/1000/mpvsocket");
    }

    #[test]
    fn bitrate_cap_reads_old_mbps_configs() {
        let old: Settings = toml::from_str("[playback]\nbitrate_cap_mbps = 6\n").unwrap();
        assert_eq!(old.playback.bitrate_cap_kbps(), 6_000);
        let mut new = Settings::default();
        assert_eq!(new.playback.bitrate_cap_kbps(), 0);
        new.playback.set_bitrate_cap_kbps(720);
        assert_eq!(new.playback.bitrate_cap_kbps(), 720);
        let saved = toml::to_string(&new).unwrap();
        let reloaded: Settings = toml::from_str(&saved).unwrap();
        assert_eq!(reloaded.playback.bitrate_cap_kbps(), 720);
    }
}
