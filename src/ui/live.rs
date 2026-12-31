//! The session's live link: keeps the websocket, asks the server which
//! companion plugins it has, and puts the admin's messages on screen: a
//! toast or a dialog, or the player's notice while a video is up.
//!
//! The admin's text is untrusted: no markup anywhere, and it is never logged.
//! No `RefCell` borrow is held across a callback, a dialog or a toast.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use futures_util::future::join_all;
use gtk::{gio, glib};

use super::player_notice::{Notice, Source};
use super::{Ui, WeakUi};
use crate::emby::live::{DisplayMessage, LiveEvent, LiveHandle};
use crate::emby::plugins::{Answer, Features, KnownPlugin, PLUGINS};

/// Questions about the plugins asked for within this count as one.
const ASK_DELAY: Duration = Duration::from_millis(500);
/// Messages held at most, for a dialog or the player; the oldest goes first.
const CAP: usize = 20;
/// Toasts raised at most when the player closes: the newest ones.
const LATE_TOASTS: usize = 3;
/// A longer text doesn't fit a toast or the player's card.
const LONG_TEXT: usize = 100;
/// The shortest and longest a message's toast stays, in seconds.
const TOAST_RANGE: (u32, u32) = (3, 30);
const DEFAULT_HEADING: &str = "Message from the server";

type Observer = (glib::WeakRef<gtk::Widget>, Rc<dyn Fn(&Features)>);

/// The live link of one signed-in session.
#[derive(Default)]
pub struct Live {
    ui: OnceCell<WeakUi>,
    stopped: Cell<bool>,
    handle: RefCell<Option<LiveHandle>>,
    reader: RefCell<Option<glib::JoinHandle<()>>>,
    network: RefCell<Option<glib::SignalHandlerId>>,

    features: RefCell<Features>,
    observers: RefCell<Vec<Observer>>,
    /// The pending round of questions.
    ask_timer: RefCell<Option<glib::SourceId>>,
    /// Bumped by every round, so an older one's answers are dropped.
    round: Cell<u64>,

    /// The toasts made here (the overlay outlives the session).
    toasts: RefCell<Vec<glib::WeakRef<adw::Toast>>>,
    /// Messages waiting for their dialog.
    queue: RefCell<VecDeque<DisplayMessage>>,
    dialog: RefCell<Option<adw::AlertDialog>>,
    /// Watches for another dialog closing, once one was in the way.
    window_watch: RefCell<Option<(glib::WeakRef<adw::ApplicationWindow>, glib::SignalHandlerId)>>,
    /// Messages handed to the player since it was last closed.
    in_player: RefCell<VecDeque<DisplayMessage>>,
}

impl Live {
    /// Connects, and asks about the plugins right away (a proxy may block
    /// websockets). Called once.
    pub fn start(&self, ui: &Ui) {
        if self.ui.set(ui.downgrade()).is_err() {
            return;
        }
        let (handle, mut events) = crate::emby::live::start(ui.client());
        self.handle.replace(Some(handle));
        let weak = ui.downgrade();
        let reader = glib::spawn_future_local(async move {
            while let Some(event) = events.recv().await {
                let Some(ui) = weak.upgrade() else { break };
                ui.live().event(&ui, event);
            }
        });
        self.reader.replace(Some(reader));
        let weak = ui.downgrade();
        let network = gio::NetworkMonitor::default().connect_network_changed(move |_, _| {
            if let Some(ui) = weak.upgrade()
                && let Some(handle) = ui.live().handle.borrow().as_ref()
            {
                handle.poke();
            }
        });
        self.network.replace(Some(network));
        self.ask(ui);
    }

    /// Ends the session's link and takes its messages off the screen.
    pub fn stop(&self) {
        self.stopped.set(true);
        self.handle.take();
        if let Some(reader) = self.reader.take() {
            reader.abort();
        }
        if let Some(network) = self.network.take() {
            gio::NetworkMonitor::default().disconnect(network);
        }
        if let Some(timer) = self.ask_timer.take() {
            timer.remove();
        }
        if let Some((window, watch)) = self.window_watch.take()
            && let Some(window) = window.upgrade()
        {
            window.disconnect(watch);
        }
        self.observers.take();
        self.features.take();
        self.queue.take();
        self.in_player.take();
        if let Some(ui) = self.ui.get().and_then(WeakUi::upgrade) {
            // The player page outlives the session: drop its notice.
            ui.player_page().take_unseen();
        }
        for toast in self.toasts.take() {
            if let Some(toast) = toast.upgrade() {
                toast.dismiss();
            }
        }
        if let Some(dialog) = self.dialog.take() {
            dialog.force_close();
        }
    }

