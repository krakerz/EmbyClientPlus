//! Home: libraries, Continue Watching, Next Up, and Latest per library.

use std::cell::Cell;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use super::card::{self, Shape};
use super::rows::{Click, More, row};
use super::{Ui, clear, loading, reload_on_show, scrolled_page};
use crate::emby::models::BaseItem;
use crate::runtime::spawn_tokio;

const ROW_LIMIT: usize = 20;

/// Libraries whose Latest row is worth showing.
fn has_latest_row(view: &BaseItem) -> bool {
    matches!(
        view.collection_type.as_deref(),
        Some("movies" | "tvshows" | "homevideos" | "musicvideos" | "music") | None
    )
}

struct HomeData {
    views: Vec<BaseItem>,
    /// Libraries hidden from Home (Profile), still reachable from the end
    /// of the Libraries row.
    hidden: Vec<BaseItem>,
    resume: Vec<BaseItem>,
    next_up: Vec<BaseItem>,
    /// Each library's view, with its newest items.
    latest: Vec<(BaseItem, Vec<BaseItem>)>,
}

/// What Home shows now and which load may still apply.
#[derive(Default)]
struct HomeState {
    /// Bumped per load; an older reply is dropped.
    seq: Cell<u64>,
    /// Fingerprint of the current rows; `None` before the first build or after an error.
    shown: Cell<Option<u64>>,
}

pub fn page(ui: &Ui) -> adw::NavigationPage {
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(24)
        .margin_top(12)
        .margin_bottom(24)
        .build();

    let header = adw::HeaderBar::new();
    let search = gtk::Button::builder()
        .icon_name(crate::ui::icons::SEARCH)
        .tooltip_text("Search")
        .build();
    header.pack_start(&search);
    let favorites = gtk::Button::builder()
        .icon_name(crate::ui::icons::FAVORITE)
        .tooltip_text("Favorites")
        .build();
    header.pack_start(&favorites);
    // Search starts right here in the header; Enter (or the search button)
    // opens the results page.
    let search_entry = gtk::SearchEntry::builder()
        .placeholder_text("Search movies, shows, episodes")
        .width_request(320)
        .build();
    let search_bar = gtk::Revealer::builder()
        .transition_type(gtk::RevealerTransitionType::SlideRight)
        .child(&search_entry)
        .build();
    header.pack_start(&search_bar);
    let weak = ui.downgrade();
    favorites.connect_clicked(move |_| {
        if let Some(ui) = weak.upgrade() {
            ui.open_favorites();
        }
    });
    let menu = gio::Menu::new();
    menu.append(Some("Refresh"), Some("home.refresh"));
    menu.append(Some("History"), Some("home.history"));
    menu.append(Some("Downloads"), Some("home.downloads"));
    menu.append(Some("Preferences"), Some("home.preferences"));
    menu.append(Some("Log Out"), Some("home.logout"));
    // Easier with a controller than Steam's own menu.
    menu.append(Some("Quit"), Some("home.quit"));
    header.pack_end(
        &gtk::MenuButton::builder()
            .icon_name(crate::ui::icons::MENU)
            .menu_model(&menu)
            .build(),
    );
    header.pack_end(&super::profile::button(ui));
    header.pack_end(&ui_scale_buttons(ui));

    let page = scrolled_page("Home", Some("home"), &header, &content);

    let submit = {
        let (weak, entry, bar) = (ui.downgrade(), search_entry.clone(), search_bar.clone());
        move || {
            let term = entry.text().trim().to_string();
            if term.is_empty() {
                return false;
            }
            if let Some(ui) = weak.upgrade() {
                ui.open_search(&term);
            }
            entry.set_text("");
            bar.set_reveal_child(false);
            true
        }
    };
    let show_search = {
        let (entry, bar) = (search_entry.clone(), search_bar.clone());
        move || {
            bar.set_reveal_child(true);
            entry.grab_focus();
        }
    };
    search.connect_clicked({
        let (submit, show_search, bar) = (submit.clone(), show_search.clone(), search_bar.clone());
        move |_| {
            if !bar.reveals_child() {
                show_search();
            } else if !submit() {
                bar.set_reveal_child(false);
            }
        }
    });
    search_entry.connect_activate(move |_| {
        submit();
    });
    search_entry.connect_stop_search({
        let bar = search_bar.clone();
        move |entry| {
            entry.set_text("");
            bar.set_reveal_child(false);
        }
    });
    ui.set_search_starter(show_search);

    let state = Rc::new(HomeState::default());
    let actions = gio::SimpleActionGroup::new();
    let refresh = gio::SimpleAction::new("refresh", None);
    refresh.connect_activate({
        let weak = ui.downgrade();
        let content = content.clone();
        let state = state.clone();
        move |_, _| {
            if let Some(ui) = weak.upgrade() {
                load(&ui, &content, &state);
            }
        }
    });
    let logout = gio::SimpleAction::new("logout", None);
    logout.connect_activate({
        let weak = ui.downgrade();
        move |_, _| {
            if let Some(ui) = weak.upgrade() {
                ui.logout();
            }
        }
    });
    actions.add_action(&refresh);
    let preferences = gio::SimpleAction::new("preferences", None);
    preferences.connect_activate(glib::clone!(
        #[weak]
        content,
        move |_, _| super::preferences::show(&content)
    ));
    actions.add_action(&preferences);
    let history = gio::SimpleAction::new("history", None);
    history.connect_activate({
        let weak = ui.downgrade();
        move |_, _| {
            if let Some(ui) = weak.upgrade() {
                ui.open_history();
            }
        }
    });
    actions.add_action(&history);
    let downloads = gio::SimpleAction::new("downloads", None);
    downloads.connect_activate({
        let weak = ui.downgrade();
        move |_, _| {
            if let Some(ui) = weak.upgrade() {
                ui.open_downloads();
            }
        }
    });
    actions.add_action(&downloads);
    actions.add_action(&logout);
    let quit = gio::SimpleAction::new("quit", None);
    quit.connect_activate(glib::clone!(
        #[weak]
        content,
        move |_, _| {
            // Closing the window runs the usual shutdown (playback reported
            // stopped, the SVP Manager we started stopped).
            if let Some(window) = content.root().and_downcast::<gtk::Window>() {
                super::window::shut_down(&window);
            }
        }
    ));
    actions.add_action(&quit);
    page.insert_action_group("home", Some(&actions));

    // Home always reloads when you come back to it.
    reload_on_show(ui, &page, {
        let weak = ui.downgrade();
        let content = content.clone();
        let state = state.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                load(&ui, &content, &state);
            }
        }
    });

    content.append(&loading());
    load(ui, &content, &state);
    page
}

