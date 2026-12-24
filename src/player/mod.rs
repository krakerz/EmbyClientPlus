pub mod compositor;
pub mod diag;
pub mod user_config;
pub mod video_area;

use std::sync::{Mutex, OnceLock};

use anyhow::{Result, anyhow};
use libmpv2::events::{Event, PropertyData};
use libmpv2::{EndFileReason, Format, Mpv};

/// Label SVP Manager gives the vapoursynth filter it adds.
const SVP_FILTER_LABEL: &str = "@svp";

/// Display size before and after the filter chain; they differ once SVP's
/// black-bar lighting pads the frame.
const GEOMETRY_PROPERTIES: [&str; 4] = [
    "video-params/dw",
    "video-params/dh",
    "video-out-params/dw",
    "video-out-params/dh",
];

/// Observed properties beyond geometry, with the formats they're read in.
/// `time-pos` is deliberately absent: it changes every frame (120 fps under
/// SVP), so the UI polls it instead.
const STATE_PROPERTIES: [(&str, Format); 8] = [
    ("pause", Format::Flag),
    ("duration", Format::Double),
    ("track-list", Format::String),
    ("aid", Format::String),
    ("sid", Format::String),
    ("volume", Format::Double),
    ("mute", Format::Flag),
    ("playlist-pos", Format::Int64),
];

pub const END_FILE_REASON_EOF: EndFileReason = 0;
pub const END_FILE_REASON_ERROR: EndFileReason = 4;

/// Something the UI may need to react to, sent from mpv's event thread.
#[derive(Debug, Clone, PartialEq)]
pub enum PlayerEvent {
    /// The video's pre- or post-filter size changed.
    Geometry,
    Pause(bool),
    Duration(f64),
    /// Track list or the selected audio/subtitle track changed.
    Tracks,
    /// Volume or mute changed.
    Volume,
    FileLoaded,
    /// mpv moved to another playlist entry (music queue).
    PlaylistPos(i64),
    /// Playback ended: end of file, error, or our own stop/replace.
    Finished(EndFileReason),
}

/// Extra zoom (log2) the user chose, added to the automatic fit.
static USER_ZOOM: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How the picture is shaped in the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Aspect {
    /// The whole picture, bars where needed.
    #[default]
    Fit,
    /// Fill the window, cropping the overflow.
    Fill,
    /// Fill the window, distorting the picture.
    Stretch,
    Force16x9,
    Force4x3,
    Force21x9,
}

impl Aspect {
    pub const ALL: [Aspect; 6] = [
        Aspect::Fit,
        Aspect::Fill,
        Aspect::Stretch,
        Aspect::Force16x9,
        Aspect::Force4x3,
        Aspect::Force21x9,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Aspect::Fit => "fit",
            Aspect::Fill => "fill",
            Aspect::Stretch => "stretch",
            Aspect::Force16x9 => "16:9",
            Aspect::Force4x3 => "4:3",
            Aspect::Force21x9 => "21:9",
        }
    }

    pub fn from_name(name: &str) -> Option<Aspect> {
        Aspect::ALL.into_iter().find(|a| a.name() == name)
    }

    pub fn label(self) -> &'static str {
        match self {
            Aspect::Fit => "Fit",
            Aspect::Fill => "Fill (crop)",
            Aspect::Stretch => "Stretch",
            Aspect::Force16x9 => "16:9",
            Aspect::Force4x3 => "4:3",
            Aspect::Force21x9 => "21:9",
        }
    }

    /// (panscan, keepaspect, video-aspect-override) for mpv.
    fn mpv_properties(self) -> (f64, bool, &'static str) {
        match self {
            Aspect::Fit => (0.0, true, "no"),
            Aspect::Fill => (1.0, true, "no"),
            Aspect::Stretch => (0.0, false, "no"),
            Aspect::Force16x9 => (0.0, true, "16:9"),
            Aspect::Force4x3 => (0.0, true, "4:3"),
            Aspect::Force21x9 => (0.0, true, "2.39:1"),
        }
    }
}

/// The bar fill style (see `compositor`), read by the render callback.
static BAR_FILL: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Mirrors whether frame blending is on, since mpv keeps it across files.
static SMOOTH_MOTION: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Subtitle files to add once the file that was just asked for has loaded.
static PENDING_SUBTITLES: Mutex<Vec<SubtitleFile>> = Mutex::new(Vec::new());

/// An external subtitle for mpv to add, with the labels to show for it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SubtitleFile {
    /// A URL or a file path.
    pub url: String,
    pub title: Option<String>,
    /// Language code (`eng`, `tha`, ...).
    pub lang: Option<String>,
    /// Show it right away (a web link's captions) instead of leaving the
    /// choice to mpv's language rules and the initial track selection.
    pub select: bool,
}

impl SubtitleFile {
    /// A subtitle with no labels of its own, shown from the start.
    pub fn plain(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            select: true,
            ..Default::default()
        }
    }

    /// A subtitle file beside a local video: `Movie.eng.srt` is English.
    pub fn beside_video(path: impl Into<String>) -> Self {
        let url = path.into();
        let lang = std::path::Path::new(&url)
            .file_stem()
            .and_then(|stem| std::path::Path::new(stem).extension())
            .and_then(|tag| tag.to_str())
            .filter(|tag| {
                (2..=3).contains(&tag.len()) && tag.chars().all(|c| c.is_ascii_alphabetic())
            })
            .map(str::to_ascii_lowercase);
        Self {
            url,
            title: None,
            lang,
            select: false,
        }
    }

    /// Arguments of mpv's `sub-add`: `<url> <flags> [<title> [<lang>]]`.
    /// Trailing empty ones are left off; an empty title falls back to the
    /// file name.
    fn sub_add_args(&self) -> Vec<&str> {
        let flags = if self.select { "select" } else { "auto" };
        let mut args = vec![self.url.as_str(), flags];
        if self.title.is_some() || self.lang.is_some() {
            args.push(self.title.as_deref().unwrap_or(""));
        }
        if let Some(lang) = &self.lang {
            args.push(lang);
        }
        args
    }
}

