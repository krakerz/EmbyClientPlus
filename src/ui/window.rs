//! Top-level window: switches between the login form and a logged-in `Ui`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use adw::prelude::*;
use gtk::{gdk, glib};

use super::login::{LoggedIn, LoginPage};
use super::player_page::PlayerPage;
use super::{Session, Ui, images};
use crate::auth;
use crate::config::Settings;
use crate::emby::EmbyClient;
use crate::player::Player;
use crate::runtime::{block_on_timeout, spawn_detached};

const CSS: &str = "
.card-button { padding: 0; }
/* Grid cells: the card plus half the rows' 12px gap on each side. */
gridview.poster-grid > child {
    padding: 6px 6px 12px 6px;
}
/* Three lines, used or not (3px: each line may round up). In CSS because
   the widget's own `min-lines` ignores the line height. */
.card-overview {
    line-height: 140%;
    min-height: calc(4.2em + 3px);
}
/* The A-Z jump strip beside a name-sorted grid: small, tight letters. */
.az-strip button.az-letter {
    min-width: 0;
    min-height: 0;
    padding: 1px 6px;
    font-size: 0.75rem;
    font-weight: bold;
}
.player-bar {
    margin: 12px;
    padding: 10px 16px;
    border-radius: 14px;
}
/* The player's Downloaded / Local file tag, top right. */
.origin-badge {
    background: alpha(@success_color, 0.18);
    color: @success_color;
    border-radius: 999px;
    padding: 4px 12px;
    font-weight: bold;
}
/* The sync markers (AL / MAL / Kitsu / Trakt) beside an episode's icons or
   action buttons: a small pill like the origin badge. No margins: the
   container's own spacing sets the gaps. */
.sync-chip {
    padding: 2px 8px;
    border-radius: 999px;
    font-size: 0.75rem;
    font-weight: bold;
    background: alpha(@window_fg_color, 0.1);
}
.sync-chip image {
    -gtk-icon-size: 12px;
}
.sync-chip.sync-on {
    background: alpha(@success_color, 0.18);
    color: @success_color;
}
.sync-chip.sync-not-yet {
    opacity: 0.55;
}
.sync-chip.sync-queued {
    background: alpha(@accent_bg_color, 0.25);
    color: @accent_color;
}
.sync-chip.sync-unmatched {
    background: alpha(@warning_color, 0.18);
    color: @warning_color;
}
/* Every player button is the same true circle (hover and focus ring
   included), text ones like SVP too. */
button.osd-button {
    min-width: 36px;
    min-height: 36px;
    padding: 0;
    border-radius: 999px;
}
/* The sleep button showing its time left: a pill instead of a circle. */
button.osd-button.with-label {
    padding: 0 10px;
}
/* The player's menus, drawn in the window over the video (player_menu.rs). */
.player-menu {
    padding: 6px;
    border-radius: 12px;
    background: @popover_bg_color;
    color: @popover_fg_color;
    box-shadow: 0 2px 8px alpha(black, 0.35);
}
.player-menu separator { margin: 4px 0; }
.player-menu .menu-heading { padding: 6px 10px 2px; }
button.menu-row {
    min-width: 200px;
    padding: 6px 10px;
    border-radius: 6px;
    font-weight: normal;
}
button.menu-row:hover,
button.menu-row:focus-visible {
    background: @accent_bg_color;
    color: @accent_fg_color;
    outline: none;
}
.scrub-preview {
    padding: 8px;
    border-radius: 12px;
}
.scrub-frame { border-radius: 8px; }
.legend {
    padding: 6px 14px;
    border-radius: 999px;
    font-size: 0.9em;
    background: @popover_bg_color;
    color: @popover_fg_color;
    box-shadow: 0 2px 8px alpha(black, 0.35);
}
.queue-moving {
    background: alpha(@accent_bg_color, 0.35);
    outline: 3px solid @accent_color;
    outline-offset: -3px;
}
.legend-key {
    min-width: 22px;
    min-height: 20px;
    padding: 0 6px;
    border-radius: 6px;
    background: alpha(currentColor, 0.18);
    font-weight: bold;
    font-size: 0.85em;
}
.volume-osd {
    padding: 12px 18px;
    border-radius: 999px;
}
.player-notice {
    padding: 10px 16px;
    border-radius: 14px;
}
.player-notice.brief {
    border-radius: 999px;
}
.up-next {
    padding: 12px;
    border-radius: 14px;
}
.skip-button {
    padding: 10px 22px;
    font-weight: bold;
}
button.osd-button.large-button {
    min-width: 44px;
    min-height: 44px;
}
.svp-active { color: @success_color; }
.svp-waiting { color: @warning_color; }
.svp-missing { color: @error_color; }
.shaders-active { color: @success_color; }
/* SVP's on/off shows in its colour, like the Shaders button: no pressed
   background. */
