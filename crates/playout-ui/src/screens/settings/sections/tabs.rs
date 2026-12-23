//! Settings › Library's tabs: the port of sections/Tabs.tsx.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::translate_vars;
use playout_shared::types::{LibraryTabDef, LibraryTabFilters, Settings};

use crate::components::button::{Button, ButtonVariant};
use crate::components::select_field::{SelectField, SelectFieldDirection, SelectFieldVariant};
use crate::components::sort_icon::with_sort_icons;
use crate::i18n::{use_language, use_t, T};
use crate::icons::{ChevronLeft, ChevronRight, Columns3, Plus, Star, Trash2};
use crate::input::focus::set_focus;
use crate::lib::controls::library_controls_filters;
use crate::lib::custom_filters::custom_filter_names;
use crate::lib::library::{hidden_games, visible_games};
use crate::lib::library_tabs::{
    empty_tab_filters, has_recommended_tab, move_tab, new_tab_def, platform_label_of, tab_name,
    NewTabDefOptions, RecommendedTab, MAX_LIBRARY_TABS_UI, RECOMMENDED_TABS,
};
use crate::lib::library_view::{library_sort_options, LibrarySort, LIBRARY_SORT_OPTIONS};
use crate::lib::platform_filters::{library_platform_filters, PlatformFilter};
use crate::lib::release_eras::{library_release_eras, ReleaseEra};
use crate::lib::steam_tags::{library_tag_filters, TagFilter};
use crate::lib::store_filters::{library_store_filters, platform_kind_of, StoreFilter};
use crate::react::*;
use crate::rt;
use crate::screens::library::filters_pill::FiltersPill;
use crate::screens::settings::common::fk;
use crate::state::custom_filters::use_custom_filters;
use crate::state::library::use_library_store;
use crate::state::library_tabs::{add_tab, library_tab_defs, set_tabs, AddTabOptions};
use crate::state::ui::SettingsSection;
use crate::store::Shared;

// Part of Settings › Library (the Library's tabs used to be a section of their own): its focus keys are the Library
// section's, under 'tabs:'.
fn tab_key(name: &str) -> String {
    fk(SettingsSection::Library, &format!("tabs:{name}"))
}

fn add_key() -> String {
    tab_key("add")
}

/// The choices the Filters menus offer: from every game, as the Library's All Games tab offers them.
struct FilterOptions {
    platform_label: Rc<dyn Fn(&str) -> String>,
    platform_options: Vec<PlatformFilter>,
    tag_options: Vec<TagFilter>,
    store_options: Vec<StoreFilter>,
    era_options: Vec<ReleaseEra>,
    controls_options: Vec<String>,
    hidden_count: usize,
    favorite_count: usize,
    recomp_count: usize,
    /// Filters > Custom: how many of the library's games each of the user's filters holds (by filter id).
    custom_counts: HashMap<String, usize>,
}

/// Add a tab without leaving Settings; focus goes to the new tab's Filters pill, to set its filters here.
fn add(def: LibraryTabDef) {
    let filters_key = tab_key(&format!("{}:filters", def.id));
    let added = add_tab(Some(def), Some(AddTabOptions { show: Some(false) }));
    if added.is_none() {
        return;
    }
    rt::set_timeout(0, move || set_focus(&filters_key));
}

fn add_recommended(tab: &RecommendedTab) {
    add(new_tab_def(
        NewTabDefOptions {
            filters: Some(tab.filters.clone()),
            sort: Some(tab.sort),
            playable_first: Some(tab.playable_first),
            ..Default::default()
        },
        None,
    ));
}

/// A sort order's name, in the language shown.
fn sort_label(sort: LibrarySort) -> String {
    LIBRARY_SORT_OPTIONS
        .iter()
        .find(|option| option.value == sort)
        .map_or_else(|| sort.to_string(), |option| option.label())
}

