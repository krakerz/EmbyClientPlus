//! Series overview: hero with a "play next" button, season picker,
//! episode list.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use super::hero::Hero;
use super::{
    Ui, clear, fixed_picture, format_runtime, format_timestamp, images, loading, reload_on_change,
    scrolled_page,
};
use crate::emby::models::BaseItem;
use crate::runtime::spawn_tokio;

struct SeriesView {
    hero: Hero,
    seasons: Rc<SeasonChips>,
    episodes: gtk::ListBox,
    /// Cast and similar titles.
    related: gtk::Box,
    /// The selected season's own dates and overview, when the server has them.
    season_meta: gtk::Label,
    season_overview: gtk::Label,
    /// "Tracking: MAL ✓ · AniList ✓ …", only with a mapping service logged in.
    tracking: gtk::Label,
    /// The series' own overview: a season repeating it word for word
    /// doesn't show it again.
    series_overview: RefCell<String>,
    /// Seasons backing the chips, in their order.
    season_items: RefCell<Vec<BaseItem>>,
    /// The episode last opened (season id, row index), so coming back
    /// puts the cursor on it again.
    opened: RefCell<Option<(String, usize)>>,
    /// Where the cursor was when a reload started; it goes back there once
    /// the episodes are rebuilt.
    reload_mark: RefCell<Option<super::gamepad::CursorMark>>,
    series_id: String,
}

type SeasonChanged = Box<dyn Fn(usize)>;

/// One pill per season in a horizontally scrolling row; exactly one is
/// active. Replaces a dropdown so all seasons are visible at a glance.
struct SeasonChips {
    root: gtk::ScrolledWindow,
    row: gtk::Box,
    buttons: RefCell<Vec<gtk::ToggleButton>>,
    selected: Cell<usize>,
    /// Set while chips are rebuilt or moved programmatically.
    quiet: Cell<bool>,
    on_change: RefCell<Option<SeasonChanged>>,
}

impl SeasonChips {
    fn new() -> Rc<Self> {
        let row = gtk::Box::builder().spacing(8).build();
        let root = gtk::ScrolledWindow::builder()
            .vscrollbar_policy(gtk::PolicyType::Never)
            .child(&row)
            .build();
        Rc::new(SeasonChips {
            root,
            row,
            buttons: RefCell::new(Vec::new()),
            selected: Cell::new(0),
            quiet: Cell::new(false),
            on_change: RefCell::new(None),
        })
    }

    fn selected(&self) -> usize {
        self.selected.get()
    }

    /// Rebuilds the chips with `selected` active, without notifying. Each
    /// chip carries its season's card menu (watched, favourite, download).
    fn set_items(self: &Rc<Self>, ui: &Ui, seasons: &[BaseItem], selected: usize) {
        clear(&self.row);
        self.quiet.set(true);
        let mut buttons = Vec::new();
        for (index, season) in seasons.iter().enumerate() {
            let button = gtk::ToggleButton::builder()
                .label(season.name.as_str())
                .css_classes(["pill", "season-chip"])
                .active(index == selected)
                .build();
            if let Some(first) = buttons.first() {
                button.set_group(Some(first));
            }
            let weak = Rc::downgrade(self);
            button.connect_toggled(move |button| {
                let Some(chips) = weak.upgrade() else { return };
                if !button.is_active() || chips.quiet.get() {
                    return;
                }
                chips.selected.set(index);
                if let Some(on_change) = chips.on_change.borrow().as_ref() {
                    on_change(index);
                }
            });
            let target = season.clone();
            super::card::attach_menu_in_place(ui, &button, move || Some(target.clone()));
            self.row.append(&button);
            buttons.push(button);
        }
        self.selected.set(selected);
        self.buttons.replace(buttons);
        self.quiet.set(false);
        self.reveal_selected();
    }

    /// Moves to the next/previous season (controller bumpers), notifying.
    fn step(&self, forward: bool) {
        let buttons = self.buttons.borrow();
        let next = if forward {
            (self.selected.get() + 1).min(buttons.len().saturating_sub(1))
        } else {
            self.selected.get().saturating_sub(1)
        };
        if let Some(button) = buttons.get(next) {
            button.set_active(true);
        }
        drop(buttons);
        self.reveal_selected();
    }

