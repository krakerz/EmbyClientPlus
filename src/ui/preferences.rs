//! Preferences: global defaults for playback, plus housekeeping. Each
//! change is written to config.toml right away.

use adw::prelude::*;
use gtk::{gio, glib};

#[cfg(not(target_os = "macos"))]
use crate::config::VapourSynthSource;
use crate::config::{
    DEFAULT_SVP_SOCKET, DownloadQuality, EpisodeArt, FrameGenBackend, FullscreenMode, Settings,
    Theme, TrailerQuality, VideoQuality,
};
use crate::controller::{self, Action, Context};
use crate::db::Db;
use crate::playback::tracks::normalize_language;
use crate::playback::{QUALITIES, Quality};

/// Languages offered in the pickers (ISO 639-2, display name).
pub(super) const LANGUAGES: [(&str, &str); 16] = [
    ("eng", "English"),
    ("jpn", "Japanese"),
    ("zho", "Chinese"),
    ("kor", "Korean"),
    ("ind", "Indonesian"),
    ("msa", "Malay"),
    ("tha", "Thai"),
    ("vie", "Vietnamese"),
    ("spa", "Spanish"),
    ("por", "Portuguese"),
    ("fra", "French"),
    ("deu", "German"),
    ("ita", "Italian"),
    ("rus", "Russian"),
    ("ara", "Arabic"),
    ("nld", "Dutch"),
];

pub fn show(parent: &impl IsA<gtk::Widget>) {
    show_with(parent, true);
}

/// For the standalone player: no server, so none of its settings.
pub fn show_player_only(parent: &impl IsA<gtk::Widget>) {
    show_with(parent, false);
}