/// Adds the subtitles queued by `load_at`, one `sub-add` each in order.
/// (`sub-files-append` as a per-file option keeps only the last of several
/// files, and can't carry titles or languages.) Runs before the UI hears
/// about the loaded file, so the initial track choice sees them all.
fn add_pending_subtitles(mpv: &Mpv) {
    let files = std::mem::take(&mut *PENDING_SUBTITLES.lock().unwrap_or_else(|e| e.into_inner()));
    for file in files {
        if let Err(e) = mpv.command("sub-add", &file.sub_add_args()) {
            tracing::warn!(
                "couldn't add subtitle {}: {e:?}",
                crate::logging::redact(&file.url)
            );
        }
    }
}

static EVENT_HANDLER: OnceLock<Box<dyn Fn(PlayerEvent) + Send + Sync>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Audio,
    Subtitle,
    Video,
}

/// One entry of mpv's `track-list`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Track {
    pub id: i64,
    pub kind: Option<TrackKind>,
    pub selected: bool,
    pub lang: Option<String>,
    pub title: Option<String>,
    pub codec: Option<String>,
    pub default: bool,
    pub forced: bool,
    pub external: bool,
    /// Stream index inside the container (matches Emby's `MediaStream.Index`
    /// for embedded streams).
    pub ff_index: Option<i64>,
    pub external_filename: Option<String>,
}

/// Smallest and largest subtitle size the menu allows.
pub const SUB_SCALE_RANGE: (f64, f64) = (0.5, 3.0);