    /// Scrolls the row so the selected chip is in view (with many seasons
    /// it may be off screen). Retries briefly until the row is laid out.
    fn reveal_selected(&self) {
        let Some(chip) = self.buttons.borrow().get(self.selected.get()).cloned() else {
            return;
        };
        let (root, row) = (self.root.downgrade(), self.row.downgrade());
        let tries = Cell::new(0);
        glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
            tries.set(tries.get() + 1);
            let (Some(root), Some(row)) = (root.upgrade(), row.upgrade()) else {
                return glib::ControlFlow::Break;
            };
            let adjustment = root.hadjustment();
            let page = adjustment.page_size();
            let bounds = chip.compute_bounds(&row).filter(|b| b.width() > 0.0);
            let Some(bounds) = bounds.filter(|_| page > 0.0) else {
                return if tries.get() < 20 {
                    glib::ControlFlow::Continue
                } else {
                    glib::ControlFlow::Break
                };
            };
            // Some room either side, so the neighbouring chips peek in.
            let margin = 48.0;
            let (start, end) = (
                f64::from(bounds.x()),
                f64::from(bounds.x() + bounds.width()),
            );
            if start - margin < adjustment.value() {
                adjustment.set_value(start - margin);
            } else if end + margin > adjustment.value() + page {
                adjustment.set_value(end + margin - page);
            }
            glib::ControlFlow::Break
        });
    }
}

pub fn page(ui: &Ui, series: &BaseItem) -> adw::NavigationPage {
    let hero = Hero::new();
    let seasons = SeasonChips::new();
    let related = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .build();
    let episodes = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    episodes.append(&loading());
    let season_meta = gtk::Label::builder()
        .xalign(0.0)
        .css_classes(["dim-label"])
        .visible(false)
        .build();
    // A readable line length on wide windows (the page is up to 1400 wide).
    let season_overview = gtk::Label::builder()
        .xalign(0.0)
        .halign(gtk::Align::Start)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .max_width_chars(120)
        .visible(false)
        .build();
    let tracking = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .css_classes(["dim-label", "caption"])
        .focusable(false)
        .visible(false)
        .build();
    hero.extra.append(&seasons.root);
    hero.extra.append(&season_meta);
    hero.extra.append(&season_overview);
    hero.extra.append(&tracking);
    hero.extra.append(&episodes);
    hero.extra.append(&related);
    hero.show(ui, series, None);

    let header = adw::HeaderBar::new();
    let page = scrolled_page(&series.name, None, &header, &hero.root);
    let view = Rc::new(SeriesView {
        hero,
        seasons,
        episodes,
        related,
        season_meta,
        season_overview,
        tracking,
        series_overview: RefCell::new(String::new()),
        season_items: RefCell::new(Vec::new()),
        opened: RefCell::new(None),
        reload_mark: RefCell::new(None),
        series_id: series.id.clone(),
    });

    let weak = ui.downgrade();
    let series_id = series.id.clone();
    let on_change: SeasonChanged = Box::new({
        // Weak: the chips live inside the view.
        let view = Rc::downgrade(&view);
        let series_id = series_id.clone();
        move |index| {
            let (Some(ui), Some(view)) = (weak.upgrade(), view.upgrade()) else {
                return;
            };
            let season = view.season_items.borrow().get(index).cloned();
            if let Some(season) = season {
                show_season_details(&view, &season);
                load_episodes(&ui, &view, &series_id, &season.id);
            }
        }
    });
    view.seasons.on_change.replace(Some(on_change));
    let chips = Rc::downgrade(&view.seasons);
    super::set_tab_label(&page, "Season");
    super::set_tab_stepper(&page, move |forward| {
        if let Some(chips) = chips.upgrade() {
            chips.step(forward);
        }
    });

    reload_on_change(ui, &page, {
        let weak = ui.downgrade();
        let view = view.clone();
        let series_id = series_id.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                load(&ui, &view, &series_id);
            }
        }
    });
    load(ui, &view, &series_id);
    // The controller's cursor starts on an episode (see `focus_episode`).
    super::set_focus_hook(&page, {
        let view = Rc::downgrade(&view);
        move || view.upgrade().is_some_and(|view| place_on_episode(&view))
    });
    page
}