/// `server`: settings for an Emby server (streaming quality, Home) apply.
fn show_with(parent: &impl IsA<gtk::Widget>, server: bool) {
    let settings = Settings::load().unwrap_or_default();
    // A plain dialog rather than AdwPreferencesDialog, whose header has no
    // room for the Quit button (standalone player).
    let toasts = adw::ToastOverlay::new();
    let page = adw::PreferencesPage::builder()
        .title("General")
        .icon_name(crate::ui::icons::SETTINGS)
        .build();

    // Playback.
    let playback = adw::PreferencesGroup::builder()
        .title("Playback")
        .description(
            "Defaults for new playback; the player's menus change them per title or session.",
        )
        .build();
    add_display_rate_rows(&playback, &settings);

    let labels: Vec<String> = QUALITIES.iter().map(|q| q.label()).collect();
    let quality = adw::ComboRow::builder()
        .title("Default quality")
        .subtitle("Anything below Original asks the server to transcode")
        .model(&gtk::StringList::new(
            &labels.iter().map(String::as_str).collect::<Vec<_>>(),
        ))
        .build();
    let current = Quality::from_kbps(settings.playback.bitrate_cap_kbps());
    quality.set_selected(QUALITIES.iter().position(|q| *q == current).unwrap_or(0) as u32);
    quality.connect_selected_notify(|row| {
        if let Some(chosen) = QUALITIES.get(row.selected() as usize) {
            let kbps = chosen.kbps();
            save(|s| s.playback.set_bitrate_cap_kbps(kbps));
        }
    });
    let download_quality = adw::SwitchRow::builder()
        .title("Quality menu for downloads")
        .subtitle("Picking a quality streams the title from the server instead; Original goes back to the download")
        .active(settings.playback.download_quality_streams)
        .build();
    download_quality.connect_active_notify(|row| {
        let on = row.is_active();
        save(|s| s.playback.download_quality_streams = on);
    });
    if server {
        playback.add(&quality);
        playback.add(&download_quality);
    }
    let mpv_conf = adw::SwitchRow::builder()
        .title("Use my mpv.conf")
        .subtitle("Loads ~/.config/mpv/mpv.conf (shaders, scalers, …) on the next start; the app's socket, output and decoding options still win")
        .active(settings.playback.use_mpv_conf)
        .build();
    mpv_conf.connect_active_notify(|row| {
        let on = row.is_active();
        save(|s| s.playback.use_mpv_conf = on);
    });
    playback.add(&mpv_conf);

    let trailer_labels: Vec<&str> = TrailerQuality::ALL.iter().map(|q| q.label()).collect();
    let trailer_quality = adw::ComboRow::builder()
        .title("Trailer quality")
        .subtitle("For web trailers (YouTube); needs yt-dlp")
        .model(&gtk::StringList::new(&trailer_labels))
        .build();
    trailer_quality.set_selected(
        TrailerQuality::ALL
            .iter()
            .position(|q| *q == settings.playback.trailer_quality)
            .unwrap_or(0) as u32,
    );
    trailer_quality.connect_selected_notify(|row| {
        if let Some(&chosen) = TrailerQuality::ALL.get(row.selected() as usize) {
            save(|s| s.playback.trailer_quality = chosen);
        }
    });
    playback.add(&trailer_quality);
    let trailer_captions = adw::SwitchRow::builder()
        .title("Trailer captions")
        .subtitle("Shows web trailers' captions in your subtitle language, when they have them")
        .active(settings.playback.trailer_captions)
        .build();
    trailer_captions.connect_active_notify(|row| {
        let on = row.is_active();
        save(|s| s.playback.trailer_captions = on);
    });
    playback.add(&trailer_captions);
    let keep_screen_on = adw::SwitchRow::builder()
        .title("Keep the screen on")
        .subtitle("While a video plays; music and paused videos let it sleep as usual")
        .active(settings.playback.keep_screen_on)
        .build();
    keep_screen_on.connect_active_notify(|row| {
        let on = row.is_active();
        save(|s| s.playback.keep_screen_on = on);
    });
    playback.add(&keep_screen_on);
    #[cfg(target_os = "linux")]
    playback.add(&do_not_disturb_row(&settings));
    let hide_paused = adw::SwitchRow::builder()
        .title("Hide player controls when paused")
        .subtitle("Otherwise they stay on screen while paused")
        .active(settings.playback.hide_osd_when_paused)
        .build();
    hide_paused.connect_active_notify(|row| {
        let on = row.is_active();
        save(|s| s.playback.hide_osd_when_paused = on);
    });
    playback.add(&hide_paused);
    let player_hints = adw::SwitchRow::builder()
        .title("Show input hints in player")
        .subtitle("Key or controller glyphs on player controls")
        .active(settings.playback.show_player_hints)
        .build();
    player_hints.connect_active_notify(|row| {
        let on = row.is_active();
        save(|s| s.playback.show_player_hints = on);
    });
    playback.add(&player_hints);
    let volume = adw::SpinRow::with_range(0.0, 130.0, 5.0);
    volume.set_title("Default volume");
    volume.set_subtitle(
        "For titles without their own; each title remembers its own, up to 130% (boost)",
    );
    volume.set_value(settings.playback.default_volume);
    volume.connect_value_notify(|row| {
        let value = row.value();
        save(|s| s.playback.default_volume = value);
    });
    playback.add(&volume);
    let up_next_seconds = adw::SpinRow::with_range(3.0, 60.0, 1.0);
    up_next_seconds.set_title("Up Next countdown");
    up_next_seconds.set_subtitle(
        "Seconds before an episode's very end that the next one is shown; it plays when this one ends",
    );
    up_next_seconds.set_value(f64::from(settings.playback.up_next_seconds));
    up_next_seconds.connect_value_notify(|row| {
        let value = row.value() as u32;
        save(|s| s.playback.up_next_seconds = value);
    });
    playback.add(&up_next_seconds);
    let up_next_opacity = adw::SpinRow::with_range(20.0, 100.0, 5.0);
    up_next_opacity.set_title("Up Next opacity");
    up_next_opacity.set_subtitle("In percent; lower lets more of the video show through");
    up_next_opacity.set_value((settings.playback.up_next_opacity * 100.0).round());
    up_next_opacity.connect_value_notify(|row| {
        let value = row.value() / 100.0;
        save(|s| s.playback.up_next_opacity = value);
    });
    playback.add(&up_next_opacity);
    page.add(&playback);
    page.add(&downloads_group(parent.upcast_ref(), &toasts));

    // Display.
    let display = adw::PreferencesGroup::builder()
        .title("Display")
        .description("Applies the next time the app starts")
        .build();
    let width = adw::SpinRow::with_range(640.0, 7680.0, 2.0);
    width.set_title("Window width");
    width.set_value(f64::from(settings.window.width));
    width.connect_value_notify(|row| {
        let value = row.value() as i32;
        save(|s| s.window.width = value);
    });
    let height = adw::SpinRow::with_range(400.0, 4320.0, 2.0);
    height.set_title("Window height");
    height.set_value(f64::from(settings.window.height));
    height.connect_value_notify(|row| {
        let value = row.value() as i32;
        save(|s| s.window.height = value);
    });
    let fullscreen = adw::ComboRow::builder()
        .title("Fullscreen")
        .subtitle("Keeps the whole app fullscreen, the player included")
        .model(&gtk::StringList::new(&[
            "Gamescope only",
            "Always",
            "Never",
        ]))
        .selected(match settings.window.fullscreen {
            FullscreenMode::GamescopeOnly => 0,
            FullscreenMode::Always => 1,
            FullscreenMode::Never => 2,
        })
        .build();
    fullscreen.connect_selected_notify(|row| {
        let mode = match row.selected() {
            1 => FullscreenMode::Always,
            2 => FullscreenMode::Never,
            _ => FullscreenMode::GamescopeOnly,
        };
        save(|s| s.window.fullscreen = mode);
        if let Some(window) = row.root().and_downcast::<gtk::Window>() {
            window.set_fullscreened(super::window::fullscreen_locked());
        }
    });
    let theme = adw::ComboRow::builder()
        .title("Theme")
        .model(&gtk::StringList::new(&["Follow system", "Light", "Dark"]))
        .selected(match settings.window.theme {
            Theme::System => 0,
            Theme::Light => 1,
            Theme::Dark => 2,
        })
        .build();
    theme.connect_selected_notify(|row| {
        let theme = match row.selected() {
            0 => Theme::System,
            1 => Theme::Light,
            _ => Theme::Dark,
        };
        super::window::apply_theme(theme);
        save(|s| s.window.theme = theme);
    });
    display.add(&theme);
    display.add(&width);
    display.add(&height);
    display.add(&fullscreen);
    page.add(&display);

    // Home.
    let home = adw::PreferencesGroup::builder().title("Home").build();
    let art = adw::ComboRow::builder()
        .title("Continue Watching artwork")
        .subtitle("Series art avoids spoilers from episode stills")
        .model(&gtk::StringList::new(&["Episode still", "Series art"]))
        .selected(match settings.home.episode_art {
            EpisodeArt::Episode => 0,
            EpisodeArt::Series => 1,
        })
        .build();
    art.connect_selected_notify(|row| {
        let art = if row.selected() == 1 {
            EpisodeArt::Series
        } else {
            EpisodeArt::Episode
        };
        save(|s| s.home.episode_art = art);
    });
    home.add(&art);
    let more_libraries = adw::SwitchRow::builder()
        .title("Show \"More Libraries\"")
        .subtitle("A card at the end of the Libraries row for libraries hidden from Home")
        .active(settings.home.show_more_libraries)
        .build();
    more_libraries.connect_active_notify(|row| {
        let show = row.is_active();
        save(|s| s.home.show_more_libraries = show);
    });
    home.add(&more_libraries);
    let in_progress = adw::SwitchRow::builder()
        .title("\"In Progress\" filter for TV")
        .subtitle("Lists the series you've started; with a long watch history it can take a moment")
        .active(settings.home.series_in_progress)
        .build();
    in_progress.connect_active_notify(|row| {
        let on = row.is_active();
        save(|s| s.home.series_in_progress = on);
    });
    home.add(&in_progress);
    if server {
        page.add(&home);
    }

    // Languages and the rest of the account-style choices: signed in,
    // they're the Emby account's (Profile), so only player-only mode
    // keeps its own here.
    if !server {
        page.add(&local_playback_group(&settings));
    }

    // Remembered choices.
    let remembered = adw::PreferencesGroup::builder()
        .title("Remembered Choices")
        .build();
    let forget = adw::ActionRow::builder()
        .title("Per-title choices")
        .subtitle("Audio, subtitle and SVP picks remembered for each series or movie")
        .build();
    let forget_button = gtk::Button::builder()
        .label("Forget All")
        .valign(gtk::Align::Center)
        .css_classes(["destructive-action"])
        .build();
    forget_button.connect_clicked(glib::clone!(
        #[weak]
        toasts,
        move |_| {
            let message = match Db::open_default().and_then(|db| db.clear_overrides()) {
                Ok(0) => "Nothing was remembered".to_string(),
                Ok(1) => "Forgot 1 title's choices".to_string(),
                Ok(n) => format!("Forgot {n} titles' choices"),
                Err(e) => {
                    tracing::warn!("{e:#}");
                    format!("Couldn't clear them: {e}")
                }
            };
            toasts.add_toast(crate::ui::make_toast(&message));
        }
    ));
    forget.add_suffix(&forget_button);
    remembered.add(&forget);
    page.add(&remembered);
    if server {
        page.add(&library_languages_group());
    }

    if server {
        let parent = parent.as_ref().clone();
        let group = adw::PreferencesGroup::builder().title("Server").build();
        let browser = adw::SwitchRow::builder()
            .title("Appear as a web browser")
            .subtitle(
                "On: the server lists this app as a browser session. Off: as Emby Client+ \
                 on this computer, under its name.",
            )
            .active(settings.server.appear_as_browser())
            .build();
        browser.connect_active_notify(move |row| {
            let on = row.is_active();
            crate::emby::set_appear_as_browser(on);
            save(|s| s.server.appear_as_browser = Some(on));
            ask_sign_out(row, &parent);
        });
        group.add(&browser);
        page.add(&group);
    }

    if server {
        page.add(&storage_group(&toasts));
    }

    // Diagnostics.
    let diagnostics = adw::PreferencesGroup::builder()
        .title("Diagnostics")
        .build();
    if let Some(logs) = crate::logging::log_dir() {
        let row = adw::ActionRow::builder()
            .title("Logs")
            .subtitle(logs.display().to_string())
            .subtitle_selectable(true)
            .use_markup(false)
            .build();
        let open = gtk::Button::builder()
            .label("Open Folder")
            .valign(gtk::Align::Center)
            .build();
        open.connect_clicked(move |_| {
            let uri = gio::File::for_path(&logs).uri();
            if let Err(e) =
                gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>)
            {
                tracing::warn!("could not open {uri}: {e}");
            }
        });
        row.add_suffix(&open);
        diagnostics.add(&row);
    }
    page.add(&diagnostics);
    page.add(&super::updates::preferences_group(&toasts));

    let stack = adw::ViewStack::new();
    stack.add_titled_with_icon(
        &page,
        Some("general"),
        "General",
        crate::ui::icons::SETTINGS,
    );
    stack.add_titled_with_icon(
        &video_page(&settings),
        Some("video"),
        "Video",
        crate::ui::icons::PICTURE,
    );
    stack.add_titled_with_icon(
        &svp_page(parent.upcast_ref(), &settings, &toasts),
        Some("svp"),
        "SVP",
        crate::ui::icons::SVP,
    );
    if server {
        stack.add_titled_with_icon(
            &super::tracking_prefs::page(parent.upcast_ref()),
            Some("tracking"),
            "Tracking",
            crate::ui::icons::WATCHED,
        );
    }
    stack.add_titled_with_icon(
        &controller_page(),
        Some("controller"),
        "Controller",
        crate::ui::icons::CONTROLLER,
    );
    stack.add_titled_with_icon(
        &keyboard_page(),
        Some("keyboard"),
        "Keyboard",
        crate::ui::icons::KEYBOARD,
    );
    let switcher = adw::ViewSwitcher::builder()
        .stack(&stack)
        .policy(adw::ViewSwitcherPolicy::Wide)
        .build();
    let header = adw::HeaderBar::builder().title_widget(&switcher).build();
    // Quitting from here is easier with a controller than Steam's menu.
    let quit = gtk::Button::builder()
        .label("Quit")
        .tooltip_text(format!("Quit {}", crate::APP_NAME))
        .css_classes(["destructive-action"])
        .build();
    let window = parent.as_ref().root().and_downcast::<gtk::Window>();
    quit.connect_clicked(move |_| {
        // Closing the window runs the usual shutdown: playback is reported
        // stopped and the SVP Manager we started is stopped.
        if let Some(window) = &window {
            super::window::shut_down(window);
        }
    });
    // The Emby app has Quit in Home's menu; the standalone player has none.
    if !server {
        header.pack_end(&quit);
    }
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&stack));
    toasts.set_child(Some(&toolbar));
    let dialog = adw::Dialog::builder()
        .title("Preferences")
        .content_width(dialog_width(&switcher))
        .content_height(820)
        .child(&toasts)
        .build();
    // Home rebuilds if its card was switched on or off.
    let parent_widget = parent.as_ref().clone();
    let shown = settings.home.show_more_libraries;
    dialog.connect_closed(move |_| {
        let now = Settings::load()
            .unwrap_or_default()
            .home
            .show_more_libraries;
        if now != shown {
            refresh_home(&parent_widget);
        }
    });
    dialog.present(Some(parent));
}

/// Runs Home's `home.refresh`. Its actions sit on the Home page, out of
/// reach when the dialog was opened over another page (Start, Ctrl+, a
/// header button): then Home is looked up in the window.
fn refresh_home(parent: &gtk::Widget) {
    if parent.activate_action("home.refresh", None).is_ok() {
        return;
    }
    if let Some(home) = parent.root().and_then(|root| find_home(root.upcast_ref())) {
        let _ = home.activate_action("home.refresh", None);
    }
}