fn load(ui: &Ui, content: &gtk::Box, state: &Rc<HomeState>) {
    let seq = state.seq.get() + 1;
    state.seq.set(seq);
    let client = ui.client();
    let user_id = ui.user_id();
    let weak = ui.downgrade();
    let content = content.clone();
    let state = state.clone();
    glib::spawn_future_local(async move {
        let result = spawn_tokio(async move {
            let (views, folders, settings, resume, next_up) = tokio::join!(
                client.views(&user_id),
                client.media_folders(),
                client.view_settings(&user_id),
                client.resume(&user_id, None, ROW_LIMIT),
                client.next_up(&user_id, None, ROW_LIMIT),
            );
            let mut views = views?;
            crate::library_langs::remember_libraries(&views);
            // Without them, everything shows in the server's order.
            let settings = settings.unwrap_or_else(|e| {
                tracing::warn!("library display settings failed: {e:#}");
                Default::default()
            });
            settings.sort(&mut views);
            let mut latest_tasks = tokio::task::JoinSet::new();
            for (index, view) in views
                .iter()
                .filter(|v| has_latest_row(v) && settings.shows_latest(v))
                .enumerate()
            {
                let client = client.clone();
                let user_id = user_id.clone();
                let view = view.clone();
                latest_tasks.spawn(async move {
                    let items = client.latest(&user_id, &view.id, ROW_LIMIT).await;
                    (index, view, items)
                });
            }
            let mut latest = Vec::new();
            while let Some(joined) = latest_tasks.join_next().await {
                let (index, view, items) = joined?;
                match items {
                    Ok(items) if !items.is_empty() => latest.push((index, view, items)),
                    Ok(_) => {}
                    Err(e) => tracing::warn!("latest in {} failed: {e:#}", view.name),
                }
            }
            latest.sort_by_key(|(index, _, _)| *index);
            let shown = settings.libraries_row(&views);
            // The views leave hidden libraries out; the media folders don't
            // (but have no channels, which `views` covers).
            let same =
                |a: &BaseItem, b: &BaseItem| a.id == b.id || (a.guid.is_some() && a.guid == b.guid);
            let mut hidden: Vec<BaseItem> = Vec::new();
            for library in views.iter().cloned().chain(folders.unwrap_or_else(|e| {
                tracing::warn!("library list failed: {e:#}");
                Vec::new()
            })) {
                if library.collection_type.as_deref() != Some("livetv")
                    && !shown.iter().any(|s| same(s, &library))
                    && !hidden.iter().any(|h| same(h, &library))
                {
                    hidden.push(library);
                }
            }
            Ok::<_, anyhow::Error>(HomeData {
                hidden,
                views: shown,
                // A failed secondary row shouldn't blank the whole page.
                resume: resume.unwrap_or_else(|e| {
                    tracing::warn!("resume row failed: {e:#}");
                    Vec::new()
                }),
                next_up: next_up.unwrap_or_else(|e| {
                    tracing::warn!("next up row failed: {e:#}");
                    Vec::new()
                }),
                latest: latest
                    .into_iter()
                    .map(|(_, view, items)| (view, items))
                    .collect(),
            })
        })
        .await;

        let page = content
            .ancestor(adw::NavigationPage::static_type())
            .and_downcast::<adw::NavigationPage>();
        // Applied after any slide: a rebuild inside one stutters it. An
        // outgoing Home queues it until it is back, by when it is stale.
        let apply = move || {
            let Some(ui) = weak.upgrade() else { return };
            // A newer load started (Home came back into view again).
            if state.seq.get() != seq {
                return;
            }
            match result {
                Ok(data) => show(&ui, &content, &state, data),
                Err(e) => {
                    state.shown.set(None);
                    clear(&content);
                    tracing::warn!("Could not load home: {e:#}");
                    content.append(&unreachable(&ui, &content, &state));
                }
            }
        };
        match page {
            Some(page) => super::when_settled(&page, "home.show", apply),
            None => apply(),
        }
    });
}

