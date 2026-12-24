//! Preferences → Tracking: log in to MyAnimeList, AniList, Kitsu and Trakt,
//! switch each on or off, the Trakt Client ID and the "Also sync unwatched" option,
//! and the one-time "Sync whole library to Trakt" button.

use std::rc::Rc;
use std::sync::atomic::Ordering;

use adw::prelude::*;
use gtk::glib;

use crate::config::{NumberingRefresh, Settings, TrackingSettings};
use crate::runtime::spawn_tokio_checked;
use crate::tracking::tracker;
use crate::tracking::{Account, LoginInput, ServiceId, oauth, trakt};

pub fn page(_parent: &gtk::Widget) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("Tracking")
        .icon_name(crate::ui::icons::WATCHED)
        .build();
    let settings = Settings::load().unwrap_or_default();

    let services = adw::PreferencesGroup::builder()
        .title("Services")
        .description(
            "Finishing an episode (90 %) or marking it watched updates your lists, also for \
             downloads watched offline. Anime are matched through AniBridge; Trakt uses the \
             episode's own IDs.",
        )
        .build();
    let mut trakt_row = None;
    for id in ServiceId::ALL {
        let row = adw::ActionRow::builder().title(id.label()).build();
        let suffix = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .valign(gtk::Align::Center)
            .build();
        attach_vertical_row_step(&suffix);
        row.add_suffix(&suffix);
        refresh_row(&row, &suffix, id);
        services.add(&row);
        if id == ServiceId::Trakt {
            trakt_row = Some((row.clone(), suffix.clone()));
        }
    }
    page.add(&services);

    let trakt_group = adw::PreferencesGroup::builder()
        .title("Trakt")
        .description(
            "Trakt needs a Client ID from your own free API app (trakt.tv → Settings → Your API \
             Apps).",
        )
        .build();
    trakt_group.set_header_suffix(Some(
        &gtk::LinkButton::builder()
            .label("Guide")
            .uri("https://github.com/krakerz/EmbyClientPlus#trakt-use-your-own-client-id")
            .valign(gtk::Align::Center)
            .build(),
    ));
    let client_id = adw::EntryRow::builder()
        .title("Client ID")
        .text(&settings.tracking.trakt_client_id)
        .show_apply_button(true)
        .build();
    if let Some((row, suffix)) = trakt_row {
        let (row, suffix) = (row.downgrade(), suffix.downgrade());
        client_id.connect_apply(move |entry| {
            let id = entry.text().trim().to_string();
            if id == trakt::client_id().unwrap_or_default() {
                return;
            }
            super::preferences::save(|s| s.tracking.trakt_client_id = id.clone());
            trakt::set_client_id(&id);
            let (Some(row), Some(suffix)) = (row.upgrade(), suffix.upgrade()) else {
                return;
            };
            // Tokens belong to the Client ID they were made with.
            if tracker::get().service(ServiceId::Trakt).is_logged_in() {
                log_out_of(ServiceId::Trakt, &row, &suffix);
            } else {
                refresh_row(&row, &suffix, ServiceId::Trakt);
            }
        });
    }
    trakt_group.add(&client_id);
    let live = adw::SwitchRow::builder()
        .title("Show 'watching now' on Trakt")
        .subtitle("Sends a request on every play and pause. Off saves Trakt's limited requests.")
        .active(settings.tracking.trakt_live)
        .build();
    live.connect_active_notify(|row| {
        let value = row.is_active();
        super::preferences::save(|s| s.tracking.trakt_live = value);
    });
    trakt_group.add(&live);
    let sync_minutes = adw::ComboRow::builder()
        .title("Send updates")
        .subtitle("Watched episodes wait in a queue and go to Trakt together.")
        .model(&gtk::StringList::new(&[
            "Every 5 minutes",
            "Every 15 minutes",
            "Every 30 minutes",
            "Every 60 minutes",
            "Only when quitting",
        ]))
        .selected(
            SYNC_MINUTES
                .iter()
                .position(|&m| m == settings.tracking.trakt_sync_minutes)
                .unwrap_or(1) as u32,
        )
        .build();
    sync_minutes.connect_selected_notify(|row| {
        let minutes = SYNC_MINUTES
            .get(row.selected() as usize)
            .copied()
            .unwrap_or(15);
        super::preferences::save(|s| s.tracking.trakt_sync_minutes = minutes);
    });
    trakt_group.add(&sync_minutes);
    let numbering_refresh = adw::ComboRow::builder()
        .title("Refresh episode numbering")
        .subtitle("Looks for newly aired episodes at startup so their Trakt chips match.")
        .model(&gtk::StringList::new(
            &NumberingRefresh::ALL.map(NumberingRefresh::label),
        ))
        .selected(
            NumberingRefresh::ALL
                .iter()
                .position(|&v| v == settings.tracking.trakt_numbering_refresh)
                .unwrap_or(0) as u32,
        )
        .build();
    numbering_refresh.connect_selected_notify(|row| {
        let value = NumberingRefresh::ALL
            .get(row.selected() as usize)
            .copied()
            .unwrap_or_default();
        super::preferences::save(|s| s.tracking.trakt_numbering_refresh = value);
    });
    trakt_group.add(&numbering_refresh);
    if tracker::get().service(ServiceId::Trakt).is_logged_in()
        && !tracker::get().library_first_sync_done()
    {
        trakt_group.add(&library_sync_row(&trakt_group));
    }
    page.add(&trakt_group);

    let options = adw::PreferencesGroup::builder().title("Options").build();
    let unwatched = adw::SwitchRow::builder()
        .title("Also sync unwatched")
        .subtitle(
            "Marking an episode unwatched lowers its progress on your lists and removes it from \
             Trakt's history. Off: unwatching changes nothing there.",
        )
        .active(settings.tracking.sync_unwatched)
        .build();
    unwatched.connect_active_notify(|row| {
        let value = row.is_active();
        super::preferences::save(|s| s.tracking.sync_unwatched = value);
    });
    options.add(&unwatched);
    page.add(&options);
    page
}