/// The page tagged "home" in the first navigation view inside `widget`
/// that has one.
fn find_home(widget: &gtk::Widget) -> Option<adw::NavigationPage> {
    if let Some(home) = widget
        .downcast_ref::<adw::NavigationView>()
        .and_then(|nav| nav.find_page("home"))
    {
        return Some(home);
    }
    let mut child = widget.first_child();
    while let Some(current) = child {
        if let Some(home) = find_home(&current) {
            return Some(home);
        }
        child = current.next_sibling();
    }
    None
}

/// Wide enough for every tab label in full, plus room on each side of the
/// switcher for the header's buttons (Close, Quit); a smaller window still
/// shrinks the dialog.
fn dialog_width(switcher: &adw::ViewSwitcher) -> i32 {
    const MIN: i32 = 780;
    const SIDES: i32 = 2 * 56;
    let (_, natural, _, _) = switcher.measure(gtk::Orientation::Horizontal, -1);
    (natural + SIDES).max(MIN)
}

/// "5.2 MB", or "Empty" for nothing.
fn cache_size_label(bytes: u64) -> String {
    if bytes == 0 {
        "Empty".to_string()
    } else {
        glib::format_size(bytes).to_string()
    }
}

/// Choices for the on-disk image cache's maximum size, in MiB, and their labels.
const DISK_CACHE_SIZES_MB: [u32; 6] = [256, 512, 1024, 2048, 5120, 10240];
const DISK_CACHE_LABELS: [&str; 6] = ["256 MB", "512 MB", "1 GB", "2 GB", "5 GB", "10 GB"];
/// Choices for the in-memory image cache's budget, in MiB, and their labels.
const MEMORY_CACHE_SIZES_MB: [u32; 5] = [128, 256, 512, 1024, 2048];
const MEMORY_CACHE_LABELS: [&str; 5] = ["128 MB", "256 MB", "512 MB", "1 GB", "2 GB"];
/// JPEG qualities for artwork (0: whatever the server uses), and their labels.
const IMAGE_QUALITIES: [u32; 6] = [0, 60, 70, 80, 90, 100];
const IMAGE_QUALITY_LABELS: [&str; 6] = [
    "Follow server",
    "60 (smallest)",
    "70",
    "80",
    "90 (default)",
    "100 (best)",
];

/// Size in MiB for a combo row position (out of range: the largest).
fn cache_size_mb(options: &[u32], index: u32) -> u32 {
    options[(index as usize).min(options.len() - 1)]
}

/// Combo row position for a stored size: the exact option, else the
/// smallest one above it, else the last (hand-edited values stay safe).
fn cache_size_index(options: &[u32], mb: u32) -> u32 {
    options
        .iter()
        .position(|&option| option >= mb)
        .unwrap_or(options.len() - 1) as u32
}

fn cache_size_row(title: &str, subtitle: &str, labels: &[&str], selected: u32) -> adw::ComboRow {
    adw::ComboRow::builder()
        .title(title)
        .subtitle(subtitle)
        .model(&gtk::StringList::new(labels))
        .selected(selected)
        .build()
}

/// The image caches' limits, the disk cache's size and a Clear button.
fn storage_group(toasts: &adw::ToastOverlay) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title("Storage").build();
    let storage = Settings::load().unwrap_or_default().storage;
    let memory_size = cache_size_row(
        "Image memory cache",
        "Artwork kept in RAM so pages scroll without reloading it",
        &MEMORY_CACHE_LABELS,
        cache_size_index(&MEMORY_CACHE_SIZES_MB, storage.image_memory_mb),
    );
    memory_size.connect_selected_notify(|combo| {
        let mb = cache_size_mb(&MEMORY_CACHE_SIZES_MB, combo.selected());
        save(|s| s.storage.image_memory_mb = mb);
        super::images::set_memory_budget(mb);
    });
    group.add(&memory_size);
    let quality = cache_size_row(
        "Artwork quality",
        "Higher is sharper but downloads more; artwork reloads at the new quality",
        &IMAGE_QUALITY_LABELS,
        cache_size_index(&IMAGE_QUALITIES, storage.image_quality),
    );
    quality.connect_selected_notify(|combo| {
        let value = cache_size_mb(&IMAGE_QUALITIES, combo.selected());
        save(|s| s.storage.image_quality = value);
        crate::emby::browse::set_image_quality(value);
        // Old-quality textures would only linger until evicted.
        super::images::clear_cache();
    });
    group.add(&quality);
    let max_size = cache_size_row(
        "Maximum image cache size",
        "The oldest images on disk are removed past this size",
        &DISK_CACHE_LABELS,
        cache_size_index(&DISK_CACHE_SIZES_MB, storage.image_cache_mb),
    );
    group.add(&max_size);
    let row = adw::ActionRow::builder()
        .title("Image cache")
        .subtitle("Calculating…")
        .build();
    let clear = gtk::Button::builder()
        .label("Clear")
        .valign(gtk::Align::Center)
        .css_classes(["destructive-action"])
        .build();
    row.add_suffix(&clear);
    group.add(&row);
    glib::spawn_future_local(glib::clone!(
        #[weak]
        row,
        async move {
            let size = super::images::disk_cache_size().await;
            row.set_subtitle(&cache_size_label(size));
        }
    ));
    max_size.connect_selected_notify(glib::clone!(
        #[weak]
        row,
        move |combo| {
            let mb = cache_size_mb(&DISK_CACHE_SIZES_MB, combo.selected());
            save(|s| s.storage.image_cache_mb = mb);
            // A smaller cap frees the space right away.
            glib::spawn_future_local(glib::clone!(
                #[weak]
                row,
                async move {
                    let size = super::images::prune_disk_cache_now().await;
                    row.set_subtitle(&cache_size_label(size));
                }
            ));
        }
    ));
    clear.connect_clicked(glib::clone!(
        #[weak]
        toasts,
        #[weak]
        row,
        move |_| {
            super::images::clear_all_caches();
            row.set_subtitle(&cache_size_label(0));
            toasts.add_toast(crate::ui::make_toast("Image cache cleared"));
        }
    ));
    group
}

/// Where downloads are saved: typed (works in Game Mode, where file
/// choosers don't show) or picked with Choose… on the desktop.
/// A typed download folder: a leading `~` becomes the home folder; `None`
/// when what's left isn't an absolute path (a relative one would depend on
/// wherever the app was started from).
fn expand_folder(text: &str, home: Option<&std::path::Path>) -> Option<String> {
    let path = match text.strip_prefix('~') {
        Some("") => home?.to_path_buf(),
        Some(rest) if rest.starts_with(['/', '\\']) => {
            home?.join(rest.trim_start_matches(['/', '\\']))
        }
        _ => std::path::PathBuf::from(text),
    };
    path.is_absolute()
        .then(|| path.to_string_lossy().into_owned())
}

fn downloads_group(parent: &gtk::Widget, toasts: &adw::ToastOverlay) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title("Downloads")
        .description(
            "Titles downloaded for offline playback (Download in a movie's or episode's menu)",
        )
        .build();
    let resume = adw::SwitchRow::builder()
        .title("Resume downloads at start")
        .subtitle("Downloads left unfinished when the app closed carry on; off, they wait on the Downloads page")
        .active(
            Settings::load()
                .unwrap_or_default()
                .downloads
                .resume_at_start,
        )
        .build();
    resume.connect_active_notify(|row| {
        let on = row.is_active();
        save(|s| s.downloads.resume_at_start = on);
    });
    group.add(&resume);
    let quality = choice_row(
        "Quality",
        &DownloadQuality::ALL.map(DownloadQuality::label),
        DownloadQuality::ALL
            .iter()
            .position(|q| *q == Settings::load().unwrap_or_default().downloads.quality)
            .unwrap_or(0),
    );
    // Short on purpose: a long subtitle squeezes the value to "Ori…".
    quality.set_subtitle("Lower qualities are converted by the server");
    quality.connect_selected_notify(|row| {
        if let Some(quality) = DownloadQuality::ALL.get(row.selected() as usize).copied() {
            save(|s| s.downloads.quality = quality);
        }
    });
    group.add(&quality);
    let folder = adw::EntryRow::builder()
        .title("Download folder")
        .text(crate::downloads::folder().to_string_lossy())
        .show_apply_button(true)
        .build();
    folder.connect_apply(glib::clone!(
        #[weak]
        toasts,
        move |row| {
            let text = row.text().trim().to_string();
            // Empty goes back to the default.
            let chosen = if text.is_empty() {
                Some(None)
            } else {
                let home = directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf());
                expand_folder(&text, home.as_deref()).map(Some)
            };
            match chosen {
                Some(chosen) => save(|s| s.downloads.folder = chosen),
                None => toasts.add_toast(crate::ui::make_toast(
                    "Use a full path, like /home/you/Videos or ~/Videos",
                )),
            }
            row.set_text(&crate::downloads::folder().to_string_lossy());
        }
    ));
    if !crate::gamescope::detected() {
        let choose = gtk::Button::builder()
            .label("Choose…")
            .valign(gtk::Align::Center)
            .build();
        let window = parent.root().and_downcast::<gtk::Window>();
        choose.connect_clicked(glib::clone!(
            #[weak]
            folder,
            move |_| {
                let dialog = gtk::FileDialog::builder()
                    .title("Choose the download folder")
                    .modal(true)
                    .build();
                dialog.set_initial_folder(Some(&gio::File::for_path(crate::downloads::folder())));
                dialog.select_folder(
                    window.as_ref(),
                    None::<&gio::Cancellable>,
                    glib::clone!(
                        #[weak]
                        folder,
                        move |result| {
                            let Some(path) = result.ok().and_then(|f| f.path()) else {
                                return; // cancelled
                            };
                            let value = path.to_string_lossy().into_owned();
                            folder.set_text(&value);
                            save(|s| s.downloads.folder = Some(value));
                        }
                    ),
                );
            }
        ));
        folder.add_suffix(&choose);
    }
    group.add(&folder);
    group
}