/// Hardware decoders, in order, while SVP is on (copy-back: SVP needs
/// frames in RAM). Windows: D3D11, which every GPU there has; macOS:
/// VideoToolbox; Linux: VA-API (see below).
const HWDEC_COPY: &str = if cfg!(windows) {
    "d3d11va-copy,auto-copy"
} else if cfg!(target_os = "macos") {
    "videotoolbox-copy,auto-copy"
} else {
    "vaapi-copy,auto-copy"
};
/// Without SVP: frames stay on the GPU. mpv skips the first entry when
/// the render context has no interop for it (Windows: GTK's WGL has none).
const HWDEC_DIRECT: &str = if cfg!(windows) {
    "d3d11va,d3d11va-copy,auto-copy"
} else if cfg!(target_os = "macos") {
    "videotoolbox,videotoolbox-copy,auto-copy"
} else {
    "vaapi,vaapi-copy,auto-copy"
};
/// Whether SVP's socket is open, i.e. which of the two above applies.
static SVP_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Options Preferences → Video sets, and their values when mpv started
/// (mpv's defaults or the user's mpv.conf), for the Auto quality.
const VIDEO_PROPERTIES: [&str; 14] = [
    "scale",
    "cscale",
    "dscale",
    "deband",
    "deband-iterations",
    "deband-threshold",
    "deband-range",
    "deband-grain",
    "correct-downscaling",
    "linear-downscaling",
    "sigmoid-upscaling",
    "dither",
    "deinterlace",
    "hwdec",
];
static CURRENT: OnceLock<Player> = OnceLock::new();
static STARTED_VIDEO: OnceLock<Vec<(&'static str, String)>> = OnceLock::new();

thread_local! {
    /// The shader files this app added to mpv's list (see `set_shaders`).
    static APPLIED_SHADERS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn flag(on: bool) -> &'static str {
    if on { "yes" } else { "no" }
}

/// Handle to the app's single libmpv instance.
#[derive(Clone, Copy)]
pub struct Player {
    mpv: &'static Mpv,
}

impl Player {
    /// Must run after GTK init: GTK applies the user's locale, and libmpv
    /// refuses to initialize unless LC_NUMERIC is "C".
    /// `config_dir`: an mpv config directory to load (the user's mpv.conf,
    /// filtered; see `user_config`), or `None` for mpv's defaults only.
    pub fn new(config_dir: Option<&std::path::Path>) -> Result<Self> {
        // SAFETY: called on the GTK main thread before any mpv threads exist.
        unsafe { libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr()) };
        let mpv = Mpv::with_initializer(|init| {
            if let Some(dir) = config_dir {
                init.set_property("config-dir", dir.to_string_lossy().as_ref())?;
                init.set_property("config", "yes")?;
            }
            // Render-API output only; without this mpv may open its own window.
            init.set_property("vo", "libmpv")?;
            // mpv's messages go through `tracing` (and the log file) instead.
            init.set_property("terminal", "no")?;
            // Mirrors SVP's own [svp] mpv.conf profile: vapoursynth needs
            // decoded frames in system memory, and frame-dropping hr-seeks
            // desync audio once the filter is active.
            // VA-API first: mpv's auto order now tries Vulkan video first,
            // whose decoder faults on some AMD cards (RDNA4, 10-bit), and
            // with SVP's ROCm OpenCL loaded a GPU fault aborts the app.
            init.set_property("hwdec", HWDEC_COPY)?;
            init.set_property("hr-seek-framedrop", "no")?;
            // We pick tracks ourselves once the file is loaded.
            init.set_property("sub-auto", "no")?;
            Ok(())
        })
        .map_err(|e| anyhow!("failed to initialize libmpv: {e:?}"))?;

        // One instance for the app's whole lifetime: render contexts borrow
        // it, and the event thread needs it too.
        let mpv: &'static Mpv = Box::leak(Box::new(mpv));
        // SAFETY: valid handle for the process lifetime; static C string.
        let status =
            unsafe { libmpv2_sys::mpv_request_log_messages(mpv.ctx.as_ptr(), c"info".as_ptr()) };
        if status < 0 {
            tracing::warn!("mpv log messages unavailable (error {status})");
        }
        let observed = GEOMETRY_PROPERTIES
            .iter()
            .map(|&name| (name, Format::Int64))
            .chain(STATE_PROPERTIES);
        for (id, (name, format)) in (1..).zip(observed) {
            mpv.observe_property(name, format, id)
                .map_err(|e| anyhow!("failed to observe {name}: {e:?}"))?;
        }
        // Read (and logged) once, before playback.
        diag::switches();
        spawn_event_thread(mpv);
        diag::spawn_stats_thread(mpv);
        diag::spawn_health_thread(mpv);
        let player = Self { mpv };
        let _ = CURRENT.set(player);
        Ok(player)
    }

    /// The app's player, once created.
    pub fn current() -> Option<Self> {
        CURRENT.get().copied()
    }

    /// The video's frame rate: mpv's `container-fps`, else the estimate the
    /// filters see. `None` before a file is playing.
    pub fn movie_fps(self) -> Option<f64> {
        ["container-fps", "estimated-vf-fps"]
            .into_iter()
            .find_map(|name| self.mpv.get_property::<f64>(name).ok().filter(|f| *f > 0.0))
    }

    pub(crate) fn mpv(self) -> &'static Mpv {
        self.mpv
    }

    /// Registers the handler run (on mpv's event thread) for every
    /// [`PlayerEvent`]. Only the first registration sticks.
    pub fn on_event(self, handler: impl Fn(PlayerEvent) + Send + Sync + 'static) {
        let _ = EVENT_HANDLER.set(Box::new(handler));
    }

    /// Zooms so the original picture fills the window even when SVP's
    /// black-bar lighting has padded the frame to the monitor's aspect ratio
    /// (SVP assumes fullscreen); the glow then only shows in real spare space.
    pub fn fit_to_window(self, window_width: i32, window_height: i32) -> Result<()> {
        let Some([src_w, src_h, out_w, out_h]) = self.geometry() else {
            // No video yet; the user's zoom still applies.
            return self.set("video-zoom", self.user_zoom());
        };
        let zoom = padding_zoom(
            (src_w as f64, src_h as f64),
            (out_w as f64, out_h as f64),
            (window_width as f64, window_height as f64),
        );
        self.mpv
            .set_property("video-zoom", zoom + self.user_zoom())
            .map_err(|e| anyhow!("failed to set video-zoom: {e:?}"))
    }

    fn geometry(self) -> Option<[i64; 4]> {
        let mut values = [0; 4];
        for (value, name) in values.iter_mut().zip(GEOMETRY_PROPERTIES) {
            *value = self.mpv.get_property::<i64>(name).ok()?;
        }
        values.iter().all(|&v| v > 0).then_some(values)
    }

    pub fn load(self, target: &str) -> Result<()> {
        PENDING_SUBTITLES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.command("loadfile", &[target])
    }

    /// Plays `target` from `start_seconds`, with extra subtitle files
    /// loaded alongside (they show up in `track-list` by URL).
    /// `audio_file`: a separate audio stream to play with it (web trailers).
    pub fn load_at(
        self,
        target: &str,
        start_seconds: f64,
        subtitle_files: Vec<SubtitleFile>,
        audio_file: Option<&str>,
    ) -> Result<()> {
        // Filters outlive the file: SVP's would start the new one with the
        // previous file's script, until SVP Manager swaps in its own a few
        // seconds later (interpolation visibly starting twice).
        self.remove_svp_filter();
        *PENDING_SUBTITLES.lock().unwrap_or_else(|e| e.into_inner()) = subtitle_files;
        // mpv ≥ 0.38 takes the playlist index before the per-file options.
        self.command(
            "loadfile",
            &[
                target,
                "replace",
                "-1",
                &file_options(start_seconds, audio_file),
            ],
        )
    }

    /// Queues `target` after the current file (gapless with
    /// `prefetch-playlist`).
    pub fn append(self, target: &str) -> Result<()> {
        self.command("loadfile", &[target, "append"])
    }

    pub fn playlist_remove(self, index: i64) -> Result<()> {
        self.command("playlist-remove", &[&index.to_string()])
    }

    /// Music mode: no video track (cover art isn't decoded as video), the
    /// next track preloaded for gapless playback.
    pub fn set_audio_only(self, audio_only: bool) -> Result<()> {
        self.set("vid", if audio_only { "no" } else { "auto" })?;
        self.set(
            "audio-display",
            if audio_only { "no" } else { "embedded-first" },
        )?;
        self.set("prefetch-playlist", audio_only)
    }

    pub fn set_pause(self, paused: bool) -> Result<()> {
        self.set("pause", paused)
    }

    pub fn set_loop_file(self, on: bool) -> Result<()> {
        self.set("loop-file", if on { "inf" } else { "no" })
    }

    pub fn stop(self) -> Result<()> {
        self.command("stop", &[])
    }

    /// Current playback position, once a file is playing.
    pub fn position(self) -> Option<f64> {
        self.mpv.get_property::<f64>("time-pos").ok()
    }

    pub fn duration(self) -> Option<f64> {
        self.mpv
            .get_property::<f64>("duration")
            .ok()
            .filter(|d| *d > 0.0)
    }

    pub fn is_paused(self) -> bool {
        self.mpv.get_property::<bool>("pause").unwrap_or(false)
    }

    pub fn toggle_pause(self) -> Result<()> {
        self.command("cycle", &["pause"])
    }

    pub fn seek_relative(self, seconds: i32) -> Result<()> {
        self.command("seek", &[&seconds.to_string(), "relative"])
    }

    pub fn seek_absolute(self, seconds: f64) -> Result<()> {
        self.command("seek", &[&format!("{seconds:.3}"), "absolute"])
    }

    /// 0–100 (mpv allows up to `volume-max`, 130 by default).
    /// Subtitle size (1.0 = normal).
    pub fn subtitle_scale(self) -> f64 {
        self.mpv.get_property::<f64>("sub-scale").unwrap_or(1.0)
    }

    pub fn set_subtitle_scale(self, scale: f64) -> Result<()> {
        self.set(
            "sub-scale",
            scale.clamp(SUB_SCALE_RANGE.0, SUB_SCALE_RANGE.1),
        )
    }

    /// Subtitle timing offset in seconds (positive: shown later).
    pub fn subtitle_delay(self) -> f64 {
        self.mpv.get_property::<f64>("sub-delay").unwrap_or(0.0)
    }

    pub fn set_subtitle_delay(self, seconds: f64) -> Result<()> {
        self.set("sub-delay", seconds)
    }

    pub fn volume(self) -> f64 {
        self.mpv.get_property::<f64>("volume").unwrap_or(100.0)
    }

    pub fn set_volume(self, volume: f64) -> Result<()> {
        self.set("volume", volume.clamp(0.0, 130.0))
    }

    pub fn is_muted(self) -> bool {
        self.mpv.get_property::<bool>("mute").unwrap_or(false)
    }

    pub fn toggle_mute(self) -> Result<()> {
        self.command("cycle", &["mute"])
    }

    pub fn tracks(self) -> Vec<Track> {
        let count = self
            .mpv
            .get_property::<i64>("track-list/count")
            .unwrap_or(0);
        (0..count).filter_map(|n| self.track(n)).collect()
    }

    fn track(self, n: i64) -> Option<Track> {
        let string = |key: &str| {
            self.mpv
                .get_property::<String>(&format!("track-list/{n}/{key}"))
                .ok()
                .filter(|v| !v.is_empty())
        };
        let flag = |key: &str| {
            self.mpv
                .get_property::<bool>(&format!("track-list/{n}/{key}"))
                .unwrap_or(false)
        };
        let int = |key: &str| {
            self.mpv
                .get_property::<i64>(&format!("track-list/{n}/{key}"))
                .ok()
        };
        Some(Track {
            id: int("id")?,
            kind: string("type").as_deref().and_then(track_kind),
            selected: flag("selected"),
            lang: string("lang"),
            title: string("title"),
            codec: string("codec"),
            default: flag("default"),
            forced: flag("forced"),
            external: flag("external"),
            ff_index: int("ff-index"),
            external_filename: string("external-filename"),
        })
    }

    pub fn set_audio(self, id: i64) -> Result<()> {
        self.set("aid", id)
    }

    /// `None` turns subtitles off.
    pub fn set_subtitle(self, id: Option<i64>) -> Result<()> {
        match id {
            Some(id) => self.set("sid", id),
            None => self.set("sid", "no"),
        }
    }

    /// Exposes (or closes) `socket`, the IPC path SVP Manager attaches to
    /// (its default is /tmp/mpvsocket). Turning it off also drops the
    /// filter SVP already added; turning it on lets SVP Manager find us.
    pub fn set_svp(self, socket: &str, enabled: bool) -> Result<()> {
        SVP_ON.store(enabled, std::sync::atomic::Ordering::Relaxed);
        // Game Mode's display rate follows SVP's output (see `diag`).
        diag::apply_display_rate(self);
        self.update_video_sync()?;
        if enabled {
            self.switch_hwdec(HWDEC_DIRECT, HWDEC_COPY);
            let result = self.set("input-ipc-server", socket);
            #[cfg(unix)]
            if result.is_ok() {
                secure_ipc_socket(socket.to_string());
            }
            diag::log_config(self.mpv, "SVP on");
            result
        } else {
            // Clearing the option only closes the listening socket; mpv
            // keeps serving clients already connected, so SVP Manager
            // would stay attached and re-add its filter on the next file.
            self.set("input-ipc-server", "")?;
            let dropped = disconnect_ipc_clients(socket);
            if dropped > 0 {
                tracing::info!("disconnected {dropped} SVP client(s)");
            }
            // Before the filter goes: mpv restarts the decoder with a seek to
            // the current frame, which it skips while the filter chain is
            // being rebuilt; AV1 then fails until the next keyframe and
            // drops to software decoding.
            self.switch_hwdec(HWDEC_COPY, HWDEC_DIRECT);
            self.remove_svp_filter();
            diag::log_config(self.mpv, "SVP off");
            Ok(())
        }
    }

    /// Takes effect at once (mpv reinits the decoder). Software decoding and
    /// a user's own hwdec are left alone.
    fn switch_hwdec(self, from: &str, to: &str) {
        if self.mpv.get_property::<String>("hwdec").ok().as_deref() == Some(from)
            && let Err(e) = self.set("hwdec", to)
        {
            tracing::warn!("{e:#}");
        }
    }

    pub fn bar_fill(self) -> compositor::BarFill {
        match BAR_FILL.load(std::sync::atomic::Ordering::Relaxed) {
            1 => compositor::BarFill::Blur,
            2 => compositor::BarFill::Glow,
            _ => compositor::BarFill::Off,
        }
    }

    /// While a fill is on, subtitles stay inside the picture (mpv would
    /// otherwise place some in the bars, under the fill).
    pub fn set_bar_fill(self, fill: compositor::BarFill) -> Result<()> {
        let value = match fill {
            compositor::BarFill::Off => 0,
            compositor::BarFill::Blur => 1,
            compositor::BarFill::Glow => 2,
        };
        BAR_FILL.store(value, std::sync::atomic::Ordering::Relaxed);
        self.set("sub-use-margins", fill == compositor::BarFill::Off)
    }

    /// Where the picture sits in the render target, if there are bars.
    pub fn video_rect(self) -> Option<compositor::VideoRect> {
        let get = |key: &str| {
            self.mpv
                .get_property::<i64>(&format!("osd-dimensions/{key}"))
                .ok()
        };
        compositor::VideoRect::from_osd(
            get("w")?,
            get("h")?,
            get("ml")?,
            get("mr")?,
            get("mt")?,
            get("mb")?,
        )
    }

    pub fn set_aspect(self, aspect: Aspect) -> Result<()> {
        let (panscan, keepaspect, override_) = aspect.mpv_properties();
        self.set("panscan", panscan)?;
        self.set("keepaspect", keepaspect)?;
        self.set("video-aspect-override", override_)
    }

    pub fn user_zoom(self) -> f64 {
        f64::from_bits(USER_ZOOM.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Takes effect at the next `fit_to_window`.
    pub fn set_user_zoom(self, zoom: f64) {
        USER_ZOOM.store(
            zoom.clamp(-2.0, 2.0).to_bits(),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Whether `set_smooth_motion(true)` is in effect.
    pub fn smooth_motion(self) -> bool {
        SMOOTH_MOTION.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// mpv's own frame blending to the display rate: smoother motion than
    /// plain playback, though not real interpolation like SVP.
    pub fn set_smooth_motion(self, enabled: bool) -> Result<()> {
        SMOOTH_MOTION.store(enabled, std::sync::atomic::Ordering::Relaxed);
        self.set("interpolation", flag(enabled))?;
        self.update_video_sync()?;
        if enabled {
            self.set("tscale", "oversample")?;
        }
        Ok(())
    }

    /// Times frames to the display's refresh (see `set_display_fps`) for
    /// smooth motion and for SVP, whose ~120 fps output otherwise drops
    /// frames against a 120 Hz display; mpv stretches audio slightly to match.
    fn update_video_sync(self) -> Result<()> {
        let display = self.smooth_motion() || SVP_ON.load(std::sync::atomic::Ordering::Relaxed);
        let mode = diag::switches()
            .video_sync
            .as_deref()
            .unwrap_or(if display { "display-resample" } else { "audio" });
        self.set("video-sync", mode)
    }

    /// The refresh rate of the monitor showing the video: libmpv can't
    /// detect it, and display-synced timing needs it.
    pub fn set_display_fps(self, fps: f64) -> Result<()> {
        self.set("display-fps-override", fps)
    }

    /// Scaling and processing per Preferences (`video`). Auto puts back
    /// what mpv started with: its defaults, or the user's mpv.conf.
    pub fn apply_video(self, video: &crate::config::VideoSettings) -> Result<()> {
        use crate::config::VideoQuality;
        let started = STARTED_VIDEO.get_or_init(|| {
            VIDEO_PROPERTIES
                .iter()
                .map(|&name| {
                    (
                        name,
                        self.mpv.get_property::<String>(name).unwrap_or_default(),
                    )
                })
                .collect()
        });
        let initial = |name: &str| {
            started
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, value)| value.clone())
                .unwrap_or_default()
        };
        let (scale, cscale, dscale, deband) = match video.quality {
            VideoQuality::Auto => (
                initial("scale"),
                initial("cscale"),
                initial("dscale"),
                initial("deband"),
            ),
            VideoQuality::Fast => (
                "bilinear".into(),
                "bilinear".into(),
                "bilinear".into(),
                "no".into(),
            ),
            VideoQuality::Balanced => (
                "spline36".into(),
                "spline36".into(),
                "mitchell".into(),
                "no".into(),
            ),
            VideoQuality::HighQuality => (
                "ewa_lanczossharp".into(),
                "ewa_lanczossharp".into(),
                "mitchell".into(),
                "yes".into(),
            ),
            VideoQuality::Custom => (
                video.upscaler.clone(),
                video.chroma_scaler.clone(),
                video.downscaler.clone(),
                flag(video.deband != crate::config::DebandLevel::Off).into(),
            ),
        };
        // mpv's own "fast" profile skips these too; elsewhere they're cheap.
        let extras = |name: &str| match video.quality {
            VideoQuality::Auto => initial(name),
            VideoQuality::Fast => "no".into(),
            _ => "yes".into(),
        };
        let dither = match video.quality {
            VideoQuality::Auto => initial("dither"),
            VideoQuality::Fast => "no".into(),
            // mpv's own default.
            _ => "fruit".into(),
        };
        let [iterations, threshold, range, grain] = match video.quality {
            VideoQuality::Auto => [
                "deband-iterations",
                "deband-threshold",
                "deband-range",
                "deband-grain",
            ]
            .map(initial),
            quality => {
                let level = match quality {
                    VideoQuality::Custom => video.deband,
                    // High quality's "on"; Fast and Balanced have it off anyway.
                    _ => crate::config::DebandLevel::Medium,
                };
                let (iterations, threshold, range, grain) = level.params();
                [iterations, threshold, range, grain].map(|n| n.to_string())
            }
        };
        let hwdec = if video.software_decoding {
            "no".into()
        } else if [HWDEC_COPY, HWDEC_DIRECT].contains(&initial("hwdec").as_str()) {
            // Ours (`set_svp` may have switched it before this first ran).
            if SVP_ON.load(std::sync::atomic::Ordering::Relaxed) {
                HWDEC_COPY.into()
            } else {
                HWDEC_DIRECT.into()
            }
        } else {
            // The user's mpv.conf.
            initial("hwdec")
        };
        let values = [
            ("scale", scale),
            ("cscale", cscale),
            ("dscale", dscale),
            ("deband", deband),
            ("deband-iterations", iterations),
            ("deband-threshold", threshold),
            ("deband-range", range),
            ("deband-grain", grain),
            ("correct-downscaling", extras("correct-downscaling")),
            ("linear-downscaling", extras("linear-downscaling")),
            ("sigmoid-upscaling", extras("sigmoid-upscaling")),
            ("dither", dither),
            (
                "deinterlace",
                (if video.deinterlace { "auto" } else { "no" }).into(),
            ),
            ("hwdec", hwdec),
        ];
        // One bad value mustn't keep the rest from applying.
        let mut failed = None;
        for (name, value) in values {
            // An empty value is a valid default for some (cscale): set it too.
            if self.mpv.get_property::<String>(name).ok().as_deref() != Some(value.as_str())
                && let Err(e) = self.set(name, value.as_str())
            {
                failed.get_or_insert(e);
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Puts `files` in mpv's shader list in place of the ones this app set
    /// before; shaders from the user's mpv.conf stay.
    pub fn set_shaders(self, files: &[std::path::PathBuf]) -> Result<()> {
        let files: Vec<String> = files
            .iter()
            .map(|f| f.to_string_lossy().into_owned())
            .collect();
        let previous = APPLIED_SHADERS.with(|applied| applied.borrow().clone());
        if previous == files {
            return Ok(());
        }
        for file in &previous {
            self.command("change-list", &["glsl-shaders", "remove", file])?;
        }
        APPLIED_SHADERS.with(|applied| applied.borrow_mut().clear());
        for file in &files {
            self.command("change-list", &["glsl-shaders", "append", file])?;
            APPLIED_SHADERS.with(|applied| applied.borrow_mut().push(file.clone()));
        }
        Ok(())
    }

    /// Drops SVP's filter, only when it's there: mpv warns about removing
    /// a label it doesn't have.
    fn remove_svp_filter(self) {
        let present = self
            .mpv
            .get_property::<String>("vf")
            .is_ok_and(|vf| vf.contains(SVP_FILTER_LABEL));
        if present && let Err(e) = self.command("vf", &["remove", SVP_FILTER_LABEL]) {
            tracing::warn!("{e:#}");
        }
    }

    /// Whether SVP Manager has added its filter to this playback.
    pub fn svp_attached(self) -> bool {
        self.mpv
            .get_property::<String>("vf")
            .is_ok_and(|vf| vf.contains("svp"))
    }

    pub fn quit(self) -> Result<()> {
        self.command("quit", &[])
    }

    fn set<T: libmpv2::SetData>(self, name: &str, value: T) -> Result<()> {
        self.mpv
            .set_property(name, value)
            .map_err(|e| anyhow!("failed to set {name}: {e:?}"))
    }

    fn command(self, name: &str, args: &[&str]) -> Result<()> {
        self.mpv
            .command(name, args)
            .map_err(|e| anyhow!("mpv command {name} failed: {e:?}"))
    }
}

/// Windows: disconnects every instance of the named pipe `name` (as given
/// to input-ipc-server, e.g. `mpvpipe`) that this process serves, so SVP
/// sees the connection close. Without it SVP keeps the old instance open
/// and mpv can't create the pipe again when SVP is turned back on.
/// Handles are small multiples of 4; each is checked to be a pipe of that
/// name before anything is done to it.
#[cfg(windows)]
fn disconnect_ipc_clients(name: &str) -> usize {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_NAME_INFO, FILE_TYPE_PIPE, FileNameInfo, GetFileInformationByHandleEx, GetFileType,
    };
    use windows_sys::Win32::System::Pipes::DisconnectNamedPipe;

    // `\\.\pipe\mpvpipe`, `mpvpipe` → the name the pipe file system reports.
    let wanted = format!("\\{}", name.rsplit(['\\', '/']).next().unwrap_or(name));
    let mut count = 0;
    for value in (4..=0x4000usize).step_by(4) {
        let handle = value as HANDLE;
        // SAFETY: GetFileType only inspects the handle; values that aren't
        // open handles just fail.
        if unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
            continue;
        }
        // FILE_NAME_INFO plus room for the name (UTF-16).
        let mut buffer = [0u32; 130];
        // SAFETY: the buffer is large and aligned enough for FILE_NAME_INFO
        // with a 512-byte name; the call writes at most `size_of_val` bytes.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileNameInfo,
                buffer.as_mut_ptr().cast(),
                std::mem::size_of_val(&buffer) as u32,
            )
        };
        if ok == 0 {
            continue;
        }
        // SAFETY: filled in by the call above.
        let info = unsafe { &*(buffer.as_ptr() as *const FILE_NAME_INFO) };
        let len = (info.FileNameLength as usize / 2).min(255);
        // SAFETY: `len` UTF-16 units follow FileName inside the buffer.
        let units = unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), len) };
        if !String::from_utf16_lossy(units).eq_ignore_ascii_case(&wanted) {
            continue;
        }
        // SAFETY: a server end of our own pipe; mpv's thread still owns
        // closing it, which this doesn't do.
        if unsafe { DisconnectNamedPipe(handle) } != 0 {
            count += 1;
        }
    }
    count
}