fn load(ui: &Ui, view: &Rc<SeriesView>, series_id: &str) {
    // A reload (watch state changed) rebuilds the page: remember where the
    // cursor was, to put it back once the episodes are in.
    let mark = view
        .episodes
        .ancestor(adw::NavigationPage::static_type())
        .and_then(|page| super::gamepad::mark_cursor(&page));
    view.reload_mark.replace(mark);
    let client = ui.client();
    let user_id = ui.user_id();
    let series_id = series_id.to_string();
    let ui = ui.clone();
    let view = view.clone();
    glib::spawn_future_local(async move {
        let result = spawn_tokio({
            let series_id = series_id.clone();
            async move {
                let (series, seasons, all) = tokio::join!(
                    client.item(&user_id, &series_id),
                    client.seasons(&series_id, &user_id),
                    client.series_episodes(&series_id, &user_id),
                );
                // The play-next button is optional; the page works without it.
                let all = all.unwrap_or_else(|e| {
                    tracing::warn!("episode list failed: {e:#}");
                    Vec::new()
                });
                Ok::<_, anyhow::Error>((series?, seasons?, all))
            }
        })
        .await;
        let (series, seasons, all) = match result {
            Ok(data) => data,
            Err(e) => {
                clear_list(&view.episodes);
                ui.report_error("Could not load series", &e);
                return;
            }
        };

        // Keep the user's current season across reloads; otherwise open
        // where the series continues (see `opening_season`).
        let previous = view
            .season_items
            .borrow()
            .get(view.seasons.selected())
            .map(|season| season.id.clone());
        let selected = previous
            .and_then(|id| seasons.iter().position(|season| season.id == id))
            .unwrap_or_else(|| {
                let selected = opening_season(&seasons, &all);
                // The cursor starts on that episode, unless one was opened.
                if view.opened.borrow().is_none()
                    && let Some(season) = seasons.get(selected)
                    && let Some(index) = resume_index(&all, &season.id)
                {
                    view.opened.replace(Some((season.id.clone(), index)));
                }
                selected
            });
        // The episodes fetch starts now; only the page rebuild waits for the
        // slide. The settle queue keeps order, so "series.apply" runs before
        // "series.episodes".
        if let Some(season) = seasons.get(selected) {
            load_episodes(&ui, &view, &series_id, &season.id);
        }
        let page = view
            .episodes
            .ancestor(adw::NavigationPage::static_type())
            .and_downcast::<adw::NavigationPage>();
        let weak = ui.downgrade();
        let apply = move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let _probe = super::frame_probe::note("series.apply");
            view.hero.show(&ui, &series, None);
            view.series_overview.replace(
                series
                    .overview
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
            );
            clear(&view.hero.buttons);
            if let Some(episode) = next_to_watch(&all) {
                let play = play_next_button(&ui, episode);
                view.hero.buttons.append(&play);
                add_subtitle_picker(&ui, &play, &episode.id);
            }
            for toggle in super::hero::item_toggles(&ui, &series) {
                view.hero.buttons.append(&toggle);
            }
            view.hero
                .buttons
                .append(&download_button(&ui, &view, &series));
            view.hero.buttons.append(&sync_button(&ui, &view, &series));
            view.hero.buttons.append(&settings_button(&series));
            super::hero::show_related(&ui, &view.related, &series);
            show_tracking(&view, &series_id);

            view.season_items.replace(seasons.clone());
            view.seasons.set_items(&ui, &seasons, selected);
            view.seasons.root.set_visible(seasons.len() > 1);
            match seasons.get(selected) {
                Some(season) => show_season_details(&view, season),
                None => clear_list(&view.episodes),
            }
        };
        match page {
            Some(page) => super::when_settled(&page, "series.apply", apply),
            None => apply(),
        }
    });
}

/// Resolves the series in the background (cached for this run) and shows
/// which seasons the tracking services will update.
fn show_tracking(view: &Rc<SeriesView>, series_id: &str) {
    let tracker = crate::tracking::tracker::get();
    let active = tracker.active();
    if !active.iter().any(|id| id.uses_mapping()) {
        view.tracking.set_visible(false);
        return;
    }
    let label = view.tracking.downgrade();
    let series_id = series_id.to_string();
    glib::spawn_future_local(async move {
        let result = spawn_tokio(tracker.series_status(series_id)).await;
        let Some(label) = label.upgrade() else {
            return;
        };
        // A tracking switch flipped meanwhile: the newer check shows instead.
        if tracker.active() != active {
            return;
        }
        match result {
            Ok(resolved) => {
                let line = crate::tracking::tracker::status_line(&resolved, &active);
                label.set_visible(line.is_some());
                label.set_label(line.as_deref().unwrap_or_default());
            }
            Err(e) => {
                tracing::warn!("tracking check failed: {e:#}");
                label.set_visible(false);
            }
        }
    });
}

/// The season to open on: the one holding the episode the Play button
/// offers (the one in progress, else the one after the last watched); for a
/// series not started yet, the first real season (Specials come first in
/// Emby's list but aren't where a series starts).
fn opening_season(seasons: &[BaseItem], episodes: &[BaseItem]) -> usize {
    resume_point(episodes)
        .and_then(|episode| seasons.iter().position(|season| holds(season, episode)))
        .or_else(|| {
            seasons
                .iter()
                .position(|season| season.index_number != Some(0))
        })
        .unwrap_or(0)
}

/// Where a started series continues ([`next_to_watch`]); `None` before
/// anything was watched, so a new series doesn't open on a special.
fn resume_point(episodes: &[BaseItem]) -> Option<&BaseItem> {
    episodes
        .iter()
        .any(|e| e.played() || e.resume_ticks() > 0)
        .then(|| next_to_watch(episodes))
        .flatten()
}

fn holds(season: &BaseItem, episode: &BaseItem) -> bool {
    match &episode.season_id {
        Some(id) => *id == season.id,
        None => season.index_number.is_some() && season.index_number == episode.parent_index_number,
    }
}