/// mpv scalers offered for the Custom quality: (mpv name, label).
const SCALERS: [(&str, &str); 7] = [
    ("bilinear", "Bilinear (cheapest)"),
    ("catmull_rom", "Bicubic (Catmull-Rom)"),
    ("mitchell", "Mitchell (soft)"),
    ("spline36", "Spline36"),
    ("lanczos", "Lanczos"),
    ("ewa_lanczos", "EWA Lanczos"),
    ("ewa_lanczossharp", "EWA Lanczos Sharp (heaviest)"),
];

/// Picture quality (scalers, deinterlacing, decoding) and shaders. Both
/// apply from the next video played.
fn video_page(settings: &Settings) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("Video")
        .icon_name(crate::ui::icons::PICTURE)
        .build();

    let quality_group = adw::PreferencesGroup::builder()
        .title("Picture Quality")
        .description(
            "Applies from the next video. Heavier scalers cost more GPU, more so with SVP (every interpolated frame is scaled).",
        )
        .build();
    let labels: Vec<&str> = VideoQuality::ALL.iter().map(|q| q.label()).collect();
    let quality = adw::ComboRow::builder()
        .title("Quality preset")
        .subtitle("Fast suits the Steam Deck; High quality uses mpv's best scalers and debanding")
        .model(&gtk::StringList::new(&labels))
        .selected(
            VideoQuality::ALL
                .iter()
                .position(|q| *q == settings.video.quality)
                .unwrap_or(0) as u32,
        )
        .build();
    quality_group.add(&quality);

    let scaler_row = |title: &str, subtitle: &str, current: &str| {
        let labels: Vec<&str> = SCALERS.iter().map(|(_, label)| *label).collect();
        adw::ComboRow::builder()
            .title(title)
            .subtitle(subtitle)
            .model(&gtk::StringList::new(&labels))
            .selected(
                SCALERS
                    .iter()
                    .position(|(name, _)| *name == current)
                    .unwrap_or(3) as u32,
            )
            .build()
    };
    let upscaler = scaler_row(
        "Upscaler",
        "When the video is smaller than the screen",
        &settings.video.upscaler,
    );
    let chroma = scaler_row(
        "Chroma scaler",
        "Colour detail; subtle differences",
        &settings.video.chroma_scaler,
    );
    let downscaler = scaler_row(
        "Downscaler",
        "When the video is larger than the screen",
        &settings.video.downscaler,
    );
    let scaler_saved = |field: fn(&mut crate::config::VideoSettings) -> &mut String| {
        move |row: &adw::ComboRow| {
            if let Some((name, _)) = SCALERS.get(row.selected() as usize) {
                save(|s| *field(&mut s.video) = (*name).to_string());
            }
        }
    };
    upscaler.connect_selected_notify(scaler_saved(|v| &mut v.upscaler));
    chroma.connect_selected_notify(scaler_saved(|v| &mut v.chroma_scaler));
    downscaler.connect_selected_notify(scaler_saved(|v| &mut v.downscaler));
    let deband_labels: Vec<&str> = crate::config::DebandLevel::ALL
        .iter()
        .map(|level| level.label())
        .collect();
    let deband = adw::ComboRow::builder()
        .title("Debanding")
        .subtitle("Smooths colour banding in gradients; stronger also softens fine detail")
        .model(&gtk::StringList::new(&deband_labels))
        .selected(
            crate::config::DebandLevel::ALL
                .iter()
                .position(|level| *level == settings.video.deband)
                .unwrap_or(0) as u32,
        )
        .build();
    deband.connect_selected_notify(|row| {
        let level = crate::config::DebandLevel::ALL
            .get(row.selected() as usize)
            .copied()
            .unwrap_or_default();
        save(|s| s.video.deband = level);
    });
    let custom_rows: Vec<gtk::Widget> = vec![
        upscaler.upcast(),
        chroma.upcast(),
        downscaler.upcast(),
        deband.upcast(),
    ];
    for row in &custom_rows {
        row.set_sensitive(settings.video.quality == VideoQuality::Custom);
        quality_group.add(row);
    }
    quality.connect_selected_notify(move |row| {
        let chosen = VideoQuality::ALL
            .get(row.selected() as usize)
            .copied()
            .unwrap_or_default();
        for row in &custom_rows {
            row.set_sensitive(chosen == VideoQuality::Custom);
        }
        save(|s| s.video.quality = chosen);
    });
    let deinterlace = adw::SwitchRow::builder()
        .title("Deinterlace")
        .subtitle("Only for videos marked as interlaced (DVDs, TV recordings)")
        .active(settings.video.deinterlace)
        .build();
    deinterlace.connect_active_notify(|row| {
        let on = row.is_active();
        save(|s| s.video.deinterlace = on);
    });
    quality_group.add(&deinterlace);
    let software = adw::SwitchRow::builder()
        .title("Software decoding")
        .subtitle("Decode on the CPU instead of the GPU; for videos the GPU decodes wrongly")
        .active(settings.video.software_decoding)
        .build();
    software.connect_active_notify(|row| {
        let on = row.is_active();
        save(|s| s.video.software_decoding = on);
    });
    quality_group.add(&software);
    page.add(&quality_group);

    let shader_group = adw::PreferencesGroup::builder()
        .title("Shaders")
        .description(
            "Shown groups get a submenu in the player's Shaders button, where each title keeps its own pick. One preset per group; presets of different groups stack. Upscalers only work when the video is smaller than the screen: use one of Luma upscaler, Anime4K or FSR at a time. All are off unless picked; heavier ones can drop frames, more so with SVP.",
        )
        .build();
    let any_size = adw::SwitchRow::builder()
        .title("Run upscalers at any size")
        .subtitle("Luma upscalers normally run only when the video is enlarged at least 1.3–1.4×. On, they always double the picture first, then it's scaled to the screen: smoother edges (like supersampling) at a GPU cost — not for the Steam Deck. Applies from the next video.")
        .active(settings.video.upscale_any_size)
        .build();
    any_size.connect_active_notify(move |row| {
        let on = row.is_active();
        save(|s| s.video.upscale_any_size = on);
    });
    shader_group.add(&any_size);
    for group in crate::shaders::groups() {
        let shown = adw::SwitchRow::builder()
            .title(&group.name)
            .subtitle(crate::shaders::hint(&group.id).map_or_else(
                || "Show in the player".to_string(),
                |hint| format!("Show in the player · {hint}"),
            ))
            .active(settings.shaders.shown(&group.id))
            .build();
        let mut labels = vec!["Off".to_string()];
        labels.extend(group.presets.iter().map(|p| p.name.clone()));
        let current = settings
            .shaders
            .defaults
            .get(&group.id)
            .and_then(|id| group.presets.iter().position(|p| &p.id == id))
            .map_or(0, |index| index + 1);
        let default = adw::ComboRow::builder()
            .title(format!("{} by default", group.name))
            .subtitle("For titles without their own pick")
            .model(&gtk::StringList::new(
                &labels.iter().map(String::as_str).collect::<Vec<_>>(),
            ))
            .selected(current as u32)
            .sensitive(shown.is_active())
            .build();
        let group_id = group.id.clone();
        shown.connect_active_notify(glib::clone!(
            #[weak]
            default,
            move |row| {
                let on = row.is_active();
                default.set_sensitive(on);
                save(|s| {
                    s.shaders.hidden.retain(|g| g != &group_id);
                    if !on {
                        s.shaders.hidden.push(group_id.clone());
                    }
                });
            }
        ));
        let (group_id, presets) = (group.id.clone(), group.presets.clone());
        default.connect_selected_notify(move |row| {
            let preset = match row.selected() {
                0 => String::new(),
                n => presets
                    .get(n as usize - 1)
                    .map(|p| p.id.clone())
                    .unwrap_or_default(),
            };
            save(|s| {
                s.shaders.defaults.insert(group_id.clone(), preset);
            });
        });
        shader_group.add(&shown);
        shader_group.add(&default);
    }
    if let Some(dir) = crate::shaders::custom_dir() {
        let row = adw::ActionRow::builder()
            .title("Your shaders")
            .subtitle(format!(
                "{}: one folder per group, each .glsl file (or folder of them) a preset. Read when Preferences opens.",
                dir.display()
            ))
            .use_markup(false)
            .build();
        let open = gtk::Button::builder()
            .label("Open Folder")
            .valign(gtk::Align::Center)
            .build();
        open.connect_clicked(move |_| {
            if let Err(e) = std::fs::create_dir_all(&dir) {
                tracing::warn!("could not create {}: {e}", dir.display());
            }
            let uri = gio::File::for_path(&dir).uri();
            if let Err(e) =
                gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>)
            {
                tracing::warn!("could not open {uri}: {e}");
            }
        });
        row.add_suffix(&open);
        shader_group.add(&row);
    }
    page.add(&shader_group);
    page
}