button.svp-toggle:checked { background: none; }
button.svp-toggle:checked:hover { background: alpha(currentColor, 0.07); }
.person-card { border-radius: 999px; }
.art-placeholder { opacity: 0.45; }
.category-tile { border-radius: 14px; }
.tile-shade {
    background: linear-gradient(to top, rgba(0, 0, 0, 0.85), rgba(0, 0, 0, 0) 70%);
}
.tile-name {
    color: white;
    font-weight: 800;
    font-size: 1.35em;
}
.tile-count { color: rgba(255, 255, 255, 0.75); }
flowboxchild:focus-visible .category-tile { outline: 3px solid @accent_color; outline-offset: 2px; }
/* Controller/keyboard focus: a solid accent ring, easy to spot from the couch. */
button:focus-visible { outline: 3px solid @accent_color; outline-offset: 1px; }
.card-button:focus-visible { outline: none; }
/* Grid cells draw their own focus box around the whole card; the ring on
   the artwork (below) is the one to show. */
gridview > child:focus-visible,
flowboxchild:focus-visible {
    outline: none;
    background: none;
}
.card-button:focus-visible .card,
gridview > child:focus-visible .card {
    outline: 4px solid @accent_color;
    outline-offset: -4px;
}
.card-button:focus-visible .card-title,
gridview > child:focus-visible .card-title { color: @accent_color; }
row:focus:focus-visible,
row.entry:focus-visible { outline: 3px solid @accent_color; outline-offset: -3px; }
switch:focus:focus-visible { outline: 3px solid @accent_color; outline-offset: 2px; }
/* Player controls mode (controller on the OSD bar): the focused button is
   filled and ringed, unmistakable over any picture. */
.player-bar.controls-mode button.osd-button:focus-visible {
    background: @accent_bg_color;
    color: @accent_fg_color;
    outline: 3px solid @accent_fg_color;
    outline-offset: 2px;
}
/* Menus (player options, card menus): the highlighted choice stands out
   from video behind the popover, not just a faint tint. */
popover.menu modelbutton:hover,
popover.menu modelbutton:focus-visible,
popover modelbutton:focus-visible {
    background: @accent_bg_color;
    color: @accent_fg_color;
}
/* Controller in use: a pointer resting where a menu opened must not tint a
   row that isn't the one with the focus ring. */
window.pad-mode popover button.flat:hover:not(:focus-visible),
window.pad-mode popover modelbutton:hover:not(:focus-visible),
window.pad-mode .player-menu button.flat:hover:not(:focus-visible),
window.pad-mode button.menu-row:hover:not(:focus-visible) {
    background: transparent;
    color: @popover_fg_color;
}
.watched-mark {
    background: @success_color;
    color: @window_bg_color;
    border-radius: 999px;
    padding: 2px;
    -gtk-icon-size: 10px;
}
/* Downloaded: a badge on the artwork and a green button on the page. */
.download-badge {
    background: rgba(0, 0, 0, 0.7);
    color: @success_color;
    border-radius: 999px;
    padding: 4px;
    -gtk-icon-size: 12px;
}
button.downloaded {
    background: @success_color;
    color: @window_bg_color;
}
.unplayed-count {
    color: @accent_color;
    font-weight: bold;
}
";