/// [`resume_point`]'s row in `season_id`, if it's in that season.
fn resume_index(episodes: &[BaseItem], season_id: &str) -> Option<usize> {
    let resume = resume_point(episodes)?;
    episodes
        .iter()
        .filter(|episode| episode.season_id.as_deref() == Some(season_id))
        .position(|episode| episode.id == resume.id)
}

/// The season's own air dates and overview under the chips (AniMeta+ and
/// other metadata sources fill these per season); hidden when missing.
fn show_season_details(view: &SeriesView, season: &BaseItem) {
    let meta = super::hero::aired_range(season)
        .or_else(|| season.production_year.map(|year| year.to_string()))
        .unwrap_or_default();
    view.season_meta.set_label(&meta);
    view.season_meta.set_visible(!meta.is_empty());
    let overview = super::plain_spaces(
        season
            .overview
            .as_deref()
            .map(str::trim)
            .unwrap_or_default(),
    );
    let repeated = overview == super::plain_spaces(&view.series_overview.borrow());
    view.season_overview.set_label(&overview);
    view.season_overview
        .set_visible(!overview.is_empty() && !repeated);
}

fn load_episodes(ui: &Ui, view: &Rc<SeriesView>, series_id: &str, season_id: &str) {
    let client = ui.client();
    let user_id = ui.user_id();
    let series_id = series_id.to_string();
    let season_id = season_id.to_string();
    let ui = ui.clone();
    let view = view.clone();
    glib::spawn_future_local(async move {
        let wanted = season_id.clone();
        let fetch_series = series_id.clone();
        let result =
            spawn_tokio(async move { client.episodes(&fetch_series, &season_id, &user_id).await })
                .await;
        let episodes = match result {
            Ok(episodes) => episodes,
            Err(e) => {
                // Left for another season meanwhile: keep its list. No season
                // yet (first load, page not built) still reports.
                let current = view
                    .season_items
                    .borrow()
                    .get(view.seasons.selected())
                    .map(|season| season.id.clone());
                if current.is_none_or(|id| id == wanted) {
                    clear_list(&view.episodes);
                    ui.report_error("Could not load episodes", &e);
                }
                return;
            }
        };
        let page = view
            .episodes
            .ancestor(adw::NavigationPage::static_type())
            .and_downcast::<adw::NavigationPage>();
        // The rows wait for the slide: building them mid-slide drops frames.
        let weak = ui.downgrade();
        let apply = move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            // The user may have switched seasons while this was loading.
            // Checked only here: on a first load the seasons are filled in by
            // "series.apply", which always runs before this job.
            let current = view
                .season_items
                .borrow()
                .get(view.seasons.selected())
                .map(|season| season.id.clone());
            if current.as_deref() != Some(wanted.as_str()) {
                return;
            }
            let _probe = super::frame_probe::note("series.episodes");
            show_episodes(&ui, &view, &wanted, &episodes);
            match view.reload_mark.take() {
                Some(mark) => {
                    mark.restore();
                }
                None => focus_episode(&view, &wanted),
            }
        };
        match page {
            Some(page) => super::when_settled(&page, "series.episodes", apply),
            None => apply(),
        }
    });
}

/// Rebuilds the episode rows for `season_id`. Leaves the cursor to the
/// caller.
fn show_episodes(ui: &Ui, view: &Rc<SeriesView>, season_id: &str, episodes: &[BaseItem]) {
    clear_list(&view.episodes);
    let mut markers = Vec::new();
    for (index, episode) in episodes.iter().enumerate() {
        let (row, chips) = episode_row(ui, episode);
        markers.push((episode.clone(), chips));
        let (opened, season) = (Rc::downgrade(view), season_id.to_owned());
        row.connect_activated(move |_| {
            if let Some(view) = opened.upgrade() {
                view.opened.replace(Some((season.clone(), index)));
            }
        });
        view.episodes.append(&row);
    }
    let name = episodes.first().and_then(|e| e.series_name.clone());
    super::sync_markers::show_on_rows(view.series_id.clone(), name.unwrap_or_default(), markers);
}

/// Puts an action row's text at its top. The row centres it, so the titles in
/// a list would sit higher or lower with the length of their summaries.
fn top_align_text(row: &adw::ActionRow) {
    // No accessor, but `box.title` is one of the row's documented CSS nodes.
    let mut part = row.child().and_then(|header| header.first_child());
    while let Some(widget) = part {
        if widget.is::<gtk::Box>() && widget.has_css_class("title") {
            widget.set_valign(gtk::Align::Start);
            return;
        }
        part = widget.next_sibling();
    }
}