/// Home when the server can't be reached: try again, or watch downloads.
fn unreachable(ui: &Ui, content: &gtk::Box, state: &Rc<HomeState>) -> adw::StatusPage {
    let buttons = gtk::Box::builder()
        .spacing(12)
        .halign(gtk::Align::Center)
        .build();
    let retry = gtk::Button::builder()
        .label("Try Again")
        .css_classes(["pill"])
        .build();
    retry.connect_clicked({
        let (weak, content) = (ui.downgrade(), content.downgrade());
        let state = state.clone();
        move |_| {
            if let (Some(ui), Some(content)) = (weak.upgrade(), content.upgrade()) {
                clear(&content);
                content.append(&loading());
                load(&ui, &content, &state);
            }
        }
    });
    buttons.append(&retry);
    let downloaded = crate::downloads::list().len();
    if downloaded > 0 {
        let open = gtk::Button::builder()
            .label(format!("Downloads ({downloaded})"))
            .css_classes(["pill", "suggested-action"])
            .build();
        let weak = ui.downgrade();
        open.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.open_downloads();
            }
        });
        buttons.append(&open);
    }
    adw::StatusPage::builder()
        .icon_name(crate::ui::icons::DOWNLOAD)
        .title("Can't reach your Emby server")
        .description(if downloaded > 0 {
            "Your downloads still play offline"
        } else {
            "Check that the server is on and reachable, then try again"
        })
        .child(&buttons)
        .vexpand(true)
        .build()
}