/// Checks whether an IPC socket path belongs to us and is actually a socket.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SocketOwnership {
    Ours,
    Other,
}

#[cfg(unix)]
fn check_socket_ownership(is_socket: bool, owner_uid: u32, our_uid: u32) -> SocketOwnership {
    if is_socket && owner_uid == our_uid {
        SocketOwnership::Ours
    } else {
        SocketOwnership::Other
    }
}

/// Polls off the GTK thread until mpv binds `socket`, then restricts it to
/// 0600 if it is a socket we own (never deletes a path we don't own).
#[cfg(unix)]
fn secure_ipc_socket(socket: String) {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    if socket.is_empty() || socket.starts_with('@') {
        return;
    }
    std::thread::spawn(move || {
        let path = std::path::Path::new(&socket);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let meta = loop {
            match std::fs::symlink_metadata(path) {
                Ok(meta) => break meta,
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(e) => {
                    tracing::debug!("SVP socket {socket} did not appear: {e}");
                    return;
                }
            }
        };
        // SAFETY: geteuid has no preconditions and always succeeds.
        let our_uid = unsafe { libc::geteuid() };
        match check_socket_ownership(meta.file_type().is_socket(), meta.uid(), our_uid) {
            SocketOwnership::Ours => {
                if let Err(e) =
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                {
                    tracing::warn!("could not chmod 0600 SVP socket {socket}: {e}");
                }
            }
            SocketOwnership::Other => {
                tracing::warn!(
                    "SVP socket path is owned by someone else; SVP won't work ({socket})"
                );
            }
        }
    });
}