/// SVP: how the app uses SVP Manager, then SVP's own Automatic profile.
fn svp_page(
    parent: &gtk::Widget,
    settings: &Settings,
    toasts: &adw::ToastOverlay,
) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("SVP")
        .icon_name(crate::ui::icons::SVP)
        .build();
    let group = adw::PreferencesGroup::builder()
        .title("SVP Manager")
        .build();
    let svp = adw::SwitchRow::builder()
        .title("Use SVP by default")
        .subtitle("Titles where you toggled SVP in the player keep their own choice")
        .active(settings.frame_gen.default_backend == FrameGenBackend::Svp)
        .build();
    svp.connect_active_notify(|row| {
        let backend = if row.is_active() {
            FrameGenBackend::Svp
        } else {
            FrameGenBackend::Off
        };
        save(|s| s.frame_gen.default_backend = backend);
    });
    group.add(&svp);
    let auto_start = adw::SwitchRow::builder()
        .title("Start SVP Manager automatically")
        .subtitle("When SVP is wanted and SVP Manager isn't running (on by default in Game Mode)")
        .active(settings.frame_gen.auto_start_svp())
        .build();
    auto_start.connect_active_notify(|row| {
        let on = row.is_active();
        save(|s| s.frame_gen.auto_start_svp = Some(on));
    });
    group.add(&auto_start);
    let smooth = adw::SwitchRow::builder()
        .title("Smooth motion without SVP")
        .subtitle("mpv's frame blending, for titles where SVP is switched off")
        .active(settings.frame_gen.smooth_without_svp)
        .build();
    smooth.connect_active_notify(|row| {
        let on = row.is_active();
        save(|s| s.frame_gen.smooth_without_svp = on);
    });
    group.add(&smooth);
    group.add(&svp_folder_row(parent));
    group.add(&svp_socket_row(settings, toasts));
    #[cfg(not(target_os = "macos"))]
    group.add(&vapoursynth_row(settings));
    page.add(&group);
    page.add(&super::svp_settings::group());
    page
}

/// How long "Press a button…" waits before giving up.
const CAPTURE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Controller status and remapping, one row per action.
fn controller_page() -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("Controller")
        .icon_name(crate::ui::icons::CONTROLLER)
        .build();
    let status = adw::PreferencesGroup::builder().title("Controller").build();
    let connected = adw::ActionRow::builder()
        .title(match controller::connected() {
            Some(name) => name,
            None => "No controller connected".to_string(),
        })
        .subtitle("In Steam Game Mode, use the \u{201c}Gamepad\u{201d} controller layout")
        .build();
    connected.add_prefix(&gtk::Image::from_icon_name(crate::ui::icons::CONTROLLER));
    let reset = gtk::Button::builder()
        .label("Reset to Defaults")
        .valign(gtk::Align::Center)
        .build();
    connected.add_suffix(&reset);
    status.add(&connected);
    page.add(&status);

    let mut rows: Vec<(Action, adw::ActionRow)> = Vec::new();
    for (title, context) in [
        ("While Browsing", Context::Browse),
        ("In the Player", Context::Player),
        ("In the Music Player", Context::Music),
    ] {
        let group = adw::PreferencesGroup::builder().title(title).build();
        for action in Action::ALL.into_iter().filter(|a| a.context() == context) {
            let row = adw::ActionRow::builder().title(action.label()).build();
            let change = gtk::Button::builder()
                .label("Change")
                .valign(gtk::Align::Center)
                .build();
            row.add_suffix(&change);
            group.add(&row);
            let target = row.downgrade();
            change.connect_clicked(move |_| {
                if let Some(row) = target.upgrade() {
                    capture_binding(action, &row);
                }
            });
            rows.push((action, row));
        }
        page.add(&group);
    }
    let rows = std::rc::Rc::new(rows);
    refresh_bindings(&rows);
    reset.connect_clicked({
        let rows = rows.clone();
        move |_| {
            controller::set_bindings(controller::Bindings::default());
            refresh_bindings(&rows);
        }
    });
    // Rows show the mapping as it changes (a remap can move a button off
    // another action).
    let refresh = glib::timeout_add_local(std::time::Duration::from_millis(300), {
        let rows = std::rc::Rc::downgrade(&rows);
        move || match rows.upgrade() {
            Some(rows) => {
                refresh_bindings(&rows);
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        }
    });
    let refresh = std::cell::RefCell::new(Some(refresh));
    page.connect_unmap(move |_| {
        if let Some(source) = refresh.take() {
            source.remove();
        }
    });
    page
}

fn refresh_bindings(rows: &[(Action, adw::ActionRow)]) {
    let bindings = controller::bindings();
    for (action, row) in rows {
        if row.subtitle().is_some_and(|s| s.starts_with("Press")) {
            continue; // capture in progress
        }
        let buttons = bindings.buttons(*action);
        let text = if buttons.is_empty() {
            "Not set".to_string()
        } else {
            let style = controller::style();
            buttons
                .iter()
                .map(|pad| controller::long_label(*pad, style))
                .collect::<Vec<_>>()
                .join(", ")
        };
        row.set_subtitle(&glib::markup_escape_text(&text));
    }
}

/// "Press a button…": the next controller press becomes `action`'s.
fn capture_binding(action: Action, row: &adw::ActionRow) {
    row.set_subtitle("Press a button on the controller…");
    let done = std::rc::Rc::new(std::cell::Cell::new(false));
    let token = controller::capture_next({
        let done = done.clone();
        let row = row.downgrade();
        move |pad| {
            done.set(true);
            let mut bindings = controller::bindings();
            bindings.set(action, pad);
            controller::set_bindings(bindings);
            if let Some(row) = row.upgrade() {
                row.set_subtitle(&glib::markup_escape_text(controller::long_label(
                    pad,
                    controller::style(),
                )));
            }
        }
    });
    // Closing the dialog mid-capture mustn't leave the next press rebinding.
    if let Some(dialog) = row.ancestor(adw::Dialog::static_type()) {
        dialog
            .downcast_ref::<adw::Dialog>()
            .map(|dialog| dialog.connect_closed(move |_| controller::cancel_capture(token)));
    }
    let row = row.downgrade();
    glib::timeout_add_local_once(CAPTURE_TIMEOUT, move || {
        if !done.get() {
            // Only this capture's: another may have started since.
            controller::cancel_capture(token);
            if let Some(row) = row.upgrade() {
                row.set_subtitle("No button pressed");
            }
        }
    });
}

/// Player keyboard shortcuts, one row per action.
fn keyboard_page() -> adw::PreferencesPage {
    use crate::keys::KeyAction;
    let page = adw::PreferencesPage::builder()
        .title("Keyboard")
        .icon_name(crate::ui::icons::KEYBOARD)
        .build();
    let group = adw::PreferencesGroup::builder()
        .title("Shortcuts")
        .description(
            "Change a shortcut, then press the new key (or Ctrl/Alt with a key). A key moves off any other action using it.",
        )
        .build();
    let reset = gtk::Button::builder()
        .label("Reset to Defaults")
        .valign(gtk::Align::Center)
        .build();
    group.set_header_suffix(Some(&reset));
    let mut rows: Vec<(KeyAction, adw::ActionRow)> = Vec::new();
    let mut buttons = Vec::new();
    for action in KeyAction::ALL {
        let row = adw::ActionRow::builder().title(action.label()).build();
        let change = gtk::Button::builder()
            .label("Change")
            .valign(gtk::Align::Center)
            .build();
        row.add_suffix(&change);
        group.add(&row);
        rows.push((action, row));
        buttons.push((action, change));
    }
    page.add(&group);
    let rows = std::rc::Rc::new(rows);
    refresh_keys(&rows);
    for (action, change) in buttons {
        let rows = std::rc::Rc::downgrade(&rows);
        change.connect_clicked(move |button| {
            if let Some(rows) = rows.upgrade() {
                capture_key(action, button, &rows);
            }
        });
    }
    reset.connect_clicked({
        let rows = rows.clone();
        move |_| {
            crate::keys::set_bindings(crate::keys::KeyBindings::default());
            refresh_keys(&rows);
        }
    });
    page
}