    /// What the server's plugins offer, as last heard.
    #[expect(dead_code, reason = "read once the companion UI exists")]
    pub fn features(&self) -> Features {
        self.features.borrow().clone()
    }

    /// Runs `apply` now and after every change, until `owner` is gone.
    #[expect(dead_code, reason = "watched once the companion UI exists")]
    pub fn watch(&self, owner: &impl IsA<gtk::Widget>, apply: impl Fn(&Features) + 'static) {
        if self.stopped.get() {
            return;
        }
        let features = self.features.borrow().clone();
        apply(&features);
        self.observers
            .borrow_mut()
            .push((owner.upcast_ref().downgrade(), Rc::new(apply)));
    }

    /// The player left the screen: shows what it couldn't. Returns at once
    /// when nothing waits.
    pub fn player_closed(&self, ui: &Ui) {
        if self.stopped.get() {
            return;
        }
        let sent = self.in_player.take();
        if !sent.is_empty() {
            let unseen = ui.player_page().take_unseen();
            for message in late_toasts(&sent, unseen) {
                self.show_toast(ui, message);
            }
        }
        self.present_next(ui);
    }

    fn event(&self, ui: &Ui, event: LiveEvent) {
        if self.stopped.get() {
            return;
        }
        match event {
            LiveEvent::Connected => self.ask_soon(ui),
            LiveEvent::Plugin(event) if event.event == "capabilities" => self.ask_soon(ui),
            LiveEvent::Display(message) => self.display(ui, without_nul(message)),
            LiveEvent::Plugin(_) | LiveEvent::Disconnected => {}
        }
    }

    fn ask_soon(&self, ui: &Ui) {
        if self.ask_timer.borrow().is_some() {
            return;
        }
        let weak = ui.downgrade();
        let timer = glib::timeout_add_local_once(ASK_DELAY, move || {
            let Some(ui) = weak.upgrade() else { return };
            // Fired: it must not be removed again.
            ui.live().ask_timer.take();
            ui.live().ask(&ui);
        });
        self.ask_timer.replace(Some(timer));
    }

    /// Asks every known plugin about itself.
    fn ask(&self, ui: &Ui) {
        let round = self.round.get() + 1;
        self.round.set(round);
        let client = ui.client();
        let weak = ui.downgrade();
        glib::spawn_future_local(async move {
            let answers =
                crate::runtime::spawn_tokio(async move {
                    let client = &client;
                    join_all(PLUGINS.iter().map(|plugin| async move {
                        (plugin, client.plugin_info(plugin.name).await)
                    }))
                    .await
                })
                .await;
            if let Some(ui) = weak.upgrade() {
                ui.live().answered(round, answers);
            }
        });
    }

    fn answered(&self, round: u64, answers: Vec<(&KnownPlugin, Answer)>) {
        if self.stopped.get() || round != self.round.get() {
            return;
        }
        let mut changed = false;
        {
            let mut features = self.features.borrow_mut();
            for (plugin, answer) in answers {
                changed |= features.apply(plugin, answer);
            }
        }
        if !changed {
            return;
        }
        // Copies: an observer may ask for the features, or watch.
        let observers: Vec<Observer> = {
            let mut list = self.observers.borrow_mut();
            list.retain(|(owner, _)| owner.upgrade().is_some());
            list.clone()
        };
        let features = self.features.borrow().clone();
        for (owner, apply) in observers {
            if owner.upgrade().is_some() {
                apply(&features);
            }
        }
    }

    fn display(&self, ui: &Ui, message: DisplayMessage) {
        let timed = message.timeout.is_some();
        if ui.player_visible() {
            push_capped(&mut self.in_player.borrow_mut(), message.clone());
            ui.player_page().notify(notice(&message));
        } else if timed {
            self.show_toast(ui, &message);
        }
        if !timed {
            // Asks for a confirmation: a dialog, even if the player showed it.
            push_capped(&mut self.queue.borrow_mut(), message);
            self.present_next(ui);
        }
    }