/// Shuts down every socket in this process whose local address is
/// `path`: the IPC connections mpv accepted on it. mpv's client thread
/// then sees EOF and drops the client. Returns how many were shut down.
/// `/dev/fd` lists this process's descriptors on Linux and macOS alike.
#[cfg(unix)]
fn disconnect_ipc_clients(path: &str) -> usize {
    let Ok(fds) = std::fs::read_dir("/dev/fd") else {
        return 0;
    };
    fds.filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<libc::c_int>().ok())
        .filter(|&fd| unix_socket_path(fd).as_deref() == Some(path))
        // SAFETY: shutdown on a socket fd we own; mpv's thread still owns
        // closing it, which shutdown doesn't do.
        .filter(|&fd| unsafe { libc::shutdown(fd, libc::SHUT_RDWR) } == 0)
        .count()
}

/// The local path of a Unix socket fd, if it is one.
#[cfg(unix)]
fn unix_socket_path(fd: libc::c_int) -> Option<String> {
    // SAFETY: zeroed sockaddr_un is valid; getsockname writes at most `len` bytes.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    let status = unsafe { libc::getsockname(fd, (&raw mut addr).cast(), &mut len) };
    if status != 0 || addr.sun_family != libc::AF_UNIX as libc::sa_family_t {
        return None;
    }
    let bytes: Vec<u8> = addr
        .sun_path
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8(bytes).ok()
}