fn refresh_keys(rows: &[(crate::keys::KeyAction, adw::ActionRow)]) {
    let bindings = crate::keys::bindings();
    for (action, row) in rows {
        let keys = bindings.keys(*action);
        let text = if keys.is_empty() {
            "Not set".to_string()
        } else {
            keys.iter()
                .map(|k| crate::keys::key_label(k))
                .collect::<Vec<_>>()
                .join(", ")
        };
        row.set_subtitle(&glib::markup_escape_text(&text));
    }
}

/// "Press a key…": the next key pressed becomes `action`'s shortcut.
fn capture_key(
    action: crate::keys::KeyAction,
    button: &gtk::Button,
    rows: &std::rc::Rc<Vec<(crate::keys::KeyAction, adw::ActionRow)>>,
) {
    // On the dialog: it's always on the way to the focused Change button.
    let Some(host) = button.ancestor(adw::Dialog::static_type()) else {
        return;
    };
    if let Some((_, row)) = rows.iter().find(|(a, _)| *a == action) {
        row.set_subtitle("Press a key…");
    }
    let keys = gtk::EventControllerKey::new();
    // Ahead of everything, so Escape or Space become shortcuts instead of
    // closing the dialog or pressing the button.
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let done = std::rc::Rc::new(std::cell::Cell::new(false));
    let finish = {
        let (host, keys, done, rows) = (host.downgrade(), keys.clone(), done.clone(), rows.clone());
        move || {
            if done.replace(true) {
                return;
            }
            if let Some(host) = host.upgrade() {
                host.remove_controller(&keys);
            }
            refresh_keys(&rows);
        }
    };
    keys.connect_key_pressed({
        let finish = finish.clone();
        move |_, key, _, modifiers| {
            // A bare Ctrl/Alt/Shift is the start of a combination.
            if crate::keys::is_modifier_key(key) {
                return glib::Propagation::Stop;
            }
            if let Some(name) = crate::keys::key_press_name(key, modifiers) {
                let mut bindings = crate::keys::bindings();
                bindings.set(action, &name);
                crate::keys::set_bindings(bindings);
            }
            // Removed after this handler returns, not from inside it.
            glib::idle_add_local_once(finish.clone());
            glib::Propagation::Stop
        }
    });
    host.add_controller(keys);
    glib::timeout_add_local_once(CAPTURE_TIMEOUT, finish);
}

/// "SVP folder" with Choose… and Reset. Only detection uses it: the
/// VapourSynth libraries are linked from the folder given at build time.
/// Row positions in the "Display refresh rate" list: Automatic, Off, the
/// presets, then Custom.
const RATE_PRESETS_AT: usize = 2;

/// "Display refresh rate", plus a Hz row that shows only for Custom.
fn add_display_rate_rows(group: &adw::PreferencesGroup, settings: &Settings) {
    use crate::config::DisplayRate;
    // Game Mode ties the display rate to SVP's output (see `player::diag`).
    if crate::gamescope::detected() {
        return;
    }
    let current = DisplayRate::resolve(settings.video.display_rate, false);
    let preset_labels: Vec<String> = DisplayRate::PRESETS
        .iter()
        .map(|hz| format!("{hz} Hz"))
        .collect();
    let mut labels = vec!["Automatic (screen's rate)", "Don't tell the player"];
    labels.extend(preset_labels.iter().map(String::as_str));
    labels.push("Custom\u{2026}");
    let custom_at = labels.len() - 1;
    let selected = match current {
        DisplayRate::Automatic => 0,
        DisplayRate::Off => 1,
        DisplayRate::Fixed(hz) => DisplayRate::PRESETS
            .iter()
            .position(|p| (*p - hz).abs() < 1e-6)
            .map_or(custom_at, |i| i + RATE_PRESETS_AT),
    };
    let row = choice_row("Display refresh rate", &labels, selected);
    row.set_subtitle("Tells the video player how often the screen shows a frame.");
    let custom = adw::SpinRow::with_range(DisplayRate::MIN_HZ, DisplayRate::MAX_HZ, 1.0);
    custom.set_title("Custom refresh rate (Hz)");
    custom.set_value(match current {
        DisplayRate::Fixed(hz) => hz,
        _ => 60.0,
    });
    custom.set_visible(selected == custom_at);
    custom.connect_value_notify(|row| {
        let hz = row.value();
        save(|s| s.video.display_rate = Some(DisplayRate::Fixed(hz)));
    });
    row.connect_selected_notify({
        let custom = custom.clone();
        move |row| {
            let at = row.selected() as usize;
            custom.set_visible(at == custom_at);
            let rate = match at {
                0 => DisplayRate::Automatic,
                1 => DisplayRate::Off,
                _ if at == custom_at => DisplayRate::Fixed(custom.value()),
                _ => match DisplayRate::PRESETS.get(at - RATE_PRESETS_AT) {
                    Some(hz) => DisplayRate::Fixed(*hz),
                    None => return,
                },
            };
            save(|s| s.video.display_rate = Some(rate));
        }
    });
    group.add(&row);
    group.add(&custom);
}

fn svp_folder_row(parent: &gtk::Widget) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title("SVP folder")
        .tooltip_text(
            "Where SVP 4 is installed, used to find and start SVP Manager. On a Mac, \
             the SVP 4 Mac app or the folder it's in (Applications).",
        )
        .build();
    let reset = gtk::Button::builder()
        .icon_name(crate::ui::icons::RESET)
        .tooltip_text(format!("Back to {}", crate::svp::default_dir_label()))
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    let choose = gtk::Button::builder()
        .label("Choose…")
        .valign(gtk::Align::Center)
        .build();
    row.add_suffix(&reset);
    row.add_suffix(&choose);
    refresh_svp_folder(&row, &reset);

    reset.connect_clicked(glib::clone!(
        #[weak]
        row,
        move |reset| {
            save(|s| s.frame_gen.svp_dir.clear());
            refresh_svp_folder(&row, reset);
        }
    ));
    let window = parent.root().and_downcast::<gtk::Window>();
    choose.connect_clicked(glib::clone!(
        #[weak]
        row,
        #[weak]
        reset,
        move |choose| {
            // Portal file choosers don't show up in gamescope; type it instead.
            if crate::gamescope::detected() {
                ask_svp_folder(choose, &row, &reset);
                return;
            }
            let dialog = gtk::FileDialog::builder()
                .title("Choose the SVP 4 folder")
                .modal(true)
                .build();
            if let Some(current) = crate::svp::install_dir().filter(|dir| dir.exists()) {
                dialog.set_initial_folder(Some(&gio::File::for_path(current)));
            }
            dialog.select_folder(
                window.as_ref(),
                None::<&gio::Cancellable>,
                glib::clone!(
                    #[weak]
                    row,
                    #[weak]
                    reset,
                    move |result| {
                        let Some(path) = result.ok().and_then(|folder| folder.path()) else {
                            return; // cancelled
                        };
                        let value = path.to_string_lossy().into_owned();
                        save(|s| s.frame_gen.svp_dir = value);
                        refresh_svp_folder(&row, &reset);
                    }
                ),
            );
        }
    ));
    row
}

/// An in-window prompt for the SVP folder path (no file chooser).
/// "Do not disturb while watching", with optional commands for desktops
/// the app can't switch by itself.
#[cfg(target_os = "linux")]
fn do_not_disturb_row(settings: &Settings) -> adw::ExpanderRow {
    let row = adw::ExpanderRow::builder()
        .title("Do not disturb while watching")
        .subtitle(
            "Holds notifications back while a video is open. Works with KDE Plasma, GNOME, \
             caelestia, swaync, dunst and mako; for anything else, give the commands below",
        )
        .show_enable_switch(true)
        .enable_expansion(settings.playback.do_not_disturb)
        .build();
    row.connect_enable_expansion_notify(|row| {
        let on = row.enables_expansion();
        save(|s| s.playback.do_not_disturb = on);
        if !on {
            crate::dnd::set(false);
        }
    });
    for (title, value, setter) in [
        (
            "Command to turn it on",
            settings.playback.dnd_on_command.clone(),
            (|s: &mut Settings, v: String| s.playback.dnd_on_command = v)
                as fn(&mut Settings, String),
        ),
        (
            "Command to turn it off",
            settings.playback.dnd_off_command.clone(),
            |s: &mut Settings, v: String| s.playback.dnd_off_command = v,
        ),
    ] {
        let entry = adw::EntryRow::builder()
            .title(title)
            .text(value)
            .show_apply_button(true)
            .build();
        entry.connect_apply(move |entry| {
            let text = entry.text().trim().to_string();
            save(|s| setter(s, text));
        });
        row.add_row(&entry);
    }
    row
}

