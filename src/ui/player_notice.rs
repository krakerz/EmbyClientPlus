//! The notice over the video, top right: a small pill while the controls are
//! hidden, a card with the text once they are up. It never takes focus or
//! clicks. The rules are [`Board`]'s; the widget only draws them.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{glib, pango};

/// How long the pill stays.
const BRIEF: Duration = Duration::from_secs(3);
/// How long the card stays, from its newest notice.
const CARD: Duration = Duration::from_secs(10);
/// A notice whose text stood in the card this long counts as seen.
const SEEN: Duration = Duration::from_secs(2);
/// Notices held at most; the oldest goes first.
const CAP: usize = 20;
/// The pill's distance from the player's top and end edges.
const EDGE: i32 = 24;
/// The player bar's own margin: the card's end lines up with the bar's.
const BAR_MARGIN: i32 = 12;
const MAX_WIDTH: i32 = 360;

/// What a notice is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A message from the server's dashboard.
    Server,
    /// A companion thread, by id.
    #[cfg_attr(not(test), expect(dead_code, reason = "chat comes later"))]
    Thread(String),
    /// A companion announcement, by id.
    #[cfg_attr(not(test), expect(dead_code, reason = "announcements come later"))]
    Announcement(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub source: Source,
    /// Who it is from, or its title.
    pub from: String,
    pub text: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Show {
    #[default]
    Hidden,
    Brief,
    Card,
}

/// What the widget draws.
#[derive(Debug, Clone, PartialEq, Eq)]
enum View {
    Pill(String),
    Card {
        from: String,
        text: String,
        more: usize,
    },
}

/// The notices and when they show. Only one of `waiting` and `card` is ever
/// filled: a notice arriving while a card is up joins it.
#[derive(Debug, Default)]
struct Board {
    controls: bool,
    show: Show,
    /// When the pill or card goes.
    until: Option<Instant>,
    /// Not yet in a card, oldest first.
    waiting: VecDeque<Notice>,
    /// The card's notices and whether each was seen, oldest first. Only the
    /// newest one's text shows; the others are just counted.
    card: VecDeque<(Notice, bool)>,
    /// When the card's newest notice got there.
    newest_since: Option<Instant>,
    /// Counted in a card that is gone, but never seen. Oldest first.
    missed: VecDeque<Notice>,
}

impl Board {
    fn push(&mut self, notice: Notice, now: Instant) {
        self.tick(now);
        self.waiting.push_back(notice);
        if self.controls || self.show == Show::Card {
            self.raise_card(now);
        } else {
            if self.waiting.len() > CAP {
                self.waiting.pop_front();
            }
            self.show = Show::Brief;
            self.until = Some(now + BRIEF);
        }
    }

    /// The controls came up or went away. True when what shows changed.
    fn controls(&mut self, shown: bool, now: Instant) -> bool {
        let expired = self.tick(now);
        self.controls = shown;
        if shown && !self.waiting.is_empty() {
            self.raise_card(now);
            return true;
        }
        expired
    }

    /// Ends a pill or card whose time is over. True when one ended.
    fn tick(&mut self, now: Instant) -> bool {
        if self.until.is_none_or(|until| now < until) {
            return false;
        }
        // The card's notices don't show again; the pill's still wait.
        self.settle(now);
        let missed = self.card.drain(..).filter(|(_, seen)| !seen);
        self.missed.extend(missed.map(|(notice, _)| notice));
        while self.missed.len() > CAP {
            self.missed.pop_front();
        }
        self.show = Show::Hidden;
        self.until = None;
        true
    }

    /// Everything not seen in a card, oldest first. Empties the board.
    fn take_unseen(&mut self, now: Instant) -> Vec<Notice> {
        self.tick(now);
        self.settle(now);
        self.show = Show::Hidden;
        self.until = None;
        let card = self.card.drain(..).filter(|(_, seen)| !seen);
        self.missed
            .drain(..)
            .chain(card.map(|(notice, _)| notice))
            .chain(self.waiting.drain(..))
            .collect()
    }

    /// Marks the card's newest notice as seen if its text stood long enough.
    fn settle(&mut self, now: Instant) {
        let read = self
            .newest_since
            .take()
            .is_some_and(|since| now.saturating_duration_since(since) >= SEEN);
        if let Some((_, seen)) = self.card.back_mut() {
            *seen |= read;
        }
    }

    fn view(&self) -> Option<View> {
        match self.show {
            Show::Hidden => None,
            Show::Brief => self.pill_text().map(View::Pill),
            Show::Card => self.card.back().map(|(newest, _)| View::Card {
                from: newest.from.clone(),
                text: one_line(&newest.text),
                more: self.card.len() - 1,
            }),
        }
    }

    fn raise_card(&mut self, now: Instant) {
        self.settle(now);
        self.newest_since = Some(now);
        self.card
            .extend(self.waiting.drain(..).map(|notice| (notice, false)));
        while self.card.len() > CAP {
            self.card.pop_front();
        }
        self.show = Show::Card;
        self.until = Some(now + CARD);
    }

    fn pill_text(&self) -> Option<String> {
        let newest = self.waiting.back()?;
        let count = self.waiting.len();
        Some(if count == 1 {
            newest.from.clone()
        } else if self.waiting.iter().all(|n| n.from == newest.from) {
            format!("{} · {count}", newest.from)
        } else {
            format!("{count} new messages")
        })
    }
}

/// `text` with its line breaks as spaces.
fn one_line(text: &str) -> String {
    text.split(['\n', '\r'])
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub struct PlayerNotice {
    inner: Rc<Inner>,
}

struct Inner {
    revealer: gtk::Revealer,
    body: gtk::Box,
    icon: gtk::Image,
    from: gtk::Label,
    text: gtk::Label,
    more: gtk::Label,
    board: RefCell<Board>,
    /// The pending end of the pill or card, and when it is due.
    timer: RefCell<Option<(Instant, glib::SourceId)>>,
    /// The top bar's height when the controls were last up (includes its own
    /// top and bottom CSS margins).
    top_bar: Cell<i32>,
}

impl PlayerNotice {
    pub fn new() -> Self {
        let icon = gtk::Image::builder()
            .icon_name(crate::ui::icons::MESSAGES)
            .pixel_size(20)
            .valign(gtk::Align::Start)
            .build();
        let from = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["heading"])
            .build();
        let text = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .lines(3)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        let more = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["dim-label", "caption"])
            .build();
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .valign(gtk::Align::Center)
            .build();
        column.append(&from);
        column.append(&text);
        column.append(&more);
        let body = gtk::Box::builder()
            .spacing(12)
            .css_classes(["osd", "player-notice"])
            .build();
        body.append(&icon);
        body.append(&column);
        let clamp = adw::Clamp::builder()
            .maximum_size(MAX_WIDTH)
            .tightening_threshold(MAX_WIDTH)
            .child(&body)
            .build();
        let revealer = gtk::Revealer::builder()
            .child(&clamp)
            .transition_type(gtk::RevealerTransitionType::Crossfade)
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .can_target(false)
            .focusable(false)
            .visible(false)
            .build();
        // Out of the way entirely once faded out: drawing over the video
        // costs frames.
        revealer.connect_child_revealed_notify(|revealer| {
            if !revealer.reveals_child() && !revealer.is_child_revealed() {
                revealer.set_visible(false);
            }
        });
        PlayerNotice {
            inner: Rc::new(Inner {
                revealer,
                body,
                icon,
                from,
                text,
                more,
                board: RefCell::default(),
                timer: RefCell::new(None),
                top_bar: Cell::new(0),
            }),
        }
    }

    pub fn widget(&self) -> &gtk::Widget {
        self.inner.revealer.upcast_ref()
    }

    pub fn push(&self, notice: Notice) {
        self.inner.board.borrow_mut().push(notice, Instant::now());
        self.inner.render();
    }

    /// The controls came up (`Some(height of the top bar)`) or went away
    /// (`None`). Cheap when nothing changes: it runs on every pointer move.
    pub fn controls(&self, top_bar: Option<i32>) {
        let inner = &self.inner;
        let moved =
            top_bar.is_some_and(|height| height > 0 && inner.top_bar.replace(height) != height);
        let changed = inner
            .board
            .borrow_mut()
            .controls(top_bar.is_some(), Instant::now());
        if changed || moved {
            inner.render();
        }
    }

    /// What was never seen in the card; hides the notice and stops its timer.
    pub fn take_unseen(&self) -> Vec<Notice> {
        let unseen = self.inner.board.borrow_mut().take_unseen(Instant::now());
        self.inner.render();
        unseen
    }
}