/// Per-file `loadfile` options. Values use mpv's `%len%` quoting, since
/// URLs can contain the `,` and `=` that separate options.
fn file_options(start_seconds: f64, audio_file: Option<&str>) -> String {
    let mut options = vec![format!("start={start_seconds:.3}")];
    // %len% quoting: these URLs have commas of their own.
    if let Some(file) = audio_file {
        options.push(format!("audio-files-append=%{}%{file}", file.len()));
    }
    options.join(",")
}

fn track_kind(kind: &str) -> Option<TrackKind> {
    match kind {
        "audio" => Some(TrackKind::Audio),
        "sub" => Some(TrackKind::Subtitle),
        "video" => Some(TrackKind::Video),
        _ => None,
    }
}

fn spawn_event_thread(mpv: &'static Mpv) {
    std::thread::spawn(move || {
        loop {
            let event = match mpv.wait_event(-1.0) {
                Some(Ok(Event::Shutdown)) => break,
                Some(Ok(Event::FileLoaded)) => {
                    add_pending_subtitles(mpv);
                    Some(PlayerEvent::FileLoaded)
                }
                Some(Ok(Event::LogMessage {
                    prefix,
                    level,
                    text,
                    ..
                })) => {
                    log_mpv(prefix, level, text);
                    None
                }
                Some(Ok(Event::EndFile(reason))) => {
                    tracing::info!("playback ended (reason {reason})");
                    if reason == END_FILE_REASON_ERROR {
                        crate::smoke::failed("mpv reported an error");
                    }
                    Some(PlayerEvent::Finished(reason))
                }
                Some(Ok(Event::PropertyChange { name, change, .. })) => {
                    property_event(name, &change)
                }
                Some(Err(e)) => {
                    tracing::warn!("mpv event error: {e:?}");
                    // A failed load arrives here, not as an end-file event.
                    crate::smoke::failed(&format!("{e:?}"));
                    None
                }
                _ => None,
            };
            match &event {
                Some(PlayerEvent::FileLoaded) => {
                    diag::set_loaded(true);
                    diag::log_config(mpv, "playback start");
                }
                Some(PlayerEvent::Finished(_)) => diag::set_loaded(false),
                Some(PlayerEvent::Pause(paused)) => {
                    diag::set_paused(*paused);
                }
                _ => {}
            }
            if let (Some(event), Some(handler)) = (event, EVENT_HANDLER.get()) {
                handler(event);
            }
        }
    });
}