/// A card at the end of the Libraries row opening the libraries hidden
/// from Home.
fn more_libraries(ui: &Ui, hidden: Vec<BaseItem>) -> gtk::Button {
    let (width, height) = Shape::Landscape.size();
    let icon = gtk::Image::builder()
        .icon_name(crate::ui::icons::FOLDER)
        .pixel_size(48)
        .css_classes(["dim-label"])
        .build();
    let frame = gtk::CenterBox::builder()
        .width_request(super::scaled(width))
        .height_request(super::scaled(height))
        .css_classes(["card"])
        .halign(gtk::Align::Start)
        .build();
    // Centred, not expanded: expanding would spread up and widen the card.
    icon.set_halign(gtk::Align::Center);
    icon.set_valign(gtk::Align::Center);
    frame.set_halign(gtk::Align::Start);
    frame.set_center_widget(Some(&icon));
    let title = gtk::Label::builder()
        .label(format!("More Libraries ({})", hidden.len()))
        .xalign(0.0)
        .margin_top(6)
        .css_classes(["card-title"])
        .build();
    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .build();
    body.append(&frame);
    body.append(&title);
    let button = gtk::Button::builder()
        .child(&body)
        .tooltip_text("Libraries hidden from Home (Profile)")
        .css_classes(["flat", "card-button"])
        .valign(gtk::Align::Start)
        .hexpand(false)
        .build();
    let weak = ui.downgrade();
    button.connect_clicked(move |_| {
        let Some(ui) = weak.upgrade() else { return };
        let grid = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .halign(gtk::Align::Center)
            .homogeneous(true)
            .row_spacing(12)
            .column_spacing(12)
            .margin_top(12)
            .margin_start(12)
            .margin_end(12)
            .valign(gtk::Align::Start)
            .build();
        for library in &hidden {
            let (weak, target) = (ui.downgrade(), library.clone());
            grid.append(&super::card::button(
                &ui,
                library,
                Shape::Landscape,
                move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.open(&target);
                    }
                },
            ));
        }
        ui.push(&scrolled_page(
            "More Libraries",
            None,
            &adw::HeaderBar::new(),
            &grid,
        ));
    });
    button
}

fn show(ui: &Ui, content: &gtk::Box, state: &HomeState, data: HomeData) {
    let _probe = super::frame_probe::note("home.show");
    let settings = crate::config::Settings::load().unwrap_or_default();
    let show_more = settings.home.show_more_libraries;
    let episodes = Shape::episodes_from(&settings);
    let print = fingerprint(
        &data,
        &Inputs {
            show_more,
            episodes,
            ui_scale: super::ui_scale(),
            data_generation: ui.data_generation(),
        },
        |item| {
            super::downloads::can_download(item)
                && crate::downloads::is_downloaded(ui.server_id(), &item.id)
        },
    );
    // Nothing on it changed: keep the widgets, and focus stays put.
    if state.shown.get() == Some(print) {
        tracing::debug!("home.show skipped: unchanged");
        return;
    }
    // Rebuilt: the cursor returns to its spot (same row, same card) instead
    // of the first tile. Focus in the header (the search field) isn't
    // touched by the rebuild and stays: re-grabbing it would select the
    // typed text, and a card would close Steam's keyboard.
    let page = content
        .ancestor(adw::NavigationPage::static_type())
        .and_downcast::<adw::NavigationPage>();
    let in_header = content
        .root()
        .and_then(|root| root.focus())
        .zip(page.as_ref())
        .is_some_and(|(focus, page)| focus.is_ancestor(page) && !focus.is_ancestor(content));
    let mark = page
        .filter(|_| !in_header)
        .and_then(|page| super::gamepad::mark_page_cursor(&page));
    clear(content);
    let more =
        (show_more && !data.hidden.is_empty()).then(|| more_libraries(ui, data.hidden.clone()));
    if !data.views.is_empty() || more.is_some() {
        content.append(&super::rows::row_ending(
            ui,
            "Libraries",
            &data.views,
            Shape::Landscape,
            Click::Open,
            More::None,
            more.as_ref().map(|b| b.upcast_ref()),
        ));
    }
    if !data.resume.is_empty() {
        content.append(&row(
            ui,
            "Continue Watching",
            &data.resume,
            episodes,
            Click::Resume,
            More::Resume(None),
        ));
    }
    if !data.next_up.is_empty() {
        content.append(&row(
            ui,
            "Next Up",
            &data.next_up,
            episodes,
            Click::Open,
            More::NextUp(None),
        ));
    }
    for (library, items) in &data.latest {
        content.append(&row(
            ui,
            &format!("Latest in {}", library.name),
            items,
            if library.collection_type.as_deref() == Some("music") {
                Shape::Square
            } else {
                Shape::Poster
            },
            Click::Open,
            More::Library(Box::new(library.clone())),
        ));
    }
    state.shown.set(Some(print));
    if let Some(mark) = mark {
        mark.restore();
    }
}