impl Inner {
    /// Draws the board as it is now and times its next change.
    fn render(self: &Rc<Self>) {
        // Not held over the setters below.
        let (view, until) = {
            let board = self.board.borrow();
            (board.view(), board.until)
        };
        self.schedule(until);
        let Some(view) = view else {
            // The content stays as it is while it fades.
            self.revealer.set_reveal_child(false);
            return;
        };
        match view {
            View::Pill(text) => {
                self.style(true);
                self.icon.set_valign(gtk::Align::Center);
                self.from.set_label(&text);
                self.text.set_visible(false);
                self.more.set_visible(false);
                self.place(EDGE, EDGE);
            }
            View::Card { from, text, more } => {
                self.style(false);
                self.icon.set_valign(gtk::Align::Start);
                self.from.set_label(&from);
                self.text.set_label(&text);
                self.text.set_visible(true);
                self.more.set_label(&format!("and {more} more"));
                self.more.set_visible(more > 0);
                // `.player-bar`'s own 12 px bottom CSS margin is already inside
                // `top_bar`, so placing at `height` leaves a 12 px visible gap.
                let top = match self.top_bar.get() {
                    0 => EDGE,
                    height => height,
                };
                self.place(top, BAR_MARGIN);
            }
        }
        self.revealer.set_visible(true);
        self.revealer.set_reveal_child(true);
    }

