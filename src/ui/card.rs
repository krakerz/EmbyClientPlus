//! The poster/thumbnail card used by home rows and grids.

use gtk::glib;
use gtk::prelude::*;

use super::{Ui, images};
use crate::emby::browse::{ImageRef, ItemQuery};
use crate::emby::models::BaseItem;
use crate::runtime::spawn_tokio;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// 2:3 poster (movies, series).
    Poster,
    /// 16:9 still (episodes, libraries, continue watching).
    Landscape,
    /// Round headshot (cast).
    Person,
    /// Square cover (music).
    Square,
    /// Like `Landscape`, but episodes show series art instead of their
    /// still (spoiler-free Continue Watching / Next Up).
    SeriesLandscape,
}

impl Shape {
    /// The shape for Continue Watching / Next Up, per Preferences.
    pub fn for_episodes() -> Shape {
        Self::episodes_from(&crate::config::Settings::load().unwrap_or_default())
    }

    /// [`Shape::for_episodes`] from settings already loaded.
    pub fn episodes_from(settings: &crate::config::Settings) -> Shape {
        match settings.home.episode_art {
            crate::config::EpisodeArt::Episode => Shape::Landscape,
            crate::config::EpisodeArt::Series => Shape::SeriesLandscape,
        }
    }
}

impl Shape {
    pub fn size(self) -> (i32, i32) {
        match self {
            Shape::Poster => (150, 225),
            Shape::Landscape | Shape::SeriesLandscape => (260, 146),
            Shape::Person => (120, 120),
            Shape::Square => (180, 180),
        }
    }
}

/// A card's widgets. `root` is what gets placed in a container; `from_root`
/// recovers the parts from it, for grid cells that only hand back widgets.
pub struct Card {
    pub root: gtk::Box,
    picture: gtk::Picture,
    progress: gtk::ProgressBar,
    placeholder: gtk::Image,
    title: gtk::Label,
    /// The line under the title: subtitle (year, episode), then the status
    /// at its end.
    details: gtk::Box,
    subtitle: gtk::Label,
    /// Unwatched episode count (series, seasons).
    unplayed: gtk::Label,
    /// Watched: a check in a circle, in place of the count.
    watched: gtk::Image,
    /// On the picture's corner: the title is downloaded.
    downloaded: gtk::Image,
    /// The item's overview under the details line, only on cards made by
    /// [`Card::with_overview`].
    overview: Option<gtk::Inscription>,
}

impl Card {
    pub fn new(shape: Shape) -> Self {
        let (width, height) = shape.size();
        let picture = gtk::Picture::builder()
            .content_fit(gtk::ContentFit::Cover)
            .build();
        let progress = gtk::ProgressBar::builder()
            .valign(gtk::Align::End)
            .margin_start(8)
            .margin_end(8)
            .margin_bottom(8)
            .visible(false)
            .build();
        let frame = gtk::Overlay::builder()
            .child(&super::fixed_picture(&picture, width, height))
            .overflow(gtk::Overflow::Hidden)
            .css_classes(if shape == Shape::Person {
                vec!["card", "person-card"]
            } else {
                vec!["card"]
            })
            .build();
        frame.add_overlay(&progress);
        let placeholder = super::placeholder_for(&picture, crate::ui::icons::IMAGE);
        frame.add_overlay(&placeholder);
        let downloaded = super::download_badge();
        downloaded.set_visible(false);
        frame.add_overlay(&downloaded);

        let title = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .max_width_chars(1)
            .margin_top(6)
            .css_classes(["card-title"])
            .build();
        let subtitle = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .max_width_chars(1)
            .css_classes(["dim-label", "caption"])
            .build();
        let unplayed = gtk::Label::builder()
            .css_classes(["unplayed-count", "caption", "numeric"])
            .visible(false)
            .build();
        let watched = gtk::Image::builder()
            .icon_name(crate::ui::icons::WATCHED)
            .valign(gtk::Align::Center)
            .css_classes(["watched-mark"])
            .visible(false)
            .build();
        let details = gtk::Box::builder().spacing(6).build();
        details.append(&subtitle);
        details.append(&unplayed);
        details.append(&watched);
        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .width_request(super::scaled(width))
            .halign(gtk::Align::Center)
            // The subtitle expands (status at the line's end); that must not
            // reach the rows and grids, or cards spread across a short row.
            .hexpand(false)
            .build();
        root.append(&frame);
        root.append(&title);
        root.append(&details);
        Card {
            root,
            picture,
            progress,
            placeholder,
            title,
            details,
            subtitle,
            unplayed,
            watched,
            downloaded,
            overview: None,
        }
    }