struct State {
    stack: gtk::Stack,
    toasts: adw::ToastOverlay,
    login: RefCell<Option<LoginPage>>,
    ui: RefCell<Option<Ui>>,
    player: Player,
    player_page: PlayerPage,
    legend: super::legend::Legend,
    window: glib::WeakRef<adw::ApplicationWindow>,
}

impl State {
    /// Re-reads the controller legend for what's on screen.
    fn refresh_legend(&self) {
        if let Some(window) = self.window.upgrade() {
            self.legend.update(&window, self.ui.borrow().as_ref());
        }
    }
}

/// Shows the window. SVP Manager starts with the app (when auto-start is
/// on), so it's up before the first video. In Game Mode, gamescope gives
/// focus to whichever window maps last, so if SVP Manager has to start,
/// ours waits until it's up and then opens on top.
pub fn present(window: &adw::ApplicationWindow) {
    let frame_gen = Settings::load().unwrap_or_default().frame_gen;
    let wanted = frame_gen.default_backend == crate::config::FrameGenBackend::Svp
        && frame_gen.auto_start_svp()
        && crate::svp::installed();
    if !wanted || crate::svp::manager_running() {
        window.present();
        return;
    }
    crate::svp::ensure_running();
    if !crate::gamescope::detected() {
        window.present();
        return;
    }
    let started = std::time::Instant::now();
    let running_since = std::cell::Cell::new(None::<std::time::Instant>);
    let window = window.downgrade();
    glib::timeout_add_local(SVP_POLL, move || {
        let Some(window) = window.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if running_since.get().is_none() && crate::svp::manager_running() {
            running_since.set(Some(std::time::Instant::now()));
        }
        let settled = running_since
            .get()
            .is_some_and(|at| at.elapsed() >= SVP_SETTLE);
        if settled || started.elapsed() >= SVP_WAIT_MAX {
            window.present();
            return glib::ControlFlow::Break;
        }
        glib::ControlFlow::Continue
    });
}

thread_local! {
    /// The window a termination signal closes (main thread only).
    static SHUTDOWN_WINDOW: RefCell<glib::WeakRef<adw::ApplicationWindow>> =
        RefCell::new(glib::WeakRef::new());
}

/// Quits the app the normal way (final playback report, SVP Manager
/// stopped). An open dialog would swallow the close request (libadwaita
/// closes the dialog instead), so it goes first.
pub fn shut_down(window: &gtk::Window) {
    // Notifications come back even if the player never got to close.
    #[cfg(target_os = "linux")]
    crate::dnd::release_blocking();
    // Every open dialog (About over Preferences, say): one left open keeps
    // the window from closing.
    if let Some(app_window) = window.downcast_ref::<adw::ApplicationWindow>() {
        for _ in 0..16 {
            let Some(dialog) = app_window.visible_dialog() else {
                break;
            };
            dialog.force_close();
        }
    }
    window.close();
}

/// After a termination signal, the longest a clean shutdown may take.
const SHUTDOWN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);
/// When the termination signal came: the quit sync only gets what is left of the deadline.
static SIGNALLED_AT: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Steam's "Exit game", a logout or Ctrl+C: shut down as if the window
/// were closed (final playback report, SVP Manager stopped).
pub(super) fn install_shutdown_handler(window: &adw::ApplicationWindow) {
    SHUTDOWN_WINDOW.with(|slot| slot.replace(window.downgrade()));
    spawn_detached(async {
        if !termination_requested().await {
            return;
        }
        let _ = SIGNALLED_AT.set(std::time::Instant::now());
        tracing::info!("termination signal: shutting down");
        glib::MainContext::default().invoke(|| {
            if let Some(window) = SHUTDOWN_WINDOW.with(|slot| slot.borrow().upgrade()) {
                shut_down(window.upcast_ref());
            }
        });
        // The signal no longer kills us by default: if shutdown hangs,
        // don't outlive the request.
        tokio::time::sleep(SHUTDOWN_DEADLINE).await;
        tracing::warn!("shutdown took too long; exiting");
        std::process::exit(0);
    });
}