/// The row, and its handle for the sync chips (left of the trailing icons).
/// The overview follows the details line.
fn episode_row(ui: &Ui, episode: &BaseItem) -> (adw::ActionRow, Rc<super::sync_markers::RowChips>) {
    let row = adw::ActionRow::builder()
        .title(glib::markup_escape_text(&episode.episode_label()))
        .activatable(true)
        .build();
    let mut details = Vec::new();
    if let Some(ticks) = episode.run_time_ticks {
        details.push(format_runtime(ticks));
    }
    if let (Some(fraction), Some(ticks)) = (episode.progress(), episode.run_time_ticks) {
        let remaining = (ticks as f64 * (1.0 - fraction)) as i64;
        details.push(format!("{} left", format_runtime(remaining)));
    }
    if let Some(aired) = episode
        .premiere_date
        .as_deref()
        .and_then(super::format_date)
    {
        details.push(format!("Aired {aired}"));
    }
    if let Some(added) = episode.date_created.as_deref().and_then(super::format_date) {
        details.push(format!("Added {added}"));
    }
    let mut subtitle = glib::markup_escape_text(&details.join(" · ")).to_string();
    if let Some(summary) = episode
        .overview
        .as_deref()
        .and_then(super::card::summary_markup)
    {
        if !subtitle.is_empty() {
            subtitle.push('\n');
        }
        subtitle.push_str(&summary);
        // Counted per paragraph, so the details line doesn't use one up.
        row.set_subtitle_lines(3);
    }
    row.set_subtitle(&subtitle);
    top_align_text(&row);

    let thumb = gtk::Picture::builder()
        .content_fit(gtk::ContentFit::Cover)
        .build();
    let frame = gtk::Overlay::builder()
        .child(&fixed_picture(&thumb, 160, 90))
        .overflow(gtk::Overflow::Hidden)
        .valign(gtk::Align::Center)
        .margin_top(6)
        .margin_bottom(6)
        .css_classes(["card"])
        .build();
    if let Some(fraction) = episode.progress() {
        frame.add_overlay(
            &gtk::ProgressBar::builder()
                .fraction(fraction)
                .valign(gtk::Align::End)
                .margin_start(6)
                .margin_end(6)
                .margin_bottom(10)
                .build(),
        );
    }
    if crate::downloads::is_downloaded(ui.server_id(), &episode.id) {
        frame.add_overlay(&super::download_badge());
    }
    images::load(ui, &thumb, episode.landscape(), 320);
    row.add_prefix(&frame);
    let mut trailing: Vec<gtk::Widget> = Vec::new();
    if episode.played() {
        trailing.push(gtk::Image::from_icon_name(crate::ui::icons::WATCHED).upcast());
    }
    trailing.push(gtk::Image::from_icon_name(crate::ui::icons::NEXT).upcast());
    let chips = super::sync_markers::RowChips::new(&row, trailing);

    let target = episode.clone();
    super::card::attach_menu(ui, &row, move || Some(target.clone()));
    let weak = ui.downgrade();
    let target = episode.clone();
    row.connect_activated(move |_| {
        if let Some(ui) = weak.upgrade() {
            ui.open(&target);
        }
    });
    (row, chips)
}

/// Puts the cursor on an episode, so the controller starts there instead
/// of somewhere unseen: the one last opened in this season, else the
/// first. Leaves the focus alone while the user is elsewhere on the page
/// (hero buttons, cast); season chips count as "on the episodes".
fn focus_episode(view: &SeriesView, season_id: &str) {
    if focus_elsewhere_on_page(view) {
        return;
    }
    if let Some(row) = start_row(view, season_id) {
        row.grab_focus();
    }
}

/// The cursor's starting place, for the page's focus hook: the episode
/// to start on, once the season's episodes are in.
fn place_on_episode(view: &SeriesView) -> bool {
    let season = view
        .season_items
        .borrow()
        .get(view.seasons.selected())
        .map(|season| season.id.clone());
    season
        .and_then(|season| start_row(view, &season))
        .is_some_and(|row| row.grab_focus())
}

/// The focus is on this page but somewhere the user chose (hero buttons,
/// cast), not on the episodes or season chips.
fn focus_elsewhere_on_page(view: &SeriesView) -> bool {
    let Some(page) = view.episodes.ancestor(adw::NavigationPage::static_type()) else {
        return false;
    };
    let focus = view.episodes.root().and_then(|root| root.focus());
    focus.as_ref().is_some_and(|focus| {
        focus.is_ancestor(&page)
            && focus.is_mapped()
            && !focus.is::<gtk::ScrolledWindow>()
            && !focus.is_ancestor(&view.episodes)
            && !focus.is_ancestor(&view.seasons.root)
    })
}