    /// A card with a hidden overview under its details line (see
    /// [`Card::set_overview`]).
    pub fn with_overview(shape: Shape) -> Self {
        let mut card = Self::new(shape);
        // Not a label: an inscription's size never follows its text. The
        // `card-overview` CSS makes it three lines tall, so all grid rows are
        // equally tall, whatever their summaries' length.
        let overview = gtk::Inscription::builder()
            .xalign(0.0)
            .yalign(0.0)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .text_overflow(gtk::InscriptionOverflow::EllipsizeEnd)
            .min_chars(1)
            .nat_chars(1)
            .margin_top(2)
            .css_classes(["dim-label", "caption", "card-overview"])
            .visible(false)
            .build();
        card.root.append(&overview);
        card.overview = Some(overview);
        card
    }

    pub fn from_root(root: &gtk::Box) -> Self {
        let frame: gtk::Overlay = child(root.first_child());
        let sized = frame.child().expect("card frame has a picture");
        let picture = super::fixed_picture_child(&sized).expect("card picture is pinned");
        let progress: gtk::ProgressBar = child(sized.next_sibling());
        let placeholder: gtk::Image = child(progress.next_sibling());
        let downloaded: gtk::Image = child(placeholder.next_sibling());
        let title: gtk::Label = child(frame.next_sibling());
        let details: gtk::Box = child(title.next_sibling());
        let subtitle: gtk::Label = child(details.first_child());
        let unplayed: gtk::Label = child(subtitle.next_sibling());
        let watched: gtk::Image = child(unplayed.next_sibling());
        let overview = details.next_sibling().and_downcast::<gtk::Inscription>();
        Card {
            root: root.clone(),
            picture,
            progress,
            placeholder,
            title,
            details,
            subtitle,
            unplayed,
            watched,
            downloaded,
            overview,
        }
    }

    /// Fills the overview with `item`'s summary, shown when `on`.
    /// Kept out of [`Card::bind`], which redraws cards in place.
    pub fn set_overview(&self, item: &BaseItem, on: bool) {
        if let Some(overview) = &self.overview {
            let markup = item.overview.as_deref().and_then(summary_markup);
            overview.set_markup(Some(markup.as_deref().unwrap_or_default()));
            self.show_overview(on);
        }
    }

    /// Shows or hides the overview filled in by [`Card::set_overview`]. An
    /// empty one keeps its space, so the rows stay even.
    pub fn show_overview(&self, on: bool) {
        if let Some(overview) = &self.overview {
            overview.set_visible(on);
        }
    }