/// What besides the data decides how Home looks.
struct Inputs {
    show_more: bool,
    episodes: Shape,
    ui_scale: f64,
    data_generation: u64,
}

/// A hash of everything Home renders, in the order `show` builds it, so an
/// unchanged reload can skip the rebuild. `downloaded` is the card badge.
fn fingerprint(data: &HomeData, inputs: &Inputs, downloaded: impl Fn(&BaseItem) -> bool) -> u64 {
    let mut h = DefaultHasher::new();
    // `show_more` only shows with hidden libraries to show.
    let more = inputs.show_more && !data.hidden.is_empty();
    more.hash(&mut h);
    std::mem::discriminant(&inputs.episodes).hash(&mut h);
    inputs.ui_scale.to_bits().hash(&mut h);
    inputs.data_generation.hash(&mut h);
    let row = |h: &mut DefaultHasher, title: &str, items: &[BaseItem], shape: Shape| {
        title.hash(h);
        items.len().hash(h);
        for item in items {
            item.id.hash(h);
            item.item_type.hash(h);
            item.is_folder().hash(h);
            card::labels(item, shape).hash(h);
            // `ImageRef` holds no map, so its Debug form is stable; a whole
            // `BaseItem`'s isn't (HashMap fields).
            format!("{:?}", card::card_image(item, shape)).hash(h);
            item.progress().map(f64::to_bits).hash(h);
            item.resume_ticks().hash(h);
            item.played().hash(h);
            item.unplayed_count().hash(h);
            item.is_favorite().hash(h);
            downloaded(item).hash(h);
        }
    };
    row(&mut h, "Libraries", &data.views, Shape::Landscape);
    if more {
        data.hidden.len().hash(&mut h);
        for library in &data.hidden {
            library.id.hash(&mut h);
            library.name.hash(&mut h);
        }
    }
    row(&mut h, "Continue Watching", &data.resume, inputs.episodes);
    row(&mut h, "Next Up", &data.next_up, inputs.episodes);
    for (library, items) in &data.latest {
        library.id.hash(&mut h);
        library.name.hash(&mut h);
        library.collection_type.hash(&mut h);
        let shape = if library.collection_type.as_deref() == Some("music") {
            Shape::Square
        } else {
            Shape::Poster
        };
        row(&mut h, "Latest", items, shape);
    }
    h.finish()
}