/// The row to start on in `season_id`: the episode last opened there,
/// else the first.
fn start_row(view: &SeriesView, season_id: &str) -> Option<gtk::ListBoxRow> {
    let index = match &*view.opened.borrow() {
        Some((season, index)) if season == season_id => *index as i32,
        _ => 0,
    };
    view.episodes
        .row_at_index(index)
        .or_else(|| view.episodes.row_at_index(0))
        // Still the loading spinner, not an episode.
        .filter(|row| row.is_activatable())
}

fn clear_list(list: &gtk::ListBox) {
    list.remove_all();
}

/// The episode to offer: the one in progress, else the one after the last
/// watched, else the first unwatched. `None` when everything is watched.
fn next_to_watch(episodes: &[BaseItem]) -> Option<&BaseItem> {
    if let Some(in_progress) = episodes.iter().find(|e| e.resume_ticks() > 0) {
        return Some(in_progress);
    }
    let after_last_watched = episodes
        .iter()
        .rposition(BaseItem::played)
        .map_or(0, |index| index + 1);
    episodes[after_last_watched..]
        .iter()
        .chain(episodes[..after_last_watched].iter())
        .find(|e| !e.played())
}

/// Download menu: the whole series, or the season being shown.
fn download_button(ui: &Ui, view: &Rc<SeriesView>, series: &BaseItem) -> gtk::MenuButton {
    let menu = gtk::gio::Menu::new();
    menu.append(Some("Download Series"), Some("series-download.series"));
    menu.append(Some("Download This Season"), Some("series-download.season"));
    menu.append(Some("Auto-download…"), Some("series-download.auto"));
    menu.append(Some("Download Quality…"), Some("series-download.quality"));
    let button = gtk::MenuButton::builder()
        .icon_name(crate::ui::icons::DOWNLOAD)
        .tooltip_text("Download")
        .menu_model(&menu)
        .valign(gtk::Align::Center)
        .css_classes(["circular"])
        .build();
    let group = gtk::gio::SimpleActionGroup::new();
    let whole = gtk::gio::SimpleAction::new("series", None);
    let (weak, target) = (ui.downgrade(), series.clone());
    whole.connect_activate(move |_, _| {
        if let Some(ui) = weak.upgrade() {
            let target = target.clone();
            super::downloads::ask_quality(&ui, &target.clone(), ui.widget(), move |ui, quality| {
                super::downloads::start_episodes_of(ui, &target, quality)
            });
        }
    });
    let season = gtk::gio::SimpleAction::new("season", None);
    let (weak, shown, series_id) = (ui.downgrade(), Rc::downgrade(view), series.id.clone());
    season.connect_activate(move |_, _| {
        let (Some(ui), Some(view)) = (weak.upgrade(), shown.upgrade()) else {
            return;
        };
        let current = view
            .season_items
            .borrow()
            .get(view.seasons.selected())
            .cloned();
        if let Some(mut season) = current {
            season.series_id.get_or_insert_with(|| series_id.clone());
            super::downloads::ask_quality(&ui, &season.clone(), ui.widget(), move |ui, quality| {
                super::downloads::start_episodes_of(ui, &season, quality)
            });
        }
    });
    let auto = gtk::gio::SimpleAction::new("auto", None);
    let (weak, target, anchor) = (ui.downgrade(), series.clone(), button.downgrade());
    auto.connect_activate(move |_, _| {
        if let (Some(ui), Some(anchor)) = (weak.upgrade(), anchor.upgrade()) {
            ui.auto_download(&target, &anchor);
        }
    });
    let quality = gtk::gio::SimpleAction::new("quality", None);
    let (target, anchor) = (series.clone(), button.downgrade());
    quality.connect_activate(move |_, _| {
        if let Some(anchor) = anchor.upgrade() {
            super::downloads::quality_dialog(&target, &anchor);
        }
    });
    group.add_action(&quality);
    group.add_action(&whole);
    group.add_action(&season);
    group.add_action(&auto);
    button.insert_action_group("series-download", Some(&group));
    button
}

