//! Running under gamescope (SteamOS Game Mode, or a nested session).

use std::sync::OnceLock;
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;

use crate::config::FrameGenBackend;
use crate::svp_profile::{Target, effective_target};

/// Whether this process runs inside gamescope. Gamescope sets
/// `GAMESCOPE_WAYLAND_DISPLAY` for its clients; the SteamOS session also
/// sets `XDG_CURRENT_DESKTOP=gamescope` and `SteamGamepadUI`.
pub fn detected() -> bool {
    detected_in(|name| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned()))
}

fn detected_in(var: impl Fn(&str) -> Option<String>) -> bool {
    var("GAMESCOPE_WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || var("XDG_CURRENT_DESKTOP").is_some_and(|v| v.eq_ignore_ascii_case("gamescope"))
        || var("SteamGamepadUI").is_some()
}

/// What startup decided about GTK's no-vsync drawing.
struct NoVsync {
    applied: bool,
    wanted: bool,
    target: Option<Target>,
    /// The user's own `GDK_DEBUG` was left alone.
    own_debug: bool,
}

static NO_VSYNC: OnceLock<NoVsync> = OnceLock::new();

/// Whether GTK draws without vsync in this run: set by us at startup, or
/// by the user's own `GDK_DEBUG`.
pub fn no_vsync_applied() -> bool {
    NO_VSYNC.get().is_some_and(|n| n.applied)
}

/// Without vsync every running animation (the player controls fading,
/// revealers, focus transitions) redraws the window as fast as the GPU
/// allows, and that steals it from mpv and SVP: playback stutters while the
/// controls are open or navigated. Animations go off for such a run, so
/// the UI only redraws when something actually changes. Needs GTK started.
pub fn calm_animations() {
    if !no_vsync_applied() {
        return;
    }
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_enable_animations(false);
        tracing::info!("game mode: animations off (drawing without vsync)");
    }
}

/// SVP's target as it was when the app started: SVP picks up target changes
/// only after a restart, so this is the one it's producing in this run.
pub fn startup_target() -> Option<Target> {
    NO_VSYNC.get().and_then(|n| n.target)
}

/// Logs the startup decision; logging isn't up yet when it's made.
pub fn log_startup() {
    let Some(n) = NO_VSYNC.get() else { return };
    let target = n
        .target
        .map_or_else(|| "unknown".to_owned(), |t| t.to_string());
    tracing::info!(
        "game mode: no-vsync {} (SVP target {target}, wanted {}{})",
        if n.applied { "on" } else { "off" },
        n.wanted,
        if n.own_debug {
            ", GDK_DEBUG set by the user"
        } else {
            ""
        }
    );
}

/// Whether the app should draw without vsync for SVP's target: only a
/// target that can exceed 60 fps needs it. With no target known, assume it can.
pub fn needs_no_vsync(target: Option<Target>) -> bool {
    match target {
        Some(Target::ScreenHalf | Target::ScreenThird) => false,
        Some(Target::Fixed(fps)) => fps > 60,
        Some(_) | None => true,
    }
}

/// Picks a GTK setup that works in gamescope, unless the user chose one:
/// gamescope's Vulkan WSI layer aborts GTK's Vulkan renderer, and its
/// Xwayland is the reliable way in (Wayland is only exposed on request).
///
/// Must run before GTK initialises and before any other thread starts.
pub fn prepare_environment() {
    if !detected() {
        return;
    }
    for (name, value) in [("GSK_RENDERER", "ngl"), ("GDK_BACKEND", "x11")] {
        if std::env::var_os(name).is_none() {
            // SAFETY: called first thing in main, while single-threaded.
            unsafe { std::env::set_var(name, value) };
        }
    }
    // GTK's X11 backend gets no frame timings from gamescope and paces at
    // 60 Hz, which caps 120 fps SVP at 60. No vsync lifts that, at the cost
    // of drawing as often as it can, so it's on only when SVP's target can
    // go past 60 fps.
    let settings = crate::config::Settings::load().unwrap_or_default();
    let svp = settings.frame_gen.default_backend == FrameGenBackend::Svp;
    let target = effective_target(&settings);
    let wanted = svp && needs_no_vsync(target);
    let user_debug = std::env::var_os("GDK_DEBUG");
    let applied = match &user_debug {
        Some(value) => value.to_string_lossy().contains("no-vsync"),
        None => {
            if wanted {
                // SAFETY: as above.
                unsafe { std::env::set_var("GDK_DEBUG", "no-vsync") };
            }
            wanted
        }
    };
    let _ = NO_VSYNC.set(NoVsync {
        applied,
        wanted,
        target,
        own_debug: user_debug.is_some(),
    });
    // Gamescope's WSI layer hooks every Vulkan device in the process and
    // asserts on ones that never present (GTK's probe, mpv's Vulkan
    // decoding). We present through GL on Xwayland, so opt out of it.
    // SAFETY: as above.
    unsafe { std::env::set_var("ENABLE_GAMESCOPE_WSI", "0") };
}