/// Resolves when the first of `futures` does.
async fn futures_select_any<F: std::future::Future + Unpin>(futures: impl Iterator<Item = F>) {
    let mut futures: Vec<F> = futures.collect();
    std::future::poll_fn(move |cx| {
        for future in &mut futures {
            if std::pin::Pin::new(future).poll(cx).is_ready() {
                return std::task::Poll::Ready(());
            }
        }
        std::task::Poll::Pending
    })
    .await;
}

/// Waits for SIGTERM, SIGINT or SIGHUP; false if none can be listened for.
#[cfg(unix)]
async fn termination_requested() -> bool {
    use tokio::signal::unix::{SignalKind, signal};
    let kinds = [
        SignalKind::terminate(),
        SignalKind::interrupt(),
        SignalKind::hangup(),
    ];
    let mut streams: Vec<_> = kinds.into_iter().filter_map(|k| signal(k).ok()).collect();
    if streams.is_empty() {
        return false;
    }
    futures_select_any(streams.iter_mut().map(|s| Box::pin(s.recv()))).await;
    true
}

/// Waits for Ctrl+C, the console closing, a logoff or a shutdown.
#[cfg(windows)]
async fn termination_requested() -> bool {
    use tokio::signal::windows;
    let (Ok(mut c), Ok(mut close), Ok(mut logoff), Ok(mut shutdown)) = (
        windows::ctrl_c(),
        windows::ctrl_close(),
        windows::ctrl_logoff(),
        windows::ctrl_shutdown(),
    ) else {
        return false;
    };
    let waits: [std::pin::Pin<Box<dyn std::future::Future<Output = Option<()>> + Send + '_>>; 4] = [
        Box::pin(c.recv()),
        Box::pin(close.recv()),
        Box::pin(logoff.recv()),
        Box::pin(shutdown.recv()),
    ];
    futures_select_any(waits.into_iter()).await;
    true
}

/// Pointer movement (px) below this is noise, not someone using the mouse.
const POINTER_JITTER: f64 = 4.0;

fn pointer_used(state: &State) {
    super::legend::mouse_used();
    if state.legend.is_in_use() {
        state.legend.set_in_use(false);
        state.refresh_legend();
    }
    if state
        .ui
        .borrow()
        .as_ref()
        .is_some_and(|ui| ui.player_visible())
    {
        state.player_page.refresh_hints();
    }
}

const POINTER_USE_KEY: &str = "embyclientplus-pointer-use";

/// Mouse or touch input over `widget` (the window, or an open dialog: the
/// window's own controllers get no pointer events while one is open) hides
/// the legend until the controller is used again. Motion events also come
/// without the pointer moving (layout changes), so only real movement counts.
fn watch_pointer_use(widget: &gtk::Widget, state: &Rc<State>) {
    // SAFETY: this key is only ever stored and read as `()`.
    if unsafe { widget.data::<()>(POINTER_USE_KEY) }.is_some() {
        return;
    }
    // SAFETY: see above.
    unsafe { widget.set_data(POINTER_USE_KEY, ()) };
    let pointer_moved = gtk::EventControllerMotion::new();
    pointer_moved.set_propagation_phase(gtk::PropagationPhase::Capture);
    let last_position = std::cell::Cell::new(None::<(f64, f64)>);
    pointer_moved.connect_motion({
        let state = Rc::downgrade(state);
        move |_, x, y| {
            let moved = last_position
                .replace(Some((x, y)))
                .is_some_and(|(px, py)| (x - px).abs() + (y - py).abs() > POINTER_JITTER);
            if moved && let Some(state) = state.upgrade() {
                pointer_used(&state);
            }
        }
    });
    widget.add_controller(pointer_moved);
    let clicked = gtk::GestureClick::new();
    clicked.set_button(0);
    clicked.set_propagation_phase(gtk::PropagationPhase::Capture);
    clicked.connect_pressed({
        let state = Rc::downgrade(state);
        move |_, _, _, _| {
            if let Some(state) = state.upgrade() {
                pointer_used(&state);
            }
        }
    });
    widget.add_controller(clicked);
}