/// Refreshes this series' tracking from online (Trakt progress and episode
/// numbering, the local library table); hidden while no service is on.
fn sync_button(ui: &Ui, view: &Rc<SeriesView>, series: &BaseItem) -> gtk::Button {
    let button = gtk::Button::builder()
        .icon_name(crate::ui::icons::SYNC)
        .tooltip_text("Sync tracking from online")
        .valign(gtk::Align::Center)
        .css_classes(["circular"])
        .visible(!crate::tracking::tracker::get().active().is_empty())
        .build();
    // One sync at a time; a spinner shows it running.
    let busy = Rc::new(Cell::new(false));
    let (weak, shown, series_id) = (ui.downgrade(), Rc::downgrade(view), series.id.clone());
    button.connect_clicked(move |button| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if busy.replace(true) {
            return;
        }
        button.set_child(Some(&adw::Spinner::new()));
        let (anchor, busy, view, series_id) = (
            button.downgrade(),
            busy.clone(),
            shown.clone(),
            series_id.clone(),
        );
        glib::spawn_future_local(async move {
            let id = series_id.clone();
            let result =
                spawn_tokio(
                    async move { crate::tracking::tracker::get().sync_series_now(id).await },
                )
                .await;
            busy.set(false);
            if let Some(button) = anchor.upgrade() {
                button.set_icon_name(crate::ui::icons::SYNC);
            }
            match result {
                Ok(summary) => {
                    ui.toast(&summary);
                    if let Some(view) = view.upgrade() {
                        show_tracking(&view, &series_id);
                        let season_id = view
                            .season_items
                            .borrow()
                            .get(view.seasons.selected())
                            .map(|s| s.id.clone());
                        if let Some(season_id) = season_id {
                            load_episodes(&ui, &view, &series_id, &season_id);
                        }
                    }
                }
                Err(e) => ui.report_error("Could not sync tracking", &e),
            }
        });
    });
    // Preferences opens over this page too (Start, Ctrl+,): follow its
    // tracking switches and logins.
    crate::tracking::tracker::on_services_changed({
        let (anchor, shown, series_id) =
            (button.downgrade(), Rc::downgrade(view), series.id.clone());
        move || {
            // Gone once a reload replaced the button or the page closed.
            let (Some(button), Some(view)) = (
                anchor.upgrade().filter(|button| button.root().is_some()),
                shown.upgrade(),
            ) else {
                return false;
            };
            button.set_visible(!crate::tracking::tracker::get().active().is_empty());
            show_tracking(&view, &series_id);
            true
        }
    });
    button
}

/// Per-series settings menu, last in the hero's buttons.
fn settings_button(series: &BaseItem) -> gtk::MenuButton {
    let menu = gtk::gio::Menu::new();
    menu.append(Some("Intros…"), Some("series-settings.intros"));
    let button = gtk::MenuButton::builder()
        .icon_name(crate::ui::icons::SERIES_SETTINGS)
        .tooltip_text("Series settings")
        .menu_model(&menu)
        .valign(gtk::Align::Center)
        .css_classes(["circular"])
        .build();
    let group = gtk::gio::SimpleActionGroup::new();
    let intros = gtk::gio::SimpleAction::new("intros", None);
    let (target, anchor) = (series.clone(), button.downgrade());
    intros.connect_activate(move |_, _| {
        if let Some(anchor) = anchor.upgrade() {
            intros_dialog(&target, &anchor);
        }
    });
    group.add_action(&intros);
    button.insert_action_group("series-settings", Some(&group));
    button
}

/// Picks how this series' intros are handled; "default" follows the
/// account's (or Preferences') mode.
fn intros_dialog(series: &BaseItem, parent: &impl IsA<gtk::Widget>) {
    let current = crate::playback::remembered_for(&series.id).and_then(|o| o.auto_skip);
    let default_label = crate::playback::intro_default_label();
    let group = adw::PreferencesGroup::builder()
        .title(glib::markup_escape_text(&series.name))
        .description("How this series' intros are handled while playing")
        .build();
    let rows: Vec<(Option<bool>, adw::ActionRow)> = crate::playback::INTRO_CHOICES
        .into_iter()
        .map(|mode| {
            let row = adw::ActionRow::builder()
                .title(crate::playback::intro_choice_label(mode, &default_label))
                .activatable(true)
                .build();
            if mode == current {
                row.add_suffix(&gtk::Image::from_icon_name(crate::ui::icons::WATCHED));
            }
            group.add(&row);
            (mode, row)
        })
        .collect();
    let dialog = super::form_dialog("Intros", &[&group]);
    if let Some((_, row)) = rows.iter().find(|(mode, _)| *mode == current) {
        dialog.set_focus(Some(row));
    }
    for (mode, row) in &rows {
        let (dialog_ref, key, mode) = (dialog.downgrade(), series.id.clone(), *mode);
        row.connect_activated(move |_| {
            crate::playback::remember_for(&key, crate::db::ItemType::Series, |o| {
                o.auto_skip = mode
            });
            if let Some(dialog) = dialog_ref.upgrade() {
                dialog.close();
            }
        });
    }
    dialog.present(Some(parent));
}

/// Puts the subtitle picker after `play`, once the episode's subtitle
/// tracks are loaded (the episode list doesn't carry them). The choice is
/// the series', so the next episode's tracks stand for the whole show.
fn add_subtitle_picker(ui: &Ui, play: &gtk::Button, episode_id: &str) {
    let (client, user_id, id) = (ui.client(), ui.user_id(), episode_id.to_string());
    let play = play.downgrade();
    glib::spawn_future_local(async move {
        let episode = spawn_tokio(async move { client.item(&user_id, &id).await }).await;
        let (Ok(episode), Some(play)) = (episode, play.upgrade()) else {
            return;
        };
        let Some(parent) = play.parent().and_downcast::<gtk::Box>() else {
            return;
        };
        if let Some(picker) = super::subtitle_picker::button(&episode) {
            parent.insert_child_after(&picker, Some(&play));
        }
        if let Some(versions) = super::version_picker::button(&episode) {
            parent.insert_child_after(&versions, Some(&play));
        }
    });
}