    fn show_toast(&self, ui: &Ui, message: &DisplayMessage) {
        let (title, long) = toast_text(message);
        let toast = super::make_toast(&title);
        toast.set_timeout(message.timeout.map_or(TOAST_RANGE.0, toast_seconds));
        if long {
            toast.set_button_label(Some("Read"));
            let weak = ui.downgrade();
            let message = message.clone();
            toast.connect_button_clicked(move |_| {
                if let Some(ui) = weak.upgrade() {
                    ui.live().read(&ui, message.clone());
                }
            });
        }
        {
            let mut toasts = self.toasts.borrow_mut();
            toasts.retain(|toast| toast.upgrade().is_some());
            toasts.push(toast.downgrade());
        }
        ui.toast_overlay().add_toast(toast);
    }

    /// The toast's "Read": the whole message, ahead of the waiting ones.
    fn read(&self, ui: &Ui, message: DisplayMessage) {
        if self.stopped.get() {
            return;
        }
        {
            let mut queue = self.queue.borrow_mut();
            queue.push_front(message);
            queue.truncate(CAP);
        }
        self.present_next(ui);
    }

    /// Shows the next waiting message, unless the player or a dialog is up.
    fn present_next(&self, ui: &Ui) {
        if self.stopped.get()
            || ui.player_visible()
            || self.dialog.borrow().is_some()
            || self.queue.borrow().is_empty()
        {
            return;
        }
        let window = ui.widget().root().and_downcast::<adw::ApplicationWindow>();
        if let Some(window) = window
            && window.visible_dialog().is_some()
        {
            self.watch_window(ui, &window);
            return;
        }
        let Some(message) = self.queue.borrow_mut().pop_front() else {
            return;
        };
        let dialog = adw::AlertDialog::builder()
            .heading(heading(&message))
            .body(message.text.as_str())
            .heading_use_markup(false)
            .body_use_markup(false)
            .default_response("ok")
            .close_response("ok")
            .build();
        dialog.add_response("ok", "OK");
        let weak = ui.downgrade();
        dialog.connect_closed(move |_| {
            let Some(ui) = weak.upgrade() else { return };
            ui.live().dialog.take();
            present_later(ui.downgrade());
        });
        self.dialog.replace(Some(dialog.clone()));
        dialog.present(Some(ui.widget()));
    }

    fn watch_window(&self, ui: &Ui, window: &adw::ApplicationWindow) {
        if self.window_watch.borrow().is_some() {
            return;
        }
        let weak = ui.downgrade();
        let watch = window.connect_visible_dialog_notify(move |window| {
            if window.visible_dialog().is_none() {
                present_later(weak.clone());
            }
        });
        self.window_watch.replace(Some((window.downgrade(), watch)));
    }
}

/// Not from inside a dialog's own closing.
fn present_later(weak: WeakUi) {
    glib::idle_add_local_once(move || {
        if let Some(ui) = weak.upgrade() {
            ui.live().present_next(&ui);
        }
    });
}

fn push_capped<T>(queue: &mut VecDeque<T>, item: T) {
    queue.push_back(item);
    while queue.len() > CAP {
        queue.pop_front();
    }
}

/// GTK's strings can't hold a NUL.
fn without_nul(message: DisplayMessage) -> DisplayMessage {
    DisplayMessage {
        header: message.header.map(|header| header.replace('\0', "")),
        text: message.text.replace('\0', ""),
        timeout: message.timeout,
    }
}

fn heading(message: &DisplayMessage) -> &str {
    message.header.as_deref().unwrap_or(DEFAULT_HEADING)
}

fn notice(message: &DisplayMessage) -> Notice {
    Notice {
        source: Source::Server,
        from: heading(message).to_string(),
        text: message.text.clone(),
    }
}

fn is_long(text: &str) -> bool {
    text.chars().count() > LONG_TEXT || text.contains(['\n', '\r'])
}

/// The toast's title, and whether it needs a "Read" button for the rest.
fn toast_text(message: &DisplayMessage) -> (String, bool) {
    let long = is_long(&message.text);
    let line = message
        .text
        .split(['\n', '\r'])
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default();
    let title = match &message.header {
        Some(header) => format!("{header}: {line}"),
        None => line.to_string(),
    };
    (title, long)
}