const SVP_POLL: std::time::Duration = std::time::Duration::from_millis(250);
/// How long SVP Manager gets to open its window after its process appears.
const SVP_SETTLE: std::time::Duration = std::time::Duration::from_secs(3);
/// Never keep the app hidden longer than this.
const SVP_WAIT_MAX: std::time::Duration = std::time::Duration::from_secs(10);

pub fn build(app: &adw::Application, player: Player) -> adw::ApplicationWindow {
    load_css();
    images::prune_disk_cache();
    crate::emby::browse::set_image_quality(
        crate::config::Settings::load()
            .unwrap_or_default()
            .storage
            .image_quality,
    );
    let stack = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .build();
    let toasts = adw::ToastOverlay::new();
    let legend = super::legend::Legend::new();
    let content = gtk::Overlay::builder().child(&stack).build();
    content.add_overlay(legend.widget());
    toasts.set_child(Some(&content));
    let window_settings = Settings::load().unwrap_or_default().window;
    super::legend::init_last_input(window_settings.last_input);
    if window_settings.last_input == crate::config::InputKind::Gamepad
        && crate::controller::connected().is_some()
    {
        legend.set_in_use(true);
    }
    apply_theme(window_settings.theme);
    super::apply_ui_scale(window_settings.ui_scale);
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title(crate::APP_NAME)
        .default_width(window_settings.width.max(640))
        .default_height(window_settings.height.max(400))
        .content(&toasts)
        .build();

    // The window gets a real size first (above), so a cold-launch
    // fullscreen in gamescope doesn't fall back to 800×600.
    if window_settings.start_fullscreen(crate::gamescope::detected()) {
        window.connect_map(|window| window.fullscreen());
    }
    crate::gamescope::keep_keyboard_focus(&window);

    let settings = Settings::update(|settings| {
        settings.server.ensure_device_id();
    })
    .unwrap_or_else(|e| {
        tracing::warn!("settings unreadable, using defaults: {e:#}");
        let mut settings = Settings::default();
        settings.server.ensure_device_id();
        settings
    });

    let state = Rc::new(State {
        stack,
        toasts,
        login: RefCell::new(None),
        ui: RefCell::new(None),
        player,
        player_page: PlayerPage::new(player),
        legend,
        window: window.downgrade(),
    });

    match stored_session(&settings) {
        Some(session) => show_main(&state, session),
        None => show_login(&state, None),
    }

    super::updates::check_on_startup(&state.toasts);

    // Controller presses go to whatever is on screen.
    crate::controller::start({
        let accepts = super::gamepad::input_gate(&window);
        let state = Rc::downgrade(&state);
        let window = window.downgrade();
        move |pad, repeat| {
            if !accepts() {
                return;
            }
            if let (Some(state), Some(window)) = (state.upgrade(), window.upgrade()) {
                let ui = state.ui.borrow().clone();
                // First, so what the press shows (the OSD) knows it.
                state.legend.set_in_use(true);
                super::gamepad::handle(&window, ui.as_ref(), pad, repeat);
                state.refresh_legend();
                if ui.as_ref().is_some_and(|ui| ui.player_visible()) {
                    state.player_page.refresh_hints();
                }
            }
        }
    });

    // The right stick scrubs in the player and scrolls everywhere else.
    // Whichever isn't in use is told it was let go, so neither keeps running.
    crate::controller::on_right_stick({
        let accepts = super::gamepad::input_gate(&window);
        let state = Rc::downgrade(&state);
        let window = window.downgrade();
        move |x, y| {
            let (Some(state), Some(window)) = (state.upgrade(), window.upgrade()) else {
                return;
            };
            // In the background the stick counts as let go, so nothing keeps running.
            let (x, y) = if accepts() { (x, y) } else { (0.0, 0.0) };
            let ui = state.ui.borrow().clone();
            let in_player = ui.as_ref().is_some_and(|ui| {
                ui.player_visible()
                    && window.visible_dialog().is_none()
                    && !ui.player_page().menu_open()
            });
            if let Some(ui) = &ui {
                ui.player_page()
                    .scrub_stick(if in_player { x } else { 0.0 });
            }
            let (x, y) = if in_player { (0.0, 0.0) } else { (x, y) };
            super::stick_scroll::set(&window, x, y);
        }
    });
    super::gamepad::track_focus(&window);
    install_shutdown_handler(&window);
    // The legend follows the controller, the mapping and open dialogs.
    crate::controller::on_change({
        let state = Rc::downgrade(&state);
        move || {
            if let Some(state) = state.upgrade() {
                state.refresh_legend();
                if state
                    .ui
                    .borrow()
                    .as_ref()
                    .is_some_and(|ui| ui.player_visible())
                {
                    state.player_page.refresh_hints();
                }
            }
        }
    });
    watch_pointer_use(window.upcast_ref(), &state);
    super::drag_scroll::attach(&window);
    attach_search_key(&window, &state);
    window.connect_visible_dialog_notify({
        let state = Rc::downgrade(&state);
        move |window| {
            if let Some(state) = state.upgrade() {
                if let Some(dialog) = window.visible_dialog() {
                    watch_pointer_use(dialog.upcast_ref(), &state);
                }
                state.refresh_legend();
                if state
                    .ui
                    .borrow()
                    .as_ref()
                    .is_some_and(|ui| ui.player_visible())
                {
                    state.player_page.refresh_hints();
                }
            }
        }
    });
    window.connect_close_request({
        let state = state.clone();
        move |window| {
            // The flush started by the stop below gives way to the quit sync.
            crate::tracking::tracker::get().begin_quit();
            if let Some(ui) = state.ui.borrow().as_ref() {
                ui.stop_playback_and_wait();
            }
            // The player page's hidden handler may never run on close.
            #[cfg(target_os = "linux")]
            crate::dnd::release_blocking();
            // SVP Manager learns right away that we're gone (closing the
            // socket and dropping its connection), rather than whenever the
            // process finally exits.
            if let Err(e) = player.set_svp(&crate::playback::svp_socket(), false) {
                tracing::warn!("{e:#}");
            }
            if let Err(e) = player.quit() {
                tracing::warn!("{e:#}");
            }
            crate::svp::stop_started();
            // Queued tracking updates go out with the window already hidden; after a
            // termination signal only within what is left of its deadline.
            window.set_visible(false);
            gtk::prelude::WidgetExt::display(window).flush();
            let since_signal = SIGNALLED_AT.get().map(std::time::Instant::elapsed);
            crate::tracking::tracker::get().flush_on_quit(crate::tracking::tracker::quit_budget(
                since_signal,
                SHUTDOWN_DEADLINE,
            ));
            glib::Propagation::Proceed
        }
    });
    window
}