    fn style(&self, brief: bool) {
        // Never add libadwaita's `.card` class: it overrides `.osd`'s dark
        // background with `@card_bg_color`, making white text unreadable over
        // a bright picture.
        if brief {
            self.body.add_css_class("brief");
        } else {
            self.body.remove_css_class("brief");
        }
    }

    fn place(&self, top: i32, side: i32) {
        self.revealer.set_margin_top(top);
        self.revealer.set_margin_start(side);
        self.revealer.set_margin_end(side);
    }

    fn schedule(self: &Rc<Self>, until: Option<Instant>) {
        if self.timer.borrow().as_ref().map(|(due, _)| *due) == until {
            return;
        }
        if let Some((_, pending)) = self.timer.take() {
            pending.remove();
        }
        let Some(due) = until else { return };
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(
            due.saturating_duration_since(Instant::now()),
            move || {
                let Some(inner) = weak.upgrade() else { return };
                // Fired: it must not be removed again.
                inner.timer.take();
                inner.board.borrow_mut().tick(Instant::now());
                inner.render();
            },
        );
        self.timer.replace(Some((due, source)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(from: &str, text: &str) -> Notice {
        Notice {
            source: Source::Server,
            from: from.to_string(),
            text: text.to_string(),
        }
    }

    enum Step {
        Push(&'static str, &'static str),
        Controls(bool),
        Tick,
    }
    use Step::{Controls, Push, Tick};

    fn pill(text: &str) -> Option<View> {
        Some(View::Pill(text.to_string()))
    }

    fn card(from: &str, text: &str, more: usize) -> Option<View> {
        Some(View::Card {
            from: from.to_string(),
            text: text.to_string(),
            more,
        })
    }

    fn run(board: &mut Board, start: Instant, at: u64, step: &Step) {
        let now = start + Duration::from_millis(at);
        match *step {
            Push(from, text) => board.push(notice(from, text), now),
            Controls(shown) => {
                board.controls(shown, now);
            }
            Tick => {
                board.tick(now);
            }
        }
    }

    /// Steps as (milliseconds, step, what shows afterwards).
    type Shows = (&'static str, Vec<(u64, Step, Option<View>)>);

    #[test]
    fn what_shows() {
        let cases: Vec<Shows> = vec![
            (
                "pill for 3 s, the notice still waits",
                vec![
                    (0, Push("Ann", "hi"), pill("Ann")),
                    (2999, Tick, pill("Ann")),
                    (3000, Tick, None),
                    (60_000, Controls(true), card("Ann", "hi", 0)),
                ],
            ),
            (
                "pill turns into a card with the controls, for 10 s",
                vec![
                    (0, Push("Ann", "hi"), pill("Ann")),
                    (1000, Controls(true), card("Ann", "hi", 0)),
                    (10_999, Tick, card("Ann", "hi", 0)),
                    (11_000, Tick, None),
                    (12_000, Controls(false), None),
                    (13_000, Controls(true), None),
                ],
            ),
            (
                "repeated pointer moves don't restart the card",
                vec![
                    (0, Controls(true), None),
                    (0, Push("Ann", "hi"), card("Ann", "hi", 0)),
                    (5000, Controls(true), card("Ann", "hi", 0)),
                    (9000, Controls(true), card("Ann", "hi", 0)),
                    (10_000, Controls(true), None),
                ],
            ),
            (
                "a card outlasts the controls, and a push restarts it",
                vec![
                    (0, Controls(true), None),
                    (0, Push("Ann", "one"), card("Ann", "one", 0)),
                    (3000, Controls(false), card("Ann", "one", 0)),
                    (8000, Push("Bo", "two"), card("Bo", "two", 1)),
                    (17_999, Tick, card("Bo", "two", 1)),
                    (18_000, Tick, None),
                    (19_000, Push("Cy", "three"), pill("Cy")),
                ],
            ),
            (
                "several from one sender",
                vec![
                    (0, Push("Ann", "one"), pill("Ann")),
                    (2000, Push("Ann", "two"), pill("Ann · 2")),
                    (4999, Tick, pill("Ann · 2")),
                    (5000, Tick, None),
                    (6000, Push("Bo", "three"), pill("3 new messages")),
                ],
            ),
            (
                "line breaks become spaces in the card",
                vec![
                    (0, Controls(true), None),
                    (0, Push("Ann", "a\r\nb\n\nc"), card("Ann", "a b c", 0)),
                ],
            ),
        ];
        for (name, steps) in cases {
            let (mut board, start) = (Board::default(), Instant::now());
            for (at, step, want) in steps {
                run(&mut board, start, at, &step);
                assert_eq!(board.view(), want, "{name}, at {at} ms");
            }
        }
    }

    /// Each case: steps, then when the player closes and what was unseen.
    #[test]
    fn unseen_at_close() {
        type Case = (&'static str, Vec<(u64, Step)>, u64, &'static [&'static str]);
        let cases: Vec<Case> = vec![
            ("only a pill", vec![(0, Push("Ann", "a"))], 60_000, &["a"]),
            (
                "card for 1 s",
                vec![(0, Controls(true)), (0, Push("Ann", "a"))],
                1000,
                &["a"],
            ),
            (
                "card for 3 s",
                vec![(0, Controls(true)), (0, Push("Ann", "a"))],
                3000,
                &[],
            ),
            (
                "a second push just before closing",
                vec![
                    (0, Controls(true)),
                    (0, Push("Ann", "a")),
                    (5000, Push("Ann", "b")),
                ],
                6000,
                &["b"],
            ),
            (
                "only counted in a card that ran out",
                vec![
                    (0, Push("Ann", "a")),
                    (100, Push("Bo", "b")),
                    (200, Controls(true)),
                    (10_200, Tick),
                    (20_000, Controls(false)),
                    (21_000, Push("Cy", "c")),
                ],
                30_000,
                &["a", "c"],
            ),
            (
                "pushed out of the card within a second",
                vec![
                    (0, Controls(true)),
                    (0, Push("Ann", "a")),
                    (1000, Push("Ann", "b")),
                ],
                8000,
                &["a"],
            ),
            (
                "oldest first",
                vec![(0, Push("Ann", "a")), (100, Push("Bo", "b"))],
                200,
                &["a", "b"],
            ),
        ];
        for (name, steps, close, want) in cases {
            let (mut board, start) = (Board::default(), Instant::now());
            for (at, step) in steps {
                run(&mut board, start, at, &step);
            }
            let now = start + Duration::from_millis(close);
            let unseen: Vec<String> = board.take_unseen(now).into_iter().map(|n| n.text).collect();
            assert_eq!(unseen, want, "{name}");
            assert_eq!(board.view(), None, "{name}: hidden afterwards");
            assert_eq!(board.take_unseen(now), [], "{name}: emptied");
        }
    }

    #[test]
    fn keeps_the_newest_twenty() {
        for controls in [false, true] {
            let (mut board, now) = (Board::default(), Instant::now());
            board.controls(controls, now);
            for n in 0..25 {
                board.push(notice("Ann", &n.to_string()), now);
            }
            let unseen = board.take_unseen(now);
            assert_eq!(unseen.len(), CAP, "controls shown: {controls}");
            assert_eq!(unseen[0].text, "5", "controls shown: {controls}");
        }
    }

    #[test]
    fn other_sources_are_kept() {
        let (mut board, now) = (Board::default(), Instant::now());
        for source in [
            Source::Thread("t".to_string()),
            Source::Announcement("a".to_string()),
        ] {
            let sent = Notice {
                source,
                ..notice("Ann", "a")
            };
            board.push(sent.clone(), now);
            assert_eq!(board.take_unseen(now), [sent]);
        }
    }
}