fn log_mpv(prefix: &str, level: &str, text: &str) {
    // mpv logs the stream URL, which carries the access token.
    let text = crate::logging::redact(text.trim_end());
    match level {
        "fatal" | "error" => tracing::error!(target: "mpv", "[{prefix}] {text}"),
        "warn" => tracing::warn!(target: "mpv", "[{prefix}] {text}"),
        "info" => tracing::info!(target: "mpv", "[{prefix}] {text}"),
        _ => tracing::debug!(target: "mpv", "[{prefix}] {text}"),
    }
}

fn property_event(name: &str, change: &PropertyData) -> Option<PlayerEvent> {
    match (name, change) {
        ("pause", PropertyData::Flag(paused)) => Some(PlayerEvent::Pause(*paused)),
        ("duration", PropertyData::Double(duration)) => Some(PlayerEvent::Duration(*duration)),
        ("track-list" | "aid" | "sid", _) => Some(PlayerEvent::Tracks),
        ("volume" | "mute", _) => Some(PlayerEvent::Volume),
        ("playlist-pos", PropertyData::Int64(pos)) => Some(PlayerEvent::PlaylistPos(*pos)),
        (name, _) if GEOMETRY_PROPERTIES.contains(&name) => Some(PlayerEvent::Geometry),
        _ => None,
    }
}