/// The session saved by the last login, if its token is still stored.
fn stored_session(settings: &Settings) -> Option<Session> {
    let server = &settings.server;
    if server.url.is_empty() || server.user_id.is_empty() {
        return None;
    }
    let token = match auth::get_token(&server.url) {
        Ok(Some(token)) => token,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!("could not read the stored token: {e:#}");
            return None;
        }
    };
    let client = EmbyClient::new(&server.url, &server.device_id).with_token(token);
    Some(Session {
        client: Arc::new(client),
        user_id: server.user_id.clone(),
        server_id: server.server_id.clone(),
    })
}

fn show_main(state: &Rc<State>, mut session: Session) {
    // The account's settings apply from now on: its saved copy at once,
    // then the server's.
    let mut server = Settings::load().unwrap_or_default().server;
    if server.server_id.is_none() && !server.url.is_empty() {
        // Settings from before the server's id was saved: ask once (briefly,
        // the server may be offline), else its address stands in.
        let url = server.url.clone();
        block_on_timeout(
            async move { crate::emby::auth::learn_server_version(&url).await },
            std::time::Duration::from_secs(2),
        );
        server = Settings::load().unwrap_or_default().server;
    }
    session.server_id = server.server_id.clone();
    crate::account::sign_in(
        server.server_id.as_deref().unwrap_or_default(),
        &server.url,
        &session.user_id,
    );
    {
        let (client, user_id) = (session.client.clone(), session.user_id.clone());
        spawn_detached(async move {
            match client.user(&user_id).await {
                Ok(user) => crate::account::refreshed(&user_id, user),
                Err(e) => tracing::warn!("account settings: {e:#}"),
            }
        });
    }
    let weak = Rc::downgrade(state);
    let ui = Ui::new(
        session,
        state.toasts.clone(),
        state.player,
        state.player_page.clone(),
        move |expired| {
            if let Some(state) = weak.upgrade() {
                // Defer: this runs inside a callback of the Ui being torn down.
                glib::idle_add_local_once(move || logout(&state, expired));
            }
        },
    );
    replace_child(&state.stack, "main", ui.widget());
    state.stack.set_visible_child_name("main");
    // Pages (and the player) come and go: the legend's hints change too.
    ui.nav().connect_visible_page_notify({
        let state = Rc::downgrade(state);
        move |_| {
            if let Some(state) = state.upgrade() {
                state.refresh_legend();
                let ui = state.ui.borrow().clone();
                if let Some(ui) = ui.filter(|ui| !ui.player_visible()) {
                    ui.live().player_closed(&ui);
                }
                if state
                    .ui
                    .borrow()
                    .as_ref()
                    .is_some_and(|ui| ui.player_visible())
                {
                    state.player_page.refresh_hints();
                }
            }
        }
    });
    // ...and so do the music panel opening and the music bar appearing.
    let sheet = ui.widget();
    for property in ["open", "bottom-bar"] {
        let state = Rc::downgrade(state);
        sheet.connect_notify_local(Some(property), move |_, _| {
            if let Some(state) = state.upgrade() {
                state.refresh_legend();
                if state
                    .ui
                    .borrow()
                    .as_ref()
                    .is_some_and(|ui| ui.player_visible())
                {
                    state.player_page.refresh_hints();
                }
            }
        });
    }
    ui.start_auto_downloads();
    state.ui.replace(Some(ui));
    state.refresh_legend();
    state.login.replace(None);
    if let Some(child) = state.stack.child_by_name("login") {
        state.stack.remove(&child);
    }
}