/// Reset, smaller, bigger: the UI scale, saved for the next start.
fn ui_scale_buttons(ui: &Ui) -> gtk::Box {
    let reset = gtk::Button::builder()
        .icon_name(crate::ui::icons::RESET)
        .build();
    let smaller = gtk::Button::builder()
        .icon_name("list-remove-symbolic")
        .build();
    let bigger = gtk::Button::builder()
        .icon_name("list-add-symbolic")
        .build();
    let buttons = gtk::Box::builder().spacing(2).build();
    buttons.append(
        &gtk::Label::builder()
            .label(format!("v{}", crate::update::current_version()))
            .margin_end(4)
            .css_classes(["dim-label", "caption-heading"])
            .build(),
    );
    for button in [&reset, &smaller, &bigger] {
        buttons.append(button);
    }
    let refresh = {
        let (reset, smaller, bigger) = (reset.downgrade(), smaller.downgrade(), bigger.downgrade());
        move || {
            let (Some(reset), Some(smaller), Some(bigger)) =
                (reset.upgrade(), smaller.upgrade(), bigger.upgrade())
            else {
                return;
            };
            let scale = super::ui_scale();
            let percent = (scale * 100.0).round();
            reset.set_tooltip_text(Some(&format!("Reset UI size ({percent}% now)")));
            smaller.set_tooltip_text(Some(&format!("Smaller UI ({percent}% now)")));
            bigger.set_tooltip_text(Some(&format!("Bigger UI ({percent}% now)")));
            reset.set_sensitive((scale - 1.0).abs() > 0.001);
            smaller.set_sensitive(scale > super::UI_SCALE_MIN + 0.001);
            bigger.set_sensitive(scale < super::UI_SCALE_MAX - 0.001);
        }
    };
    refresh();
    let change = {
        let weak = ui.downgrade();
        move |target: Option<f64>| {
            let scale = target.unwrap_or(1.0);
            // Whole steps, so repeated presses never drift (1.1 + 0.1 ...).
            // Divided, not multiplied, so 0.7 is stored as 0.7.
            let scale = ((scale / super::UI_SCALE_STEP).round() / super::UI_SCALE_STEP.recip())
                .clamp(super::UI_SCALE_MIN, super::UI_SCALE_MAX);
            super::apply_ui_scale(scale);
            if let Err(e) = crate::config::Settings::update(|s| s.window.ui_scale = scale) {
                tracing::warn!("could not save the UI scale: {e:#}");
            }
            // Pages rebuild with the new artwork sizes.
            if let Some(ui) = weak.upgrade() {
                ui.data_changed();
            }
            refresh();
        }
    };
    let change = std::rc::Rc::new(change);
    reset.connect_clicked({
        let change = change.clone();
        move |_| change(None)
    });
    smaller.connect_clicked({
        let change = change.clone();
        move |_| change(Some(super::ui_scale() - super::UI_SCALE_STEP))
    });
    bigger.connect_clicked(move |_| change(Some(super::ui_scale() + super::UI_SCALE_STEP)));
    buttons
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emby::models::UserItemData;

    fn item(id: &str) -> BaseItem {
        BaseItem {
            id: id.into(),
            name: format!("Item {id}"),
            item_type: "Movie".into(),
            ..Default::default()
        }
    }

    fn data() -> HomeData {
        HomeData {
            views: vec![item("lib")],
            hidden: Vec::new(),
            resume: vec![item("a"), item("b")],
            next_up: vec![item("c")],
            latest: vec![(item("lib"), vec![item("d")])],
        }
    }

    fn inputs() -> Inputs {
        Inputs {
            show_more: false,
            episodes: Shape::Landscape,
            ui_scale: 1.0,
            data_generation: 3,
        }
    }

    fn print(data: &HomeData, inputs: &Inputs) -> u64 {
        fingerprint(data, inputs, |_| false)
    }

    #[test]
    fn equal_data_gives_an_equal_print() {
        assert_eq!(print(&data(), &inputs()), print(&data(), &inputs()));
    }

    #[test]
    fn what_a_card_shows_changes_the_print() {
        let base = print(&data(), &inputs());

        let mut played = data();
        played.resume[0].user_data = Some(UserItemData {
            played: true,
            ..Default::default()
        });
        assert_ne!(print(&played, &inputs()), base, "played");

        let mut art = data();
        art.next_up[0]
            .image_tags
            .insert("Primary".into(), "new-tag".into());
        assert_ne!(print(&art, &inputs()), base, "image tag");

        let mut swapped = data();
        swapped.resume.swap(0, 1);
        assert_ne!(print(&swapped, &inputs()), base, "row order");

        let downloaded = fingerprint(&data(), &inputs(), |item| item.id == "d");
        assert_ne!(downloaded, base, "downloaded badge");
    }

    #[test]
    fn inputs_change_the_print() {
        let base = print(&data(), &inputs());
        let scaled = Inputs {
            ui_scale: 1.1,
            ..inputs()
        };
        assert_ne!(print(&data(), &scaled), base, "ui_scale");
        let changed = Inputs {
            data_generation: 4,
            ..inputs()
        };
        assert_ne!(print(&data(), &changed), base, "data_generation");
    }

    #[test]
    fn show_more_counts_only_with_hidden_libraries() {
        let more = Inputs {
            show_more: true,
            ..inputs()
        };
        assert_eq!(print(&data(), &more), print(&data(), &inputs()));
        let mut hidden = data();
        hidden.hidden.push(item("secret"));
        assert_ne!(print(&hidden, &more), print(&hidden, &inputs()));
    }
}