/// The Library's tabs, left to right: each named by its filters, with its sort and filters to change, moved left or
/// right, or deleted (one always stays). New tabs are All Games on Title A–Z with playable games first; the recommended
/// tabs are added with one press.
#[component]
pub fn LibraryTabsSettings(settings: Shared<Settings>) -> Element {
    let t = use_t();
    let games = use_library_store(|s| s.games.clone());
    let platforms = use_library_store(|s| s.platforms.clone());
    let platforms_by_id = use_library_store(|s| s.platforms_by_id.clone());
    let options = use_memo_with(
        (games, settings.clone(), platforms, platforms_by_id),
        |(games, settings, platforms, platforms_by_id)| {
            let settings: &Settings = settings;
            let visible = visible_games(games, Some(settings));
            let platform_label = platform_label_of(platforms_by_id.iter());
            Shared::new(FilterOptions {
                platform_options: library_platform_filters(&visible, platforms, |id: &str| {
                    platform_label(id)
                }),
                platform_label,
                tag_options: library_tag_filters(&visible),
                store_options: library_store_filters(&visible, &platform_kind_of(platforms_by_id)),
                era_options: library_release_eras(&visible),
                controls_options: library_controls_filters(&visible),
                hidden_count: hidden_games(games, Some(settings)).len(),
                favorite_count: visible.iter().filter(|g| g.favorite).count(),
                recomp_count: visible
                    .iter()
                    .filter(|g| g.metadata.recomp.is_some())
                    .count(),
                custom_counts: settings
                    .library
                    .custom_filters
                    .iter()
                    .map(|filter| {
                        let ids: HashSet<&String> = filter.game_ids.iter().collect();
                        let count = visible.iter().filter(|g| ids.contains(&g.id)).count();
                        (filter.id.clone(), count)
                    })
                    .collect(),
            })
        },
    );
    let defs: &[LibraryTabDef] = settings.ui.library_tabs.as_deref().unwrap_or_default();
    let full = defs.len() >= MAX_LIBRARY_TABS_UI;

    rsx! {
        div { class: "section",
            div { class: "section__title", {t.t("settingsTabs.title")} }
            p { class: "settings-note", {t.t("settingsTabs.note")} }
            // The tabs at the top of the Library always show their filters' icons (tab_strip.rs); the list below keeps
            // the names, which say what each tab is.
            for (index, def) in defs.iter().enumerate() {
                TabRow {
                    key: "{def.id}",
                    def: def.clone(),
                    first: index == 0,
                    last: index == defs.len() - 1,
                    only: defs.len() == 1,
                    options: options.clone(),
                }
            }
            div { class: "settings-row",
                div { class: "settings-row__text",
                    span { class: "settings-row__desc",
                        {if full {
                            t.tv("settingsTabs.full", translate_vars! { "max" => MAX_LIBRARY_TABS_UI })
                        } else {
                            t.t("settingsTabs.newTab")
                        }}
                    }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: add_key(),
                        icon: rsx! { Plus {} },
                        on_press: move |_: ()| add(new_tab_def(NewTabDefOptions::default(), None)),
                        aria_disabled: full,
                        {t.t("settingsTabs.add")}
                    }
                }
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsTabs.recommended.title")} }
            for (tab, added) in RECOMMENDED_TABS.iter().map(|tab| (tab, has_recommended_tab(defs, tab))) {
                div { key: "{tab.key}", class: "settings-card",
                    div { class: "settings-row",
                        span { class: "control__icon", Star {} }
                        div { class: "settings-row__text",
                            span { class: "settings-row__label", {tab.name()} }
                            span { class: "settings-row__desc",
                                {t.tv(
                                    "settingsTabs.recommended.description",
                                    translate_vars! {
                                        "description" => tab.description(),
                                        "sort" => sort_label(tab.sort),
                                    },
                                )}
                            }
                        }
                        div { class: "settings-row__actions",
                            Button {
                                focus_key: tab_key(&format!("recommended:{}", tab.key)),
                                icon: rsx! { Plus {} },
                                variant: if added { ButtonVariant::Ghost } else { ButtonVariant::Secondary },
                                aria_disabled: full,
                                on_press: move |_: ()| {
                                    if !full {
                                        add_recommended(tab);
                                    }
                                },
                                {t.t(if added {
                                    "settingsTabs.recommended.addAgain"
                                } else {
                                    "settingsTabs.recommended.add"
                                })}
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Change one tab, read fresh from the store (a burst of picks never works on a stale list).
fn change_tab(id: &str, change: impl FnOnce(&mut LibraryTabDef)) {
    let mut defs = library_tab_defs().to_vec();
    if let Some(def) = defs.iter_mut().find(|def| def.id == id) {
        change(def);
    }
    set_tabs(&defs);
}

/// `(value) => setFilter(name, value)`: the handler that puts what a Filters sub-menu picked into the tab.
fn filter_setter<V: 'static>(
    id: &str,
    set: fn(&mut LibraryTabFilters, V),
) -> impl FnMut(V) + 'static {
    let id = id.to_string();
    move |value: V| change_tab(&id, |def| set(&mut def.filters, value))
}

/// A tab's sort line: the sort, whether it is reversed and plays playable games first, and its search, as one sentence.
fn sort_line(def: &LibraryTabDef, sort_label: String, t: &T) -> String {
    let key = match (def.sort_reversed, def.playable_first) {
        (true, true) => Some("settingsTabs.row.sortReversedPlayableFirst"),
        (true, false) => Some("settingsTabs.row.sortReversed"),
        (false, true) => Some("settingsTabs.row.sortPlayableFirst"),
        (false, false) => None,
    };
    let line = match key {
        Some(key) => t.tv(key, translate_vars! { "sort" => sort_label }),
        None => sort_label,
    };
    match def.query.as_deref().filter(|query| !query.is_empty()) {
        Some(query) => t.tv(
            "settingsTabs.row.searching",
            translate_vars! { "sort" => line, "query" => query },
        ),
        None => line,
    }
}

/// One tab: its name and sort, Move left / right, the Sort and Filters pills, Delete.
#[component]
fn TabRow(
    def: LibraryTabDef,
    first: bool,
    last: bool,
    only: bool,
    options: Shared<FilterOptions>,
) -> Element {
    let t = use_t();
    let id = def.id.clone();
    let custom_filters = use_custom_filters();
    let custom_name = custom_filter_names(&custom_filters);
    let key = |name: &str| tab_key(&format!("{id}:{name}"));
    let on_sort = {
        let id = id.clone();
        move |sort: LibrarySort| {
            change_tab(&id, |def| {
                if def.sort == sort {
                    def.sort_reversed = !def.sort_reversed;
                } else {
                    def.sort = sort;
                    def.sort_reversed = false;
                }
            });
        }
    };
    let move_by = |delta: i32| {
        let id = id.clone();
        move |_: ()| set_tabs(&move_tab(&library_tab_defs(), &id, delta))
    };
    let remove = {
        let id = id.clone();
        move |_: ()| {
            if only {
                return;
            }
            let mut rest = library_tab_defs().to_vec();
            let index = rest.iter().position(|def| def.id == id);
            rest.retain(|def| def.id != id);
            set_tabs(&rest);
            // Focus moves to the tab that took this one's place (or the one before it), else to Add tab.
            let next = index
                .and_then(|index| rest.get(index).or(rest.last()))
                .map_or_else(add_key, |next| tab_key(&format!("{}:delete", next.id)));
            rt::set_timeout(0, move || set_focus(&next));
        }
    };
    // The Sort menu alphabetical in the language shown.
    let language = use_language();
    let sort_options = use_memo_with(language, |language| {
        with_sort_icons(&library_sort_options(Some(language)))
    });
    let filters = &def.filters;

    rsx! {
        div { class: "settings-card settings-tab",
            div { class: "settings-row",
                span { class: "control__icon", Columns3 {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label",
                        {tab_name(filters, Some(&*options.platform_label), Some(&custom_name))}
                    }
                    span { class: "settings-row__value", {sort_line(&def, sort_label(def.sort), &t)} }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: key("left"),
                        variant: ButtonVariant::Ghost,
                        icon: rsx! { ChevronLeft {} },
                        aria_label: t.t("settingsTabs.row.moveLeft"),
                        title: t.t("settingsTabs.row.moveLeft"),
                        aria_disabled: first,
                        on_press: move_by(-1),
                    }
                    Button {
                        focus_key: key("right"),
                        variant: ButtonVariant::Ghost,
                        icon: rsx! { ChevronRight {} },
                        aria_label: t.t("settingsTabs.row.moveRight"),
                        title: t.t("settingsTabs.row.moveRight"),
                        aria_disabled: last,
                        on_press: move_by(1),
                    }
                    SelectField {
                        focus_key: key("sort"),
                        variant: SelectFieldVariant::Pill,
                        class: "settings-tab__sort".to_string(),
                        label: t.t("settingsTabs.row.sort"),
                        value: def.sort,
                        options: sort_options,
                        direction: if def.sort_reversed {
                            SelectFieldDirection::Up
                        } else {
                            SelectFieldDirection::Down
                        },
                        on_change: on_sort,
                    }
                    FiltersPill {
                        focus_key: key("filters"),
                        platforms: filters.platforms.clone(),
                        platform_options: options.platform_options.clone(),
                        on_platforms: filter_setter(&id, |f, v: Vec<String>| f.platforms = v),
                        tags: filters.tags.clone(),
                        tag_options: options.tag_options.clone(),
                        on_tags: filter_setter(&id, |f, v: Vec<String>| f.tags = v),
                        stores: filters.stores.clone(),
                        store_options: options.store_options.clone(),
                        on_stores: filter_setter(&id, |f, v: Vec<String>| f.stores = v),
                        eras: filters.eras.clone(),
                        era_options: options.era_options.clone(),
                        on_eras: filter_setter(&id, |f, v: Vec<String>| f.eras = v),
                        sizes: filters.sizes.clone(),
                        on_sizes: filter_setter(&id, |f, v: Vec<String>| f.sizes = v),
                        hltb: filters.hltb.clone(),
                        on_hltb: filter_setter(&id, |f, v: Vec<String>| f.hltb = v),
                        difficulty: filters.difficulty.clone().unwrap_or_default(),
                        on_difficulty: filter_setter(&id, |f, v: Vec<String>| f.difficulty = Some(v)),
                        reviews: filters.reviews.clone().unwrap_or_default(),
                        on_reviews: filter_setter(&id, |f, v: Vec<String>| f.reviews = Some(v)),
                        controls: filters.controls.clone(),
                        controls_options: options.controls_options.clone(),
                        on_controls: filter_setter(&id, |f, v: Vec<String>| f.controls = v),
                        players: filters.players.clone(),
                        on_players: filter_setter(&id, |f, v: Vec<String>| f.players = v),
                        online: filters.online.clone(),
                        on_online: filter_setter(&id, |f, v: Vec<String>| f.online = v),
                        hidden: filters.hidden,
                        on_hidden: filter_setter(&id, |f, v: bool| f.hidden = v),
                        hidden_count: options.hidden_count,
                        favorites: filters.favorites,
                        on_favorites: filter_setter(&id, |f, v: bool| f.favorites = v),
                        favorite_count: options.favorite_count,
                        recomp: filters.recomp,
                        on_recomp: filter_setter(&id, |f, v: bool| f.recomp = v),
                        recomp_count: options.recomp_count,
                        developers: filters.developers.clone().unwrap_or_default(),
                        on_developers: filter_setter(&id, |f, v: Vec<String>| f.developers = Some(v)),
                        publishers: filters.publishers.clone().unwrap_or_default(),
                        on_publishers: filter_setter(&id, |f, v: Vec<String>| f.publishers = Some(v)),
                        custom: filters.custom.clone().unwrap_or_default(),
                        on_custom: filter_setter(&id, |f, v: Vec<String>| f.custom = Some(v)),
                        custom_counts: options.custom_counts.clone(),
                        on_clear_filters: filter_setter(&id, |f, _: ()| *f = empty_tab_filters()),
                    }
                    Button {
                        focus_key: key("delete"),
                        variant: ButtonVariant::Ghost,
                        icon: rsx! { Trash2 {} },
                        aria_label: t.t("settingsTabs.row.delete"),
                        title: t.t(if only {
                            "settingsTabs.row.lastTab"
                        } else {
                            "settingsTabs.row.delete"
                        }),
                        aria_disabled: only,
                        on_press: remove,
                    }
                }
            }
        }
    }
}