/// `video-zoom` (log2 scale, mpv's convention) that fits the original
/// `source`-aspect picture inside the `output` frame to `window`, instead of
/// fitting the whole output frame. 0 when no padding was added.
fn padding_zoom(source: (f64, f64), output: (f64, f64), window: (f64, f64)) -> f64 {
    let (src_w, src_h) = source;
    let (out_w, out_h) = output;
    let (win_w, win_h) = window;
    let src_aspect = src_w / src_h;
    // The original picture's extent within the (possibly padded) output frame.
    let (core_w, core_h) = if out_w / out_h > src_aspect {
        (out_h * src_aspect, out_h)
    } else {
        (out_w, out_w / src_aspect)
    };
    let fit_output = (win_w / out_w).min(win_h / out_h);
    let fit_core = (win_w / core_w).min(win_h / core_h);
    (fit_core / fit_output).log2().max(0.0)
}

#[cfg(test)]
mod tests {
    use super::{PlayerEvent, SubtitleFile, file_options, padding_zoom, property_event};
    use libmpv2::events::PropertyData;

    #[test]
    #[cfg(unix)]
    fn finds_and_disconnects_unix_sockets_by_path() {
        use std::os::unix::net::{UnixListener, UnixStream};
        let path = std::env::temp_dir().join(format!("embyclientplus-ipc-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let client = UnixStream::connect(&path).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        drop(listener);
        let dropped = super::disconnect_ipc_clients(path.to_str().unwrap());
        assert_eq!(dropped, 1);
        // The far end sees EOF.
        let mut buf = [0u8; 1];
        assert_eq!(std::io::Read::read(&mut &client, &mut buf).unwrap(), 0);
        drop(accepted);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn aspect_modes_round_trip_and_map_to_mpv() {
        use super::Aspect;
        for aspect in Aspect::ALL {
            assert_eq!(Aspect::from_name(aspect.name()), Some(aspect));
        }
        assert_eq!(Aspect::Fill.mpv_properties(), (1.0, true, "no"));
        assert_eq!(Aspect::Stretch.mpv_properties(), (0.0, false, "no"));
        assert_eq!(Aspect::Force21x9.mpv_properties().2, "2.39:1");
        assert_eq!(Aspect::from_name("nonsense"), None);
    }

    #[test]
    fn file_options_quote_urls() {
        assert_eq!(file_options(12.5, None), "start=12.500");
        assert_eq!(
            file_options(0.0, Some("http://a/b,c")),
            "start=0.000,audio-files-append=%12%http://a/b,c"
        );
    }

    #[test]
    fn sub_add_args_carry_title_and_language() {
        let url = "http://s/a.srt?x=1,2".to_string();
        let mut file = SubtitleFile::plain(url.clone());
        assert_eq!(file.sub_add_args(), [url.as_str(), "select"]);
        file.select = false;
        assert_eq!(file.sub_add_args(), [url.as_str(), "auto"]);
        file.lang = Some("tha".into());
        assert_eq!(file.sub_add_args(), [url.as_str(), "auto", "", "tha"]);
        file.title = Some("Thai (SUBRIP)".into());
        assert_eq!(
            file.sub_add_args(),
            [url.as_str(), "auto", "Thai (SUBRIP)", "tha"]
        );
        file.lang = None;
        assert_eq!(file.sub_add_args(), [url.as_str(), "auto", "Thai (SUBRIP)"]);
    }

    #[test]
    fn language_is_read_from_local_subtitle_names() {
        let lang = |p: &str| SubtitleFile::beside_video(p).lang;
        assert_eq!(lang("/m/Movie.eng.srt").as_deref(), Some("eng"));
        assert_eq!(lang("/m/Movie.EN.ass").as_deref(), Some("en"));
        assert_eq!(lang("/m/Movie.srt"), None);
        assert_eq!(lang("/m/Movie.2024.srt"), None);
        assert_eq!(lang("/m/Movie.Final.srt"), None);
    }

    #[test]
    fn property_changes_map_to_events() {
        assert_eq!(
            property_event("pause", &PropertyData::Flag(true)),
            Some(PlayerEvent::Pause(true))
        );
        assert_eq!(
            property_event("sid", &PropertyData::Str("2")),
            Some(PlayerEvent::Tracks)
        );
        assert_eq!(
            property_event("video-out-params/dw", &PropertyData::Int64(2576)),
            Some(PlayerEvent::Geometry)
        );
        assert_eq!(property_event("time-pos", &PropertyData::Double(1.0)), None);
    }

    fn scale(zoom: f64) -> f64 {
        zoom.exp2()
    }

    #[test]
    fn no_padding_means_no_zoom() {
        assert_eq!(
            padding_zoom((1920., 1080.), (1920., 1080.), (1280., 720.)),
            0.0
        );
        // Real scope film in a 16:9 window keeps its normal letterbox.
        assert_eq!(
            padding_zoom((1920., 804.), (1920., 804.), (1280., 720.)),
            0.0
        );
    }

    #[test]
    fn svp_side_padding_fills_window_height_again() {
        // 16:9 source padded to 2.389:1 by SVP, shown in a 16:9 window: the
        // original picture should fill the window exactly.
        let out_w = 1080. * 2.389;
        let zoom = padding_zoom((1920., 1080.), (out_w, 1080.), (1280., 720.));
        assert!((scale(zoom) - 2.389 / (16. / 9.)).abs() < 1e-9);
    }

    #[cfg(unix)]
    #[test]
    fn socket_ownership_requires_socket_and_our_uid() {
        use super::{SocketOwnership, check_socket_ownership};
        assert_eq!(
            check_socket_ownership(true, 1000, 1000),
            SocketOwnership::Ours
        );
        assert_eq!(
            check_socket_ownership(true, 1001, 1000),
            SocketOwnership::Other
        );
        assert_eq!(
            check_socket_ownership(false, 1000, 1000),
            SocketOwnership::Other
        );
    }

    #[test]
    fn ultrawide_window_shows_the_full_glow() {
        // Window already at the padded aspect: nothing to crop.
        let out_w = 1080. * 2.389;
        let zoom = padding_zoom((1920., 1080.), (out_w, 1080.), (2389., 1000.));
        assert!(zoom.abs() < 1e-9);
    }
}