/// The "Send updates" choices, in the combo's order (0: only when quitting).
const SYNC_MINUTES: [u32; 5] = [5, 15, 30, 60, 0];

/// Keeps keyboard Up/Down inside a service row's suffix from detouring
/// sideways onto its sibling control when leaving the group's first/last row.
fn attach_vertical_row_step(suffix: &gtk::Box) {
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed(glib::clone!(
        #[weak]
        suffix,
        #[upgrade_or]
        glib::Propagation::Proceed,
        move |_, key, _, modifiers| {
            if modifiers.intersects(
                gtk::gdk::ModifierType::CONTROL_MASK
                    | gtk::gdk::ModifierType::ALT_MASK
                    | gtk::gdk::ModifierType::SUPER_MASK,
            ) {
                return glib::Propagation::Proceed;
            }
            let direction = match key {
                gtk::gdk::Key::Up | gtk::gdk::Key::KP_Up => gtk::DirectionType::Up,
                gtk::gdk::Key::Down | gtk::gdk::Key::KP_Down => gtk::DirectionType::Down,
                _ => return glib::Propagation::Proceed,
            };
            let Some(window) = suffix.root().and_downcast::<gtk::Window>() else {
                return glib::Propagation::Proceed;
            };
            let Some(focus) = gtk::prelude::GtkWindowExt::focus(&window) else {
                return glib::Propagation::Proceed;
            };
            let scope = window
                .downcast_ref::<adw::ApplicationWindow>()
                .and_then(|win| win.visible_dialog())
                .map(|dialog| dialog.upcast::<gtk::Widget>())
                .unwrap_or_else(|| window.clone().upcast());
            super::gamepad::child_focus_skip_same_row(&scope, &window, &focus, direction);
            glib::Propagation::Stop
        }
    ));
    suffix.add_controller(keys);
}

/// Shows the notice on the main window, like the update and sleep timer ones.
fn toast(message: &str) {
    tracker::toast(message);
}

fn set_enabled(tracking: &mut TrackingSettings, id: ServiceId, value: bool) {
    match id {
        ServiceId::Mal => tracking.mal = value,
        ServiceId::AniList => tracking.anilist = value,
        ServiceId::Kitsu => tracking.kitsu = value,
        ServiceId::Trakt => tracking.trakt = value,
    }
}