fn toast_seconds(timeout: Duration) -> u32 {
    let seconds = timeout.as_millis().div_ceil(1000);
    u32::try_from(seconds)
        .unwrap_or(u32::MAX)
        .clamp(TOAST_RANGE.0, TOAST_RANGE.1)
}

/// The timed messages the player couldn't get across (never seen in its
/// card, or cut there), oldest first. `sent` is all it was handed.
fn late_toasts(sent: &VecDeque<DisplayMessage>, mut unseen: Vec<Notice>) -> Vec<&DisplayMessage> {
    // Newest first: of two alike, the later one is the likelier unseen.
    let mut late: Vec<&DisplayMessage> = sent
        .iter()
        .rev()
        .filter(|message| {
            let wanted = notice(message);
            let missed = unseen.iter().position(|one| *one == wanted);
            if let Some(at) = missed {
                unseen.swap_remove(at);
            }
            message.timeout.is_some() && (missed.is_some() || is_long(&message.text))
        })
        .take(LATE_TOASTS)
        .collect();
    late.reverse();
    late
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(header: Option<&str>, text: &str, millis: Option<u64>) -> DisplayMessage {
        DisplayMessage {
            header: header.map(str::to_string),
            text: text.to_string(),
            timeout: millis.map(Duration::from_millis),
        }
    }

    #[test]
    fn toast_titles() {
        let long = "x".repeat(101);
        let fits = "é".repeat(100);
        let cases = [
            (None, "hi", "hi", false),
            (Some("Admin"), "hi", "Admin: hi", false),
            (None, fits.as_str(), fits.as_str(), false),
            (None, long.as_str(), long.as_str(), true),
            (Some("Admin"), "one\ntwo", "Admin: one", true),
            (None, "\r\nsecond", "second", true),
            (None, "<b>&amp;</b>", "<b>&amp;</b>", false),
        ];
        for (header, text, title, read) in cases {
            assert_eq!(
                toast_text(&message(header, text, None)),
                (title.to_string(), read),
                "{text:?}"
            );
        }
    }

    #[test]
    fn toast_times() {
        for (millis, seconds) in [
            (1, 3),
            (3000, 3),
            (3001, 4),
            (10_000, 10),
            (30_000, 30),
            (3_600_000, 30),
            (u64::MAX, 30),
        ] {
            assert_eq!(
                toast_seconds(Duration::from_millis(millis)),
                seconds,
                "{millis} ms"
            );
        }
    }

    #[test]
    fn the_queue_drops_the_oldest() {
        let mut queue = VecDeque::new();
        for number in 0..CAP + 2 {
            push_capped(&mut queue, number);
        }
        assert_eq!(queue.len(), CAP);
        assert_eq!(queue.front(), Some(&2));
    }

    fn texts(sent: &[DisplayMessage], unseen: &[DisplayMessage]) -> Vec<String> {
        let sent = sent.iter().cloned().collect();
        late_toasts(&sent, unseen.iter().map(notice).collect())
            .into_iter()
            .map(|message| message.text.clone())
            .collect()
    }

    #[test]
    fn late_toasts_are_the_unseen_and_the_cut_timed_ones() {
        let seen = message(None, "seen", Some(5000));
        let missed = message(None, "missed", Some(5000));
        let cut = message(None, "cut\nhere", Some(5000));
        let dialog = message(None, "dialog", None);
        assert_eq!(
            texts(
                &[seen, missed.clone(), cut.clone(), dialog.clone()],
                &[missed, cut, dialog]
            ),
            ["missed", "cut\nhere"]
        );
    }

    #[test]
    fn a_cut_text_comes_even_when_seen() {
        let cut = message(None, &"x".repeat(101), Some(5000));
        assert_eq!(texts(std::slice::from_ref(&cut), &[]).len(), 1);
    }

    #[test]
    fn a_dialog_takes_its_own_unseen_notice() {
        let timed = message(None, "same", Some(5000));
        let dialog = message(None, "same", None);
        assert!(texts(&[timed, dialog.clone()], &[dialog]).is_empty());
    }

    #[test]
    fn only_the_newest_three_come_late() {
        let sent: Vec<_> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|text| message(None, text, Some(5000)))
            .collect();
        assert_eq!(texts(&sent, &sent), ["c", "d", "e"]);
    }
}