fn show_login(state: &Rc<State>, error: Option<&str>) {
    let mut settings = Settings::load().unwrap_or_default();
    // Never log in with an empty DeviceId: when the settings file can't be
    // read, Emby took `DeviceId=""` as matching every device and signed out
    // all of the user's sessions (2026-10-28).
    settings.server.ensure_device_id();
    let device_id = settings.server.device_id.clone();
    let weak = Rc::downgrade(state);
    let login = LoginPage::new(device_id, move |logged_in| {
        if let Some(state) = weak.upgrade() {
            on_logged_in(&state, logged_in);
        }
    });
    login.prefill(&settings.server.url, &settings.server.username);
    if let Some(error) = error {
        login.show_error(error);
    }
    replace_child(&state.stack, "login", login.widget());
    state.stack.set_visible_child_name("login");
    state.login.replace(Some(login));
}

fn on_logged_in(state: &Rc<State>, logged_in: LoggedIn) {
    if let Err(e) = auth::store_token(&logged_in.server_url, &logged_in.token) {
        tracing::warn!("could not store the token, next launch will ask again: {e:#}");
    }
    let user_id = logged_in.user_id.clone();
    if let Err(e) = Settings::update(|settings| {
        settings.server.url = logged_in.server_url;
        settings.server.server_id = Some(logged_in.server_id).filter(|id| !id.is_empty());
        settings.server.user_id = user_id;
        settings.server.username = logged_in.username;
    }) {
        tracing::warn!("{e:#}");
    }
    show_main(
        state,
        Session {
            client: Arc::new(logged_in.client),
            user_id: logged_in.user_id,
            server_id: None,
        },
    );
}