    pub fn bind(&self, ui: &Ui, item: &BaseItem, shape: Shape) {
        let (title, subtitle) = labels(item, shape);
        self.title.set_label(&title);
        self.subtitle.set_label(&subtitle);
        match item.progress() {
            Some(fraction) => {
                self.progress.set_fraction(fraction);
                self.progress.set_visible(true);
            }
            None => self.progress.set_visible(false),
        }
        let played = item.played();
        let unplayed = item.unplayed_count();
        self.watched.set_visible(played);
        self.downloaded.set_visible(
            super::downloads::can_download(item)
                && crate::downloads::is_downloaded(ui.server_id(), &item.id),
        );
        self.unplayed.set_label(&if unplayed >= 1000 {
            "1k+".to_string()
        } else {
            unplayed.to_string()
        });
        self.unplayed.set_visible(unplayed > 0 && !played);
        self.details
            .set_visible(!subtitle.is_empty() || self.unplayed.is_visible() || played);
        self.placeholder
            .set_icon_name(Some(crate::ui::icons::placeholder(&item.item_type)));
        let (image, width) = card_image(item, shape);
        if image.is_none() && item.is_folder() {
            folder_cover(ui, &self.picture, &item.id, width);
        } else {
            // A recycled cell must not take a cover still loading for the
            // folder it showed before.
            // SAFETY: `FOLDER_KEY` is only ever stored and read as `String`.
            unsafe { self.picture.set_data(FOLDER_KEY, String::new()) };
            images::load(ui, &self.picture, image, width);
        }
    }
}

/// Right-click / long-press menu for a card: play, watched, favourite,
/// series. `item` is read at open time, since grid cells get recycled.
pub fn attach_menu(
    ui: &Ui,
    widget: &impl IsA<gtk::Widget>,
    item: impl Fn() -> Option<BaseItem> + 'static,
) {
    attach(ui, widget, item, false);
}

/// Like [`attach_menu`] for a widget on the item's own page (a season chip
/// on its series page): no "Open" or "Go to Series" back to where it is.
pub fn attach_menu_in_place(
    ui: &Ui,
    widget: &impl IsA<gtk::Widget>,
    item: impl Fn() -> Option<BaseItem> + 'static,
) {
    attach(ui, widget, item, true);
}