/// Rebuilds one service's row for its current login state.
fn refresh_row(row: &adw::ActionRow, suffix: &gtk::Box, id: ServiceId) {
    while let Some(child) = suffix.first_child() {
        suffix.remove(&child);
    }
    suffix.set_sensitive(true);
    row.set_activatable_widget(None::<&gtk::Widget>);
    let service = tracker::get().service(id);
    if let Some(account) = service.account().filter(|_| service.is_logged_in()) {
        row.set_subtitle(&glib::markup_escape_text(&format!(
            "Logged in as {}",
            account.name
        )));
        let enabled = id.enabled_in(&Settings::load().unwrap_or_default().tracking);
        let switch = gtk::Switch::builder()
            .valign(gtk::Align::Center)
            .active(enabled)
            .tooltip_text(format!("Sync to {}", id.label()))
            .build();
        switch.connect_active_notify(move |switch| {
            let value = switch.is_active();
            super::preferences::save(|s| set_enabled(&mut s.tracking, id, value));
            tracker::services_changed();
        });
        let log_out = gtk::Button::builder()
            .label("Log Out")
            .valign(gtk::Align::Center)
            .build();
        log_out.connect_clicked(glib::clone!(
            #[weak]
            row,
            #[weak]
            suffix,
            move |_| log_out_of(id, &row, &suffix)
        ));
        suffix.append(&switch);
        suffix.append(&log_out);
        // Keep the row non-focusable and non-activatable: with both a Switch
        // and a Log Out button in the suffix, activatable_widget(Some(&switch))
        // traps focus in GTK4, and leaving the row focusable adds a dead stop.
        row.set_focusable(false);
        row.set_activatable(false);
        return;
    }
    row.set_focusable(true);
    let log_in = gtk::Button::builder()
        .label("Log In")
        .valign(gtk::Align::Center)
        .build();
    suffix.append(&log_in);
    if id == ServiceId::Trakt && trakt::client_id().is_err() {
        row.set_subtitle("Add your Client ID below first");
        log_in.set_sensitive(false);
        return;
    }
    if id.needs_browser() && crate::gamescope::detected() {
        row.set_subtitle(if crate::auth::tokens_shared_across_modes() {
            "Log in from Desktop Mode; it carries over"
        } else {
            "Log in from Desktop Mode"
        });
        log_in.set_sensitive(false);
        return;
    }
    row.set_subtitle("Not logged in");
    log_in.connect_clicked(glib::clone!(
        #[weak]
        row,
        #[weak]
        suffix,
        move |button| log_in_to(id, button, &row, &suffix)
    ));
    row.set_activatable_widget(Some(&log_in));
}

/// The one-time "sync everything already played" row. It goes away for good
/// once a run has finished without stopping early.
fn library_sync_row(group: &adw::PreferencesGroup) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title("Sync whole library to Trakt")
        .subtitle(
            "One-time: adds everything already played on this Emby server to your Trakt \
             history. Afterwards new plays sync automatically.",
        )
        .build();
    let button = gtk::Button::builder()
        .label("Sync")
        .valign(gtk::Align::Center)
        // Single focus stop on the row so controller navigation steps cleanly past it.
        .focusable(false)
        .build();
    row.add_suffix(&button);
    row.set_activatable(true);
    row.connect_activated(glib::clone!(
        #[weak]
        button,
        move |_| {
            if button.is_sensitive() {
                button.emit_clicked();
            }
        }
    ));
    button.connect_clicked(glib::clone!(
        #[weak]
        row,
        #[weak]
        group,
        move |button| {
            button.set_sensitive(false);
            let weak_row = row.downgrade();
            let ticker =
                glib::timeout_add_local(std::time::Duration::from_millis(500), move || {
                    let Some(row) = weak_row.upgrade() else {
                        return glib::ControlFlow::Break;
                    };
                    let progress = tracker::get().library_progress();
                    if !progress.is_empty() {
                        row.set_subtitle(&glib::markup_escape_text(&progress));
                    }
                    glib::ControlFlow::Continue
                });
            let (row, group, button) = (row.downgrade(), group.downgrade(), button.downgrade());
            glib::spawn_future_local(async move {
                let result =
                    spawn_tokio_checked(async move { tracker::get().sync_library_now().await })
                        .await
                        .and_then(|result| result);
                let (Some(row), Some(group), Some(button)) =
                    (row.upgrade(), group.upgrade(), button.upgrade())
                else {
                    return;
                };
                ticker.remove();
                match result {
                    Ok(report) => {
                        row.set_subtitle(&glib::markup_escape_text(&report.summary()));
                        if report.stopped.is_some() {
                            button.set_label("Continue");
                        }
                    }
                    Err(e) => row.set_subtitle(&glib::markup_escape_text(&e.to_string())),
                }
                button.set_sensitive(true);
                if tracker::get().library_first_sync_done() {
                    // Hand the (gamepad) focus to the row above before this
                    // one goes, so it isn't lost with it.
                    let focused = row
                        .root()
                        .and_then(|root| root.focus())
                        .is_some_and(|f| f == row || f.is_ancestor(&row));
                    if focused && let Some(prev) = row.prev_sibling() {
                        prev.grab_focus();
                    }
                    group.remove(&row);
                }
            });
        }
    ));
    row
}