/// Back to the login form. `expired` means the server rejected the token,
/// so there's no server session left to end.
fn logout(state: &Rc<State>, expired: bool) {
    let Some(ui) = state.ui.take() else { return };
    ui.stop_playback();
    ui.live().stop();
    crate::ui::downloads::sign_out(&ui);
    crate::account::sign_out();
    if !expired {
        let client = ui.client();
        spawn_detached(async move {
            if let Err(e) = client.logout().await {
                tracing::debug!("server logout failed: {e:#}");
            }
        });
    }
    let url = Settings::load().unwrap_or_default().server.url;
    if let Err(e) = auth::delete_token(&url) {
        tracing::warn!("{e:#}");
    }
    if let Err(e) = Settings::update(|settings| settings.server.user_id.clear()) {
        tracing::warn!("{e:#}");
    }
    images::clear_cache();
    show_login(
        state,
        expired.then_some("Your session expired, please sign in again"),
    );
    if let Some(child) = state.stack.child_by_name("main") {
        state.stack.remove(&child);
    }
}

/// Whether the app keeps the whole window fullscreen (the Fullscreen
/// setting, for here), so the player never shrinks it.
pub fn fullscreen_locked() -> bool {
    Settings::load()
        .unwrap_or_default()
        .window
        .start_fullscreen(crate::gamescope::detected())
}

fn replace_child(stack: &gtk::Stack, name: &str, child: &impl IsA<gtk::Widget>) {
    if let Some(old) = stack.child_by_name(name) {
        stack.remove(&old);
    }
    stack.add_named(child, Some(name));
}

/// Applies the colour scheme from Preferences.
pub fn apply_theme(theme: crate::config::Theme) {
    let scheme = match theme {
        crate::config::Theme::System => adw::ColorScheme::Default,
        crate::config::Theme::Light => adw::ColorScheme::ForceLight,
        crate::config::Theme::Dark => adw::ColorScheme::ForceDark,
    };
    adw::StyleManager::default().set_color_scheme(scheme);
}

pub(super) fn load_css() {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(CSS);
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

/// The Search shortcut (Preferences → Keyboard) on every browsing page. On
/// the window in the capture phase, like the player's keys, so it works
/// wherever the focus is; the player keeps its own keys.
fn attach_search_key(window: &adw::ApplicationWindow, state: &Rc<State>) {
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let state = Rc::downgrade(state);
        let window = window.downgrade();
        move |_, key, _, modifiers| {
            let (Some(state), Some(window)) = (state.upgrade(), window.upgrade()) else {
                return glib::Propagation::Proceed;
            };
            let Some(name) = crate::keys::key_press_name(key, modifiers) else {
                return glib::Propagation::Proceed;
            };
            super::legend::keyboard_used();
            if state.legend.is_in_use() {
                state.legend.set_in_use(false);
                state.refresh_legend();
            }
            if crate::keys::bindings().action_for(&name) != Some(crate::keys::KeyAction::Search) {
                return glib::Propagation::Proceed;
            }
            let ui = state.ui.borrow().clone();
            let Some(ui) = ui.filter(|ui| !ui.player_visible()) else {
                return glib::Propagation::Proceed;
            };
            if window.visible_dialog().is_some() {
                return glib::Propagation::Proceed;
            }
            // A bare key is the user typing; only a Ctrl/Alt/Super combo
            // may fire from inside a text field.
            let typing = gtk::prelude::GtkWindowExt::focus(&window)
                .is_some_and(|focus| focus.is::<gtk::Editable>() || focus.is::<gtk::TextView>());
            if typing && !name.starts_with('<') {
                return glib::Propagation::Proceed;
            }
            super::legend::keyboard_used();
            // The legend doesn't follow focus changes: refresh it once the
            // field has the focus.
            let state = Rc::downgrade(&state);
            ui.start_search(move || {
                if let Some(state) = state.upgrade() {
                    state.refresh_legend();
                }
            });
            glib::Propagation::Stop
        }
    });
    window.add_controller(keys);
}