/// The server keeps the app name it saw at sign-in, so a new identity
/// only shows after signing in again: offer that now.
fn ask_sign_out(anchor: &adw::SwitchRow, home: &gtk::Widget) {
    let message = adw::PreferencesGroup::builder()
        .title("Sign in again?")
        .description(
            "The server shows the new name after you sign in again. Sign out now? Downloads and \
             settings are kept.",
        )
        .build();
    let sign_out = super::action_row("Sign Out", "suggested-action");
    let dialog = super::form_dialog(
        "Sign In Again",
        &[&message, &super::actions_group(&[&sign_out])],
    );
    let home = home.downgrade();
    let anchor_weak = anchor.downgrade();
    let dialog_weak = dialog.downgrade();
    sign_out.connect_activated(move |_| {
        if let Some(dialog) = dialog_weak.upgrade() {
            dialog.close();
        }
        // Close Preferences, then use Home's own Log Out.
        if let Some(prefs) = anchor_weak
            .upgrade()
            .and_then(|row| row.ancestor(adw::Dialog::static_type()))
            .and_then(|w| w.downcast::<adw::Dialog>().ok())
        {
            prefs.close();
        }
        if let Some(home) = home.upgrade()
            && home.activate_action("home.logout", None).is_err()
        {
            tracing::warn!("no Log Out action here; sign out from Home's menu");
        }
    });
    dialog.present(Some(anchor));
}

fn ask_svp_folder(anchor: &gtk::Button, row: &adw::ActionRow, reset: &gtk::Button) {
    let current = crate::svp::install_dir()
        .map(|dir| dir.display().to_string())
        .unwrap_or_default();
    let entry = adw::EntryRow::builder()
        .title("Folder")
        .text(current)
        .build();
    let folder = adw::PreferencesGroup::builder()
        .description("Where SVP 4 is installed")
        .build();
    folder.add(&entry);
    let save_row = super::action_row("Save", "suggested-action");
    let dialog = super::form_dialog(
        "SVP Folder",
        &[&folder, &super::actions_group(&[&save_row])],
    );
    let apply = std::rc::Rc::new(glib::clone!(
        #[weak]
        row,
        #[weak]
        reset,
        #[weak]
        entry,
        #[weak]
        dialog,
        move || {
            let value = entry.text().trim().to_string();
            save(|s| s.frame_gen.svp_dir = value);
            refresh_svp_folder(&row, &reset);
            dialog.close();
        }
    ));
    save_row.connect_activated({
        let apply = apply.clone();
        move |_| apply()
    });
    entry.connect_entry_activated(move |_| apply());
    dialog.present(Some(anchor));
}

/// The IPC socket path SVP Manager connects to, for setups where SVP's
/// mpv.conf was changed from /tmp/mpvsocket. Applies from the next playback.
fn svp_socket_row(settings: &Settings, toasts: &adw::ToastOverlay) -> adw::EntryRow {
    let row = adw::EntryRow::builder()
        .title("SVP socket")
        .text(settings.frame_gen.socket())
        .show_apply_button(true)
        .tooltip_text(
            "Must match input-ipc-server in SVP's mpv.conf. Takes effect on the next playback.",
        )
        .build();
    let reset = gtk::Button::builder()
        .icon_name(crate::ui::icons::RESET)
        .tooltip_text(format!("Back to {DEFAULT_SVP_SOCKET}"))
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    row.add_suffix(&reset);
    reset.connect_clicked(glib::clone!(
        #[weak]
        row,
        move |_| {
            row.set_text(DEFAULT_SVP_SOCKET);
            save(|s| s.frame_gen.svp_socket = DEFAULT_SVP_SOCKET.to_string());
        }
    ));
    row.connect_apply(glib::clone!(
        #[weak]
        toasts,
        move |row| {
            let socket = row.text().trim().to_string();
            if crate::config::is_valid_svp_socket(&socket) {
                save(|s| s.frame_gen.svp_socket = socket);
            } else {
                toasts.add_toast(crate::ui::make_toast(
                    "Abstract '@' socket paths aren't allowed",
                ));
                let fallback = Settings::load()
                    .unwrap_or_default()
                    .frame_gen
                    .socket()
                    .to_string();
                row.set_text(&fallback);
            }
        }
    ));
    row
}

/// Which VapourSynth SVP's filter runs on. Read once at startup (a running
/// app can't swap its Python), so a change waits for a restart.
#[cfg(not(target_os = "macos"))]
fn vapoursynth_row(settings: &Settings) -> adw::ComboRow {
    const CHOICES: [VapourSynthSource; 2] = [VapourSynthSource::Builtin, VapourSynthSource::System];
    let current = settings.frame_gen.vapoursynth;
    let row = choice_row(
        "VapourSynth",
        &["SVP's (built in)", "System"],
        CHOICES.iter().position(|c| *c == current).unwrap_or(0),
    );
    // Paths in the subtitle aren't markup.
    row.set_use_markup(false);
    let mut subtitle = match crate::svp::system_vapoursynth_unavailable() {
        Some(reason) => {
            row.set_sensitive(false);
            format!("{reason}; SVP's is used")
        }
        None => "System uses the installed VapourSynth, or SVP's if that one fails. \
                 Takes effect after restarting the app"
            .to_string(),
    };
    if let Some(active) = crate::svp::active_vapoursynth() {
        subtitle.push_str(&format!("\nIn use now: {}", active.display()));
    }
    row.set_subtitle(&subtitle);
    row.connect_selected_notify(|row| {
        if let Some(&chosen) = CHOICES.get(row.selected() as usize) {
            save(|s| s.frame_gen.vapoursynth = chosen);
        }
    });
    row
}

fn refresh_svp_folder(row: &adw::ActionRow, reset: &gtk::Button) {
    let custom = !Settings::load()
        .unwrap_or_default()
        .frame_gen
        .svp_dir
        .trim()
        .is_empty();
    reset.set_visible(custom);
    let subtitle = match crate::svp::install_dir() {
        Some(dir) => {
            let status = if crate::svp::is_install(&dir) {
                "SVP found"
            } else {
                "SVPManager not found here"
            };
            format!("{} — {status}", dir.display())
        }
        None => "No home folder".to_string(),
    };
    row.set_subtitle(&glib::markup_escape_text(&subtitle));
}

/// A language picker preselected on `current`; an unlisted configured
/// code is kept as an extra entry so opening the dialog never changes it.
/// Player-only mode's own languages, subtitle mode and the like (what an
/// Emby account keeps on the server; see `account`).
fn local_playback_group(settings: &Settings) -> adw::PreferencesGroup {
    use crate::config::{IntroSkip, SubtitleMode};
    let group = adw::PreferencesGroup::builder()
        .title("Languages and Subtitles")
        .description("For playing files here. Signed in to Emby, your account's settings (Profile) apply instead")
        .build();
    let audio = language_row("Audio language", &settings.audio.preferred_language);
    audio.connect_selected_notify(|row| {
        if let Some(code) = selected_language(row) {
            save(|s| s.audio.preferred_language = code);
        }
    });
    group.add(&audio);
    let default_audio = adw::SwitchRow::builder()
        .title("Play the default audio track")
        .subtitle("The file's own choice, whatever its language")
        .active(settings.audio.play_default_track)
        .build();
    default_audio.connect_active_notify(|row| {
        let on = row.is_active();
        save(|s| s.audio.play_default_track = on);
    });
    group.add(&default_audio);
    let subtitles = language_row("Subtitle language", &settings.subtitles.preferred_language);
    subtitles.connect_selected_notify(|row| {
        if let Some(code) = selected_language(row) {
            save(|s| s.subtitles.preferred_language = code);
        }
    });
    group.add(&subtitles);
    let mode = choice_row(
        "Subtitles",
        &SubtitleMode::ALL.map(SubtitleMode::label),
        SubtitleMode::ALL
            .iter()
            .position(|m| *m == settings.subtitles.mode)
            .unwrap_or(0),
    );
    mode.connect_selected_notify(|row| {
        if let Some(mode) = SubtitleMode::ALL.get(row.selected() as usize).copied() {
            save(|s| s.subtitles.mode = mode);
        }
    });
    group.add(&mode);
    let autoplay = adw::SwitchRow::builder()
        .title("Play the next episode automatically")
        .active(settings.playback.autoplay_next)
        .build();
    autoplay.connect_active_notify(|row| {
        let on = row.is_active();
        save(|s| s.playback.autoplay_next = on);
    });
    group.add(&autoplay);
    let rewind = adw::SpinRow::with_range(0.0, 60.0, 1.0);
    rewind.set_title("Rewind on resume");
    rewind.set_subtitle("Seconds to go back when resuming");
    rewind.set_value(f64::from(settings.playback.resume_rewind_seconds));
    rewind.connect_value_notify(|row| {
        let seconds = row.value() as u32;
        save(|s| s.playback.resume_rewind_seconds = seconds);
    });
    group.add(&rewind);
    let intro = choice_row(
        "Intros",
        &IntroSkip::ALL.map(IntroSkip::label),
        IntroSkip::ALL
            .iter()
            .position(|m| *m == settings.playback.intro_skip)
            .unwrap_or(0),
    );
    intro.connect_selected_notify(|row| {
        if let Some(skip) = IntroSkip::ALL.get(row.selected() as usize).copied() {
            save(|s| s.playback.intro_skip = skip);
        }
    });
    group.add(&intro);
    group
}