/// Gamescope can start the app without X keyboard focus (NOTES 2026-12-24
/// "gamescope skips X focus on relaunch"): it's drawn and the controller
/// works, but typed keys are lost. While that's so, takes the focus.
pub fn keep_keyboard_focus(window: &impl IsA<gtk::Window>) {
    if !detected() {
        return;
    }
    let window = window.as_ref().downgrade();
    glib::timeout_add_local(Duration::from_secs(1), move || {
        let Some(window) = window.upgrade() else {
            return glib::ControlFlow::Break;
        };
        claim_keyboard_focus(&window);
        glib::ControlFlow::Continue
    });
}

/// Takes X keyboard focus for `window` if no window has it (gamescope only).
pub fn claim_keyboard_focus(window: &gtk::Window) {
    #[cfg(target_os = "linux")]
    if detected() && window.is_mapped() && !window.is_active() {
        match claim_x_focus(window) {
            Ok(true) => tracing::info!("game mode: took the keyboard focus gamescope hadn't given"),
            Ok(false) => {}
            Err(e) => tracing::debug!("game mode: couldn't take the keyboard focus: {e:#}"),
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = window;
}

/// True if the focus was free and `window` took it.
#[cfg(target_os = "linux")]
fn claim_x_focus(window: &gtk::Window) -> anyhow::Result<bool> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, InputFocus};

    let Some(surface) = window.surface().and_downcast::<gdk4_x11::X11Surface>() else {
        return Ok(false);
    };
    // Focus belongs to the X server, so a connection of our own will do.
    let (conn, screen) = x11rb::connect(Some(surface.display().name().as_str()))?;
    let focus = conn.get_input_focus()?.reply()?.focus;
    if !focus_is_free(focus, conn.setup().roots[screen].root) {
        return Ok(false);
    }
    let window = u32::try_from(surface.xid())?;
    conn.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)?
        .check()?;
    Ok(true)
}

/// Whether X focus is on no window: None (0), PointerRoot (1) or the root.
#[cfg(target_os = "linux")]
fn focus_is_free(focus: u32, root: u32) -> bool {
    focus <= 1 || focus == root
}

/// Puts the device to sleep through logind, as the power menu does. Steam's
/// idle sleep doesn't follow a stopped video, so the sleep timer asks for it.
/// Polkit allows this without a password for the active local session.
#[cfg(target_os = "linux")]
pub fn suspend() {
    use gtk::gio;

    gio::bus_get(gio::BusType::System, gio::Cancellable::NONE, |bus| {
        let bus = match bus {
            Ok(bus) => bus,
            Err(e) => return tracing::warn!("no system bus to suspend through: {e}"),
        };
        bus.call(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "Suspend",
            // Not interactive: there's nobody awake to answer a prompt.
            Some(&(false,).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            10_000,
            gio::Cancellable::NONE,
            |result| match result {
                Ok(_) => tracing::info!("sleep timer: suspending"),
                Err(e) => tracing::warn!("sleep timer: suspend refused: {e}"),
            },
        );
    });
}

#[cfg(test)]
mod tests {
    use super::{Target, detected_in, needs_no_vsync};

    #[test]
    fn no_vsync_only_when_svp_can_pass_60() {
        assert!(!needs_no_vsync(Some(Target::ScreenHalf)));
        assert!(!needs_no_vsync(Some(Target::ScreenThird)));
        assert!(!needs_no_vsync(Some(Target::Fixed(60))));
        assert!(needs_no_vsync(Some(Target::Fixed(72))));
        assert!(needs_no_vsync(Some(Target::Screen)));
        assert!(needs_no_vsync(Some(Target::Movie3)));
        assert!(needs_no_vsync(None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn focus_is_only_taken_from_no_window() {
        let root = 0x409;
        for free in [0, 1, root] {
            assert!(super::focus_is_free(free, root));
        }
        // Our own window, its GDK focus child, another app's window.
        for taken in [0x80_0004, 0x80_0005, 0x60_0002] {
            assert!(!super::focus_is_free(taken, root));
        }
    }

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    #[test]
    fn detects_nested_and_session_gamescope() {
        assert!(detected_in(env(&[(
            "GAMESCOPE_WAYLAND_DISPLAY",
            "gamescope-0"
        )])));
        assert!(detected_in(env(&[("XDG_CURRENT_DESKTOP", "gamescope")])));
        assert!(detected_in(env(&[("SteamGamepadUI", "1")])));
        assert!(!detected_in(env(&[("XDG_CURRENT_DESKTOP", "KDE")])));
    }
}