/// "Resume S1:E3 · 12:34" or "Play S1:E3".
fn play_next_button(ui: &Ui, episode: &BaseItem) -> gtk::Button {
    let resume = episode.resume_ticks();
    let code = match (episode.parent_index_number, episode.index_number) {
        (Some(season), Some(number)) => format!("S{season}:E{number}"),
        _ => episode.name.clone(),
    };
    let label = if resume > 0 {
        format!("Resume {code} · {}", format_timestamp(resume))
    } else {
        format!("Play {code}")
    };
    let button = gtk::Button::builder()
        .label(label)
        .tooltip_text(episode.episode_label())
        .css_classes(["suggested-action", "pill"])
        .build();
    let weak = ui.downgrade();
    let episode = episode.clone();
    button.connect_clicked(move |_| {
        if let Some(ui) = weak.upgrade() {
            ui.play(&episode, episode.resume_ticks());
        }
    });
    button
}

#[cfg(test)]
mod tests {
    use super::{next_to_watch, opening_season, resume_index};
    use crate::emby::models::{BaseItem, UserItemData};

    fn episode(id: &str, played: bool, position: i64) -> BaseItem {
        BaseItem {
            id: id.into(),
            item_type: "Episode".into(),
            user_data: Some(UserItemData {
                played,
                playback_position_ticks: position,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn in_progress_episode_comes_first() {
        let list = [
            episode("1", true, 0),
            episode("2", false, 0),
            episode("3", false, 50),
        ];
        assert_eq!(next_to_watch(&list).unwrap().id, "3");
    }

    #[test]
    fn continues_after_the_last_watched() {
        let list = [
            episode("1", true, 0),
            episode("2", false, 0),
            episode("3", true, 0),
            episode("4", false, 0),
        ];
        assert_eq!(next_to_watch(&list).unwrap().id, "4");
        let fresh = [episode("1", false, 0), episode("2", false, 0)];
        assert_eq!(next_to_watch(&fresh).unwrap().id, "1");
    }

    #[test]
    fn wraps_to_earlier_gaps_then_gives_up() {
        let list = [episode("1", false, 0), episode("2", true, 0)];
        assert_eq!(next_to_watch(&list).unwrap().id, "1");
        let done = [episode("1", true, 0)];
        assert!(next_to_watch(&done).is_none());
    }

    fn season(id: &str, number: i32) -> BaseItem {
        BaseItem {
            id: id.into(),
            index_number: Some(number),
            ..Default::default()
        }
    }

    fn in_season(mut episode: BaseItem, season: &str) -> BaseItem {
        episode.season_id = Some(season.into());
        episode
    }

    #[test]
    fn a_new_series_opens_on_season_one_not_specials() {
        let seasons = [season("s0", 0), season("s1", 1), season("s2", 2)];
        let episodes = [
            in_season(episode("a", false, 0), "s0"),
            in_season(episode("b", false, 0), "s1"),
        ];
        assert_eq!(opening_season(&seasons, &episodes), 1);
        // Only specials: those.
        assert_eq!(opening_season(&seasons[..1], &episodes), 0);
    }

    #[test]
    fn a_started_series_opens_where_play_continues() {
        let seasons = [season("s0", 0), season("s3", 3), season("s4", 4)];
        // A special watched (or marked watched) doesn't pull it to Specials.
        let mid_season = [
            in_season(episode("sp", true, 0), "s0"),
            in_season(episode("a", true, 0), "s3"),
            in_season(episode("b", false, 0), "s3"),
            in_season(episode("c", false, 0), "s4"),
        ];
        assert_eq!(opening_season(&seasons, &mid_season), 1);
        assert_eq!(resume_index(&mid_season, "s3"), Some(1));
        // Season 3 finished: on to Season 4, like the Play button.
        let finished = [
            in_season(episode("a", true, 0), "s3"),
            in_season(episode("b", true, 0), "s3"),
            in_season(episode("c", false, 0), "s4"),
        ];
        assert_eq!(opening_season(&seasons, &finished), 2);
    }

    #[test]
    fn an_episode_in_progress_wins() {
        let seasons = [season("s1", 1), season("s2", 2)];
        let episodes = [
            in_season(episode("a", true, 0), "s2"),
            in_season(episode("b", false, 50), "s1"),
        ];
        assert_eq!(opening_season(&seasons, &episodes), 0);
    }
}