fn log_out_of(id: ServiceId, row: &adw::ActionRow, suffix: &gtk::Box) {
    suffix.set_sensitive(false);
    let (row, suffix) = (row.downgrade(), suffix.downgrade());
    glib::spawn_future_local(async move {
        let result = spawn_tokio_checked(async move { tracker::get().service(id).logout().await })
            .await
            .and_then(|result| result);
        tracker::services_changed();
        let (Some(row), Some(suffix)) = (row.upgrade(), suffix.upgrade()) else {
            return;
        };
        match result {
            Ok(()) => toast(&format!("Logged out of {}", id.label())),
            Err(e) => toast(&format!("Could not log out of {}: {e}", id.label())),
        }
        refresh_row(&row, &suffix, id);
    });
}

fn log_in_to(id: ServiceId, button: &gtk::Button, row: &adw::ActionRow, suffix: &gtk::Box) {
    match id {
        ServiceId::Mal | ServiceId::AniList => {
            row.set_subtitle("Waiting for the browser…");
            suffix.set_sensitive(false);
            run_login(id, LoginInput::Browser, row, suffix);
        }
        ServiceId::Kitsu => ask_kitsu(button, row, suffix),
        ServiceId::Trakt => ask_trakt(button, row, suffix),
    }
}

/// Runs a login on tokio, then reports it and rebuilds the row.
fn run_login(id: ServiceId, input: LoginInput, row: &adw::ActionRow, suffix: &gtk::Box) {
    let (row, suffix) = (row.downgrade(), suffix.downgrade());
    glib::spawn_future_local(async move {
        let result =
            spawn_tokio_checked(async move { tracker::get().service(id).login(input).await })
                .await
                .and_then(|result| result);
        let (Some(row), Some(suffix)) = (row.upgrade(), suffix.upgrade()) else {
            return;
        };
        finish_login(id, result, &row, &suffix);
    });
}

fn finish_login(
    id: ServiceId,
    result: anyhow::Result<Account>,
    row: &adw::ActionRow,
    suffix: &gtk::Box,
) {
    tracker::services_changed();
    match result {
        Ok(account) => toast(&format!("Logged in to {} as {}", id.label(), account.name)),
        Err(e) => toast(&format!("{} login failed: {e}", id.label())),
    }
    refresh_row(row, suffix, id);
}

/// Log In is enabled once both Kitsu fields are filled.
fn update_ready(user: &adw::EntryRow, password: &adw::PasswordEntryRow, log_in: &adw::ButtonRow) {
    log_in.set_sensitive(!user.text().trim().is_empty() && !password.text().is_empty());
}

/// Kitsu takes a password; it's sent once and never stored.
fn ask_kitsu(anchor: &gtk::Button, row: &adw::ActionRow, suffix: &gtk::Box) {
    let user = adw::EntryRow::builder().title("Email or username").build();
    let password = adw::PasswordEntryRow::builder().title("Password").build();
    let fields = adw::PreferencesGroup::builder()
        .description("Your password is sent to Kitsu once and never stored.")
        .build();
    fields.add(&user);
    fields.add(&password);
    let log_in = super::action_row("Log In", "suggested-action");
    log_in.set_sensitive(false);
    let dialog = super::form_dialog(
        "Log in to Kitsu",
        &[&fields, &super::actions_group(&[&log_in])],
    );
    user.connect_changed(glib::clone!(
        #[weak]
        password,
        #[weak]
        log_in,
        move |user| update_ready(user, &password, &log_in)
    ));
    password.connect_changed(glib::clone!(
        #[weak]
        user,
        #[weak]
        log_in,
        move |password| update_ready(&user, password, &log_in)
    ));
    let apply = Rc::new(glib::clone!(
        #[weak]
        user,
        #[weak]
        password,
        #[weak]
        dialog,
        #[weak]
        row,
        #[weak]
        suffix,
        move || {
            let username = user.text().trim().to_string();
            let secret = password.text().to_string();
            if username.is_empty() || secret.is_empty() {
                return;
            }
            password.set_text("");
            row.set_subtitle("Logging in…");
            suffix.set_sensitive(false);
            run_login(
                ServiceId::Kitsu,
                LoginInput::Password {
                    username,
                    password: secret,
                },
                &row,
                &suffix,
            );
            dialog.close();
        }
    ));
    log_in.connect_activated({
        let apply = apply.clone();
        move |_| apply()
    });
    user.connect_entry_activated({
        let password = password.clone();
        move |_| {
            password.grab_focus();
        }
    });
    password.connect_entry_activated(move |_| apply());
    dialog.present(Some(anchor));
    user.grab_focus();
    // Match Search: send steam://open/keyboard once the dialog has settled so
    // Game Mode routes OSK typing here even before Search has been used.
    if crate::osk::available()
        && let Some(window) = anchor.root().and_downcast::<adw::ApplicationWindow>()
    {
        let window = window.downgrade();
        let dialog = dialog.downgrade();
        glib::timeout_add_local_once(std::time::Duration::from_millis(300), move || {
            if let Some(window) = window.upgrade()
                && dialog.upgrade().is_some_and(|d| d.is_mapped())
            {
                super::gamepad::open_keyboard_for_focus(&window);
            }
        });
    }
}