fn attach(
    ui: &Ui,
    widget: &impl IsA<gtk::Widget>,
    item: impl Fn() -> Option<BaseItem> + 'static,
    in_place: bool,
) {
    let item = std::rc::Rc::new(item);
    // Whether a menu opened: libraries have none, and then the press stays
    // unclaimed.
    let open = {
        let ui = ui.downgrade();
        let widget = widget.as_ref().downgrade();
        move || {
            let (Some(ui), Some(widget), Some(item)) = (ui.upgrade(), widget.upgrade(), item())
            else {
                return false;
            };
            if item.is_library() {
                return false;
            }
            show_menu_with(&ui, &widget, &item, in_place);
            true
        }
    };
    let open = std::rc::Rc::new(open);
    super::set_menu_opener(widget.as_ref(), {
        let open = open.clone();
        move |()| {
            open();
        }
    });
    let right_click = gtk::GestureClick::builder()
        .button(gtk::gdk::BUTTON_SECONDARY)
        .build();
    right_click.connect_pressed({
        let open = open.clone();
        move |gesture, _, _, _| {
            if open() {
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
        }
    });
    widget.add_controller(right_click);
    let long_press = gtk::GestureLongPress::new();
    long_press.connect_pressed(move |gesture, _, _| {
        if open() {
            gesture.set_state(gtk::EventSequenceState::Claimed);
        }
    });
    widget.add_controller(long_press);
}

/// Opens the card menu for `item` anchored on `widget` (also used by the
/// controller's context-menu button).
fn show_menu_with(ui: &Ui, widget: &gtk::Widget, item: &BaseItem, in_place: bool) {
    let entries = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .build();
    let popover = gtk::Popover::builder()
        .child(&entries)
        .has_arrow(true)
        .build();
    popover.set_parent(widget);
    popover.connect_closed(|popover| {
        // Parented per opening; let it go once closed.
        let popover = popover.clone();
        glib::idle_add_local_once(move || popover.unparent());
    });
    let add = |label: &str, action: Box<dyn Fn(&Ui)>| {
        let button = gtk::Button::builder()
            .label(label)
            .css_classes(["flat"])
            .build();
        if let Some(child) = button.child().and_downcast::<gtk::Label>() {
            child.set_xalign(0.0);
        }
        let ui = ui.downgrade();
        let popover = popover.downgrade();
        button.connect_clicked(move |_| {
            if let Some(popover) = popover.upgrade() {
                popover.popdown();
            }
            if let Some(ui) = ui.upgrade() {
                action(&ui);
            }
        });
        entries.append(&button);
    };
    if super::playlists::is_music(item) {
        if !item.is_audio() {
            let target = item.clone();
            add(
                "Play",
                Box::new(move |ui| ui.play_collection(&target, false)),
            );
            let target = item.clone();
            add(
                "Shuffle",
                Box::new(move |ui| ui.play_collection(&target, true)),
            );
        }
        if item.item_type != "Playlist" {
            let target = item.clone();
            add(
                "Instant Mix",
                Box::new(move |ui| ui.play_instant_mix(&target)),
            );
        }
        let target = item.clone();
        add(
            "Play Next",
            Box::new(move |ui| ui.queue_music(&target, true)),
        );
        let target = item.clone();
        add(
            "Add to Queue",
            Box::new(move |ui| ui.queue_music(&target, false)),
        );
        if item.item_type != "Playlist" {
            let target = item.clone();
            add(
                "Add to Playlist…",
                Box::new(move |ui| ui.add_to_playlist(&target)),
            );
        }
    }
    if item.is_playable() {
        let resume = item.resume_ticks();
        let target = item.clone();
        let label = if resume > 0 { "Resume" } else { "Play" };
        add(label, Box::new(move |ui| ui.play(&target, resume)));
    }
    if !in_place {
        let target = item.clone();
        add("Open", Box::new(move |ui| ui.open(&target)));
    }
    if matches!(item.item_type.as_str(), "Series" | "Season") {
        let target = item.clone();
        let label = if item.item_type == "Series" {
            "Download Series"
        } else {
            "Download Season"
        };
        add(
            label,
            Box::new(move |ui| {
                let target = target.clone();
                super::downloads::ask_quality(
                    ui,
                    &target.clone(),
                    ui.widget(),
                    move |ui, quality| super::downloads::start_episodes_of(ui, &target, quality),
                );
            }),
        );
    }
    if item.item_type == "Series" {
        let target = item.clone();
        add(
            "Auto-download…",
            Box::new(move |ui| ui.auto_download(&target, ui.widget())),
        );
    }
    if super::downloads::can_download(item) {
        let target = item.clone();
        if crate::downloads::find(ui.server_id(), &item.id).is_some() {
            add(
                "Delete Download",
                Box::new(move |ui| ui.delete_download(&target)),
            );
        } else if !super::downloads::is_running(&item.id) {
            add("Download", Box::new(move |ui| ui.download(&target)));
        }
    }
    if item.item_type != "Person" && !super::playlists::is_music(item) {
        let played = item.played();
        let target = item.clone();
        add(
            if played {
                "Mark as Unwatched"
            } else {
                "Mark as Watched"
            },
            Box::new(move |ui| ui.set_played(&target, !played)),
        );
    }
    if in_progress(item) {
        let id = item.id.clone();
        add(
            "Remove from Continue Watching",
            Box::new(move |ui| {
                let (client, user_id, id) = (ui.client(), ui.user_id(), id.clone());
                ui.update_item(
                    async move { client.hide_from_resume(&user_id, &id).await },
                    "Removed from Continue Watching",
                );
            }),
        );
    }
    let favorite = item.is_favorite();
    let target = item.clone();
    add(
        if favorite {
            "Remove from Favourites"
        } else {
            "Add to Favourites"
        },
        Box::new(move |ui| ui.set_favorite(&target, !favorite)),
    );
    if !in_place && let (Some(series_id), Some(series_name)) = (&item.series_id, &item.series_name)
    {
        let series = BaseItem {
            id: series_id.clone(),
            name: series_name.clone(),
            item_type: "Series".into(),
            ..Default::default()
        };
        add("Go to Series", Box::new(move |ui| ui.open(&series)));
    }
    popover.popup();
}

/// A video with a resume point that isn't watched: what Continue Watching
/// lists, so what "Remove from Continue Watching" applies to.
fn in_progress(item: &BaseItem) -> bool {
    item.is_playable()
        && !super::playlists::is_music(item)
        && item.resume_ticks() > 0
        && !item.played()
}

thread_local! {
    /// Folder id → the cover borrowed from its first title (`None`: none).
    static FOLDER_COVERS: std::cell::RefCell<std::collections::HashMap<String, Option<ImageRef>>> =
        Default::default();
}

const FOLDER_KEY: &str = "embyclientplus-folder-cover";

/// A folder without its own image shows its first title's cover, the way
/// Emby's web client does.
fn folder_cover(ui: &Ui, picture: &gtk::Picture, folder_id: &str, width: u32) {
    if let Some(cached) = FOLDER_COVERS.with(|c| c.borrow().get(folder_id).cloned()) {
        images::load(ui, picture, cached, width);
        return;
    }
    images::load(ui, picture, None, width);
    // SAFETY: this key is only ever stored and read as `String`.
    unsafe { picture.set_data(FOLDER_KEY, folder_id.to_string()) };
    let client = ui.client();
    let user_id = ui.user_id();
    let query = ItemQuery {
        parent_id: Some(folder_id.to_string()),
        include_types: Some("Series,Movie"),
        recursive: true,
        image_types: Some("Primary"),
        limit: 1,
        ..Default::default()
    };
    let folder_id = folder_id.to_string();
    let weak_ui = ui.downgrade();
    let picture = picture.downgrade();
    glib::spawn_future_local(async move {
        let result = spawn_tokio(async move { client.items(&user_id, &query).await }).await;
        let cover = match result {
            Ok(page) => page.items.first().and_then(BaseItem::poster),
            Err(e) => {
                tracing::debug!("folder cover for {folder_id} failed: {e:#}");
                return;
            }
        };
        FOLDER_COVERS.with(|c| c.borrow_mut().insert(folder_id.clone(), cover.clone()));
        let (Some(ui), Some(picture)) = (weak_ui.upgrade(), picture.upgrade()) else {
            return;
        };
        // SAFETY: see above; the cell may have been recycled meanwhile.
        let still_wanted = unsafe {
            picture
                .data::<String>(FOLDER_KEY)
                .is_some_and(|id| *id.as_ref() == folder_id)
        };
        if still_wanted {
            images::load(&ui, &picture, cover, width);
        }
    });
}

/// A card wrapped in a flat button, for home rows.
pub fn button(
    ui: &Ui,
    item: &BaseItem,
    shape: Shape,
    on_click: impl Fn() + 'static,
) -> gtk::Button {
    let card = Card::new(shape);
    card.bind(ui, item, shape);
    let button = gtk::Button::builder()
        .child(&card.root)
        .css_classes(["flat", "card-button"])
        .build();
    button.connect_clicked(move |_| on_click());
    // No opener at all for a library, so the controller's X finds none.
    if !item.is_library() {
        let target = item.clone();
        attach_menu(ui, &button, move || Some(target.clone()));
    }
    button
}

/// The artwork a card shows and the width to request it at.
pub(super) fn card_image(item: &BaseItem, shape: Shape) -> (Option<ImageRef>, u32) {
    match shape {
        Shape::Poster | Shape::Person | Shape::Square => (item.poster(), 300),
        Shape::Landscape => (item.landscape().or_else(|| item.poster()), 520),
        Shape::SeriesLandscape => (item.series_landscape().or_else(|| item.poster()), 520),
    }
}

/// Title and secondary line for a card: episodes show their series name
/// over "S1:E4 · Name"; everything else shows its name over the year.
pub(super) fn labels(item: &BaseItem, shape: Shape) -> (String, String) {
    if item.item_type == "Person" {
        return (item.name.clone(), item.role.clone().unwrap_or_default());
    }
    if matches!(item.item_type.as_str(), "MusicAlbum" | "Audio") {
        return (
            item.name.clone(),
            item.artist().unwrap_or_default().to_string(),
        );
    }
    match (item.item_type.as_str(), &item.series_name) {
        ("Episode", Some(series)) if matches!(shape, Shape::Landscape | Shape::SeriesLandscape) => {
            (series.clone(), item.episode_label())
        }
        _ => (
            item.name.clone(),
            item.production_year
                .map(|year| year.to_string())
                .unwrap_or_default(),
        ),
    }
}

/// An overview as one line of escaped markup: line breaks, `<br>` tags and
/// runs of whitespace become single spaces. `None` when there's nothing to
/// show.
pub(super) fn summary_markup(overview: &str) -> Option<String> {
    let mut text = String::with_capacity(overview.len());
    let mut rest = overview;
    while let Some(at) = rest.find('<') {
        text.push_str(&rest[..at]);
        let tag = &rest[at..];
        let br_end = tag.find('>').filter(|&end| {
            let inner = &tag[1..end];
            inner
                .get(..2)
                .is_some_and(|name| name.eq_ignore_ascii_case("br"))
                && inner[2..].chars().all(|c| c.is_whitespace() || c == '/')
        });
        match br_end {
            Some(end) => {
                text.push(' ');
                rest = &tag[end + 1..];
            }
            None => {
                text.push('<');
                rest = &tag[1..];
            }
        }
    }
    text.push_str(rest);
    let plain = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!plain.is_empty()).then(|| glib::markup_escape_text(&plain).to_string())
}