/// Preferences ▸ Library languages: audio and subtitle defaults per library.
fn library_languages_group() -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title("Library languages")
        .description(
            "Audio and subtitles for titles in a library, unless you picked others for that series or movie",
        )
        .build();
    let libraries = crate::library_langs::libraries();
    if libraries.is_empty() {
        group.add(
            &adw::ActionRow::builder()
                .title("Open Home once to list your libraries")
                .build(),
        );
        return group;
    }
    for library in libraries {
        let saved = crate::library_langs::defaults(&library.id);
        let audio = library_language_row(
            "Audio",
            false,
            saved.as_ref().and_then(|o| o.audio_language.as_deref()),
        );
        let subtitle = library_language_row(
            "Subtitles",
            true,
            saved.as_ref().and_then(|o| o.subtitle_language.as_deref()),
        );
        let expander = adw::ExpanderRow::builder()
            .title(glib::markup_escape_text(&library.name))
            .build();
        for row in [&audio, &subtitle] {
            row.connect_selected_notify(glib::clone!(
                #[weak]
                audio,
                #[weak]
                subtitle,
                #[strong(rename_to = id)]
                library.id,
                move |_| {
                    crate::library_langs::set(
                        &id,
                        library_language_choice(&audio),
                        library_language_choice(&subtitle),
                    );
                }
            ));
        }
        expander.add_row(&audio);
        expander.add_row(&subtitle);
        group.add(&expander);
    }
    group
}

/// Entries of a library language row, in order: the Emby profile (None),
/// Off (subtitles only), then the languages.
fn library_language_entries(with_off: bool) -> Vec<(Option<String>, String)> {
    let mut entries = vec![(None, "Emby profile".to_string())];
    if with_off {
        entries.push((
            Some(crate::playback::tracks::SUBTITLES_OFF.to_string()),
            "Off".to_string(),
        ));
    }
    entries.extend(
        LANGUAGES
            .iter()
            .map(|(code, name)| (Some(code.to_string()), name.to_string())),
    );
    entries
}

fn library_language_row(title: &str, with_off: bool, current: Option<&str>) -> adw::ComboRow {
    let mut entries = library_language_entries(with_off);
    let current = current.map(|c| {
        if c == crate::playback::tracks::SUBTITLES_OFF {
            c.to_string()
        } else {
            normalize_language(c)
        }
    });
    if let Some(c) = &current
        && !entries.iter().any(|(code, _)| code.as_deref() == Some(c))
    {
        entries.push((Some(c.clone()), c.clone()));
    }
    let names: Vec<&str> = entries.iter().map(|(_, name)| name.as_str()).collect();
    let selected = entries
        .iter()
        .position(|(code, _)| *code == current)
        .unwrap_or(0);
    let row = choice_row(title, &names, selected);
    let codes: Vec<Option<String>> = entries.into_iter().map(|(code, _)| code).collect();
    // SAFETY: only ever stored and read as `Vec<Option<String>>` under this key.
    unsafe { row.set_data(LIBRARY_CODES_KEY, codes) };
    row
}

const LIBRARY_CODES_KEY: &str = "embyclientplus-library-language-codes";

fn library_language_choice(row: &adw::ComboRow) -> Option<String> {
    // SAFETY: see `library_language_row`.
    let codes = unsafe { row.data::<Vec<Option<String>>>(LIBRARY_CODES_KEY)?.as_ref() };
    codes.get(row.selected() as usize).cloned().flatten()
}

/// A drop-down row of `labels`, with `selected` chosen.
pub(super) fn choice_row(title: &str, labels: &[&str], selected: usize) -> adw::ComboRow {
    let row = adw::ComboRow::builder()
        .title(title)
        .model(&gtk::StringList::new(labels))
        .build();
    row.set_selected(selected as u32);
    row
}

pub(super) fn language_row(title: &str, current: &str) -> adw::ComboRow {
    let current = normalize_language(current);
    let mut codes: Vec<String> = LANGUAGES.iter().map(|(code, _)| code.to_string()).collect();
    let mut names: Vec<String> = LANGUAGES.iter().map(|(_, name)| name.to_string()).collect();
    if !codes.contains(&current) {
        codes.push(current.clone());
        names.push(current.clone());
    }
    let row = adw::ComboRow::builder()
        .title(title)
        .model(&gtk::StringList::new(
            &names.iter().map(String::as_str).collect::<Vec<_>>(),
        ))
        .build();
    row.set_selected(codes.iter().position(|c| *c == current).unwrap_or(0) as u32);
    // SAFETY: only ever stored and read as `Vec<String>` under this key.
    unsafe { row.set_data(CODES_KEY, codes) };
    row
}

const CODES_KEY: &str = "embyclientplus-language-codes";

pub(super) fn selected_language(row: &adw::ComboRow) -> Option<String> {
    // SAFETY: see `language_row`.
    let codes = unsafe { row.data::<Vec<String>>(CODES_KEY)?.as_ref() };
    codes.get(row.selected() as usize).cloned()
}

pub(super) fn save(change: impl FnOnce(&mut Settings)) {
    if let Err(e) = Settings::update(change) {
        tracing::warn!("could not save preferences: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DISK_CACHE_LABELS, DISK_CACHE_SIZES_MB, IMAGE_QUALITIES, IMAGE_QUALITY_LABELS,
        MEMORY_CACHE_LABELS, MEMORY_CACHE_SIZES_MB, cache_size_index, cache_size_mb, expand_folder,
    };
    use std::path::Path;

    #[test]
    fn cache_size_index_picks_exact_then_next_larger_then_last() {
        let disk = &DISK_CACHE_SIZES_MB;
        assert_eq!(cache_size_index(disk, 0), 0);
        assert_eq!(cache_size_index(disk, 300), 1);
        assert_eq!(cache_size_index(disk, 2048), 3);
        assert_eq!(cache_size_index(disk, 99999), 5);
        assert_eq!(cache_size_index(&MEMORY_CACHE_SIZES_MB, 256), 1);
    }

    #[test]
    fn cache_size_mb_clamps_the_index() {
        let disk = &DISK_CACHE_SIZES_MB;
        assert_eq!(cache_size_mb(disk, 0), 256);
        assert_eq!(cache_size_mb(disk, 3), 2048);
        assert_eq!(cache_size_mb(disk, 99), 10240);
        assert_eq!(cache_size_mb(&MEMORY_CACHE_SIZES_MB, 99), 2048);
    }

    #[test]
    fn cache_size_labels_match_their_options() {
        assert_eq!(DISK_CACHE_LABELS.len(), DISK_CACHE_SIZES_MB.len());
        assert_eq!(MEMORY_CACHE_LABELS.len(), MEMORY_CACHE_SIZES_MB.len());
        assert_eq!(IMAGE_QUALITY_LABELS.len(), IMAGE_QUALITIES.len());
        assert_eq!(cache_size_index(&IMAGE_QUALITIES, 0), 0);
        assert_eq!(cache_size_index(&IMAGE_QUALITIES, 90), 4);
        assert_eq!(cache_size_index(&IMAGE_QUALITIES, 85), 4);
    }

    #[test]
    fn typed_download_folders_expand_tilde_and_must_be_absolute() {
        let home = Path::new(if cfg!(windows) {
            "C:\\Users\\me"
        } else {
            "/home/me"
        });
        let under_home = home.join("Videos").to_string_lossy().into_owned();
        assert_eq!(expand_folder("~/Videos", Some(home)), Some(under_home));
        assert_eq!(
            expand_folder("~", Some(home)),
            Some(home.to_string_lossy().into_owned())
        );
        assert_eq!(expand_folder("~/Videos", None), None);
        assert_eq!(expand_folder("Videos", Some(home)), None);
        assert_eq!(expand_folder("~me/Videos", Some(home)), None);
        let absolute = if cfg!(windows) {
            "D:\\Media"
        } else {
            "/mnt/media"
        };
        assert_eq!(expand_folder(absolute, Some(home)), Some(absolute.into()));
    }
}