/// Trakt shows a code to enter on its site; the login polls until it's used.
fn ask_trakt(anchor: &gtk::Button, row: &adw::ActionRow, suffix: &gtk::Box) {
    row.set_subtitle("Requesting a code…");
    suffix.set_sensitive(false);
    let (anchor, row, suffix) = (anchor.downgrade(), row.downgrade(), suffix.downgrade());
    glib::spawn_future_local(async move {
        let code = spawn_tokio_checked(trakt::request_code())
            .await
            .and_then(|code| code);
        let (Some(anchor), Some(row), Some(suffix)) =
            (anchor.upgrade(), row.upgrade(), suffix.upgrade())
        else {
            return;
        };
        let code = match code {
            Ok(code) => code,
            Err(e) => {
                finish_login(ServiceId::Trakt, Err(e), &row, &suffix);
                return;
            }
        };
        let site = code.verification_url.trim_start_matches("https://");
        let shown = gtk::Label::builder()
            .label(&code.user_code)
            .css_classes(["title-1"])
            .selectable(true)
            .focusable(false)
            .margin_top(12)
            .margin_bottom(12)
            .build();
        let group = adw::PreferencesGroup::builder()
            .description(glib::markup_escape_text(&format!(
                "Open {site} on any device and enter this code:"
            )))
            .build();
        group.add(&shown);
        // The browser may not open (Game Mode): copying the code still works.
        let open = super::action_row(&format!("Open {site}"), "suggested-action");
        open.connect_activated({
            let url = code.verification_url.clone();
            move |_| {
                // Trakt's own text, but still only an https page gets opened.
                if reqwest::Url::parse(&url).is_ok_and(|u| u.scheme() == "https") {
                    oauth::open_browser(url.clone());
                } else {
                    tracing::warn!("not opening Trakt's verification address {url}");
                }
            }
        });
        let copy = super::action_row("Copy code", "suggested-action");
        copy.connect_activated({
            let user_code = code.user_code.clone();
            move |copy| {
                copy.display().clipboard().set_text(&user_code);
                copy.set_title("Copied");
                glib::timeout_add_seconds_local_once(
                    2,
                    glib::clone!(
                        #[weak]
                        copy,
                        move || copy.set_title("Copy code")
                    ),
                );
            }
        });
        let dialog = super::form_dialog(
            "Log in to Trakt",
            &[&group, &super::actions_group(&[&open, &copy])],
        );
        let cancel = code.cancel.clone();
        dialog.connect_closed({
            let cancel = cancel.clone();
            move |_| cancel.store(true, Ordering::Relaxed)
        });
        dialog.present(Some(&anchor));
        let result = spawn_tokio_checked(async move {
            tracker::get()
                .service(ServiceId::Trakt)
                .login(LoginInput::DeviceCode(code))
                .await
        })
        .await
        .and_then(|result| result);
        let cancelled = cancel.load(Ordering::Relaxed);
        dialog.force_close();
        if cancelled {
            // Closed by the user: nothing to report.
            refresh_row(&row, &suffix, ServiceId::Trakt);
            return;
        }
        finish_login(ServiceId::Trakt, result, &row, &suffix);
    });
}