fn child<T: IsA<gtk::Widget>>(widget: Option<gtk::Widget>) -> T {
    widget
        .and_then(|widget| widget.downcast().ok())
        .expect("card widget tree has an unexpected shape")
}

#[cfg(test)]
mod tests {
    use super::{in_progress, summary_markup};
    use crate::emby::models::{BaseItem, UserItemData};

    fn item(item_type: &str, played: bool, position: i64) -> BaseItem {
        BaseItem {
            item_type: item_type.into(),
            user_data: Some(UserItemData {
                played,
                playback_position_ticks: position,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn only_unfinished_videos_can_leave_continue_watching() {
        assert!(in_progress(&item("Episode", false, 50)));
        assert!(in_progress(&item("Movie", false, 50)));
        assert!(!in_progress(&item("Movie", true, 50)));
        assert!(!in_progress(&item("Movie", false, 0)));
        assert!(!in_progress(&item("Audio", false, 50)));
        assert!(!in_progress(&item("Series", false, 50)));
    }

    #[test]
    fn summary_collapses_whitespace() {
        assert_eq!(
            summary_markup("  One\n\ntwo\t three\u{a0} four \r\n").as_deref(),
            Some("One two three four")
        );
    }

    #[test]
    fn summary_turns_br_tags_into_spaces() {
        assert_eq!(
            summary_markup("One<br>two<BR/>three<br />four<br\n>five").as_deref(),
            Some("One two three four five")
        );
        // Other tags and a lone `<` are text, escaped.
        assert_eq!(
            summary_markup("a <b>bold</b> <brave> 1 < 2").as_deref(),
            Some("a &lt;b&gt;bold&lt;/b&gt; &lt;brave&gt; 1 &lt; 2")
        );
    }

    #[test]
    fn summary_empty_is_none() {
        assert_eq!(summary_markup(""), None);
        assert_eq!(summary_markup(" \n\t"), None);
        assert_eq!(summary_markup("<br><br/>"), None);
    }

    #[test]
    fn summary_escapes_markup() {
        assert_eq!(
            summary_markup("Tom & Jerry's \"<plan>\"").as_deref(),
            Some("Tom &amp; Jerry&apos;s &quot;&lt;plan&gt;&quot;")
        );
    }
}
