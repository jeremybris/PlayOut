//! The Library header's Filters pill, its menu and the menu's sub-menus: the port of FiltersPill.tsx. Settings >
//! Library shows one per tab too.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::LazyLock;

use dioxus::core::Task;
use dioxus::prelude::*;
use playout_shared::difficulty::{difficulty_label, DIFFICULTIES};
use playout_shared::translate_vars;
use playout_shared::types::{CustomFilter, LibraryTabFilters};
use regex::Regex;

use super::keys::CATEGORY_KEY;
use crate::components::console_icon::ConsoleIcon;
use crate::components::genre_icon::GenreIcon;
use crate::components::menu_item::{Menu, MenuItem};
use crate::cx;
use crate::dom::{self, use_node_ref, DomRect, ListenOptions, NodeRef};
use crate::hooks::use_action_handlers::{use_action_handlers_on_layer, LayerContext};
use crate::hooks::use_focus_layer::{use_focus_layer, FocusLayerOptions};
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::{use_language, use_t, T};
use crate::icons::{Check, ChevronDown, ChevronLeft, Palette, Pencil, Trash2, X};
use crate::input::actions::{ActionHandler, ActionHandlers, ButtonAction};
use crate::input::focus::{
    does_focusable_exist, get_current_focus_key, set_focus, Direction, FocusContext,
};
use crate::lib::controls::{controls_filter_label, CONTROLS_FILTERS};
use crate::lib::custom_filter_icons::CustomFilterIconView;
use crate::lib::custom_filters::{custom_filter_names, known_custom_ids};
use crate::lib::filter_choice_icons::{
    controls_choice_icon, custom_choice_icon, difficulty_choice_icon, era_choice_icon,
    favorites_icon, hidden_icon, hltb_choice_icon, local_choice_icon, online_choice_icon,
    recomp_icon, review_choice_icon, size_choice_icon, store_choice_icon, tinted,
};
use crate::lib::filter_colors::GENRE_COLORS;
use crate::lib::hltb::HLTB_BUCKETS;
use crate::lib::install_size::SIZE_BUCKETS;
use crate::lib::library_tabs::{without_choice, TabChoice};
use crate::lib::library_view::{
    filter_choice_count, limited_choice_count, toggle_choice, FilterChoiceInput, MAX_FILTER_CHOICES,
};
use crate::lib::local_multiplayer::{
    local_multiplayer_label, LAN_PARTY, LOCAL_ALL, LOCAL_LENGTH_CHOICES, PLAYER_BANDS, SPLIT_SCREEN,
};
use crate::lib::online_multiplayer::{online_multiplayer_label, ONLINE_CHOICES};
use crate::lib::platform_filters::{
    all_rom_platforms_label, pick_platform, PlatformFilter, ALL_ROM_PLATFORMS,
};
use crate::lib::platforms::base_collator;
use crate::lib::popup_openers::register_popup_opener;
use crate::lib::release_eras::{release_era_label, ReleaseEra};
use crate::lib::reviews::{review_band_label, REVIEW_BANDS};
use crate::lib::steam_tags::{tag_filter_label, TagFilter};
use crate::lib::store_filters::{
    all_stores_label, pick_store, store_filter_label, StoreFilter, ALL_STORES,
};
use crate::portal::Portal;
use crate::react::{cleanup, no_cleanup, use_effect_with, use_latest, use_mount, use_ref};
use crate::rt;
use crate::rt::spawn;
use crate::state::custom_filters::{
    confirm_delete_custom_filter, open_edit_custom_filter, use_custom_filters,
};
use crate::state::ui::CustomFilterFocus;

/// Gap between the pill, the menu and the sub-menu, and the sub-menu's distance from the window edge, in px at 1080p.
const GAP_U: f64 = 8.0;

/// A sub-menu's first option ("All Genres", "All Dates", "All Tags", "All Sizes", "All Times"): clears the list.
const ALL: &str = "*all";

/// A menu that is not measured yet: laid out (its rows can take the focus), but not seen.
const UNPLACED_STYLE: &str = "opacity: 0;";

/// One canvas unit in px, in a window this high.
fn unit(inner_height: f64) -> f64 {
    inner_height / 1080.0
}

/// `Math.round`: halves go up.
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

#[derive(Props, Clone, PartialEq)]
pub struct FiltersPillProps {
    /// The pill's focus key, and the base of its menus' keys: CATEGORY_KEY (the default) in the Library header, where
    /// RT opens it; another per tab in Settings > Library.
    #[props(default)]
    pub focus_key: Option<String>,
    /// Filters > Platform: platform ids picked (consoles and other systems); empty = every platform.
    pub platforms: Vec<String>,
    /// The platforms the sub-menu lists: those with games (none: the row is not shown).
    pub platform_options: Vec<PlatformFilter>,
    pub on_platforms: EventHandler<Vec<String>>,
    /// Filters > Release: the RELEASE_ERAS ids picked (a game released in any of them shows); empty = every year.
    pub eras: Vec<String>,
    /// The eras the sub-menu lists: those some game in the list was released in (none: the row is not shown).
    pub era_options: Vec<ReleaseEra>,
    pub on_eras: EventHandler<Vec<String>>,
    /// Filters > Tags: the TAG_FILTERS ids picked (a game with any of them shows); empty = every game.
    pub tags: Vec<String>,
    /// The tags the sub-menu lists: those some game in the list has.
    pub tag_options: Vec<TagFilter>,
    pub on_tags: EventHandler<Vec<String>>,
    /// Filters > Platform, below the line: the stores picked (source ids; a card with a copy from any of them shows);
    /// empty = every store.
    pub stores: Vec<String>,
    /// The stores the sub-menu lists: those with games in the list (none: Platform lists no stores and no line).
    pub store_options: Vec<StoreFilter>,
    pub on_stores: EventHandler<Vec<String>>,
    /// Filters > Size: the SIZE_BUCKETS ids picked; empty = all sizes.
    pub sizes: Vec<String>,
    pub on_sizes: EventHandler<Vec<String>>,
    /// Filters > H.L.T.B.: the HLTB_BUCKETS ids picked; empty = all times.
    pub hltb: Vec<String>,
    pub on_hltb: EventHandler<Vec<String>>,
    /// Filters > Difficulty: the levels picked (shared difficulty); empty = every level.
    pub difficulty: Vec<String>,
    pub on_difficulty: EventHandler<Vec<String>>,
    /// Filters > Reviews: the REVIEW_BANDS ids picked (lib/reviews.rs); empty = every game.
    pub reviews: Vec<String>,
    pub on_reviews: EventHandler<Vec<String>>,
    /// Filters > Controls: the CONTROLS_FILTERS ids picked (VR, Controller, Mouse and Keyboard); empty = any.
    pub controls: Vec<String>,
    /// The Controls choices some game in the list falls under (lib/controls.rs library_controls_filters): only they,
    /// and any picked, are offered; "All Controls" always is.
    pub controls_options: Vec<String>,
    pub on_controls: EventHandler<Vec<String>>,
    /// Filters > Local Multiplayer: 'local-all' and player counts (lib/local_multiplayer.rs); a game matching any
    /// shows.
    pub players: Vec<String>,
    pub on_players: EventHandler<Vec<String>>,
    /// Filters > Online Multiplayer: 'online-all', 'coop', 'pvp' (lib/online_multiplayer.rs); empty = any.
    pub online: Vec<String>,
    pub on_online: EventHandler<Vec<String>>,
    pub hidden: bool,
    pub on_hidden: EventHandler<bool>,
    pub hidden_count: usize,
    pub favorites: bool,
    pub on_favorites: EventHandler<bool>,
    pub favorite_count: usize,
    /// Filters > Recompilations: only games with a recompilation available (the UP button beside Play).
    pub recomp: bool,
    pub on_recomp: EventHandler<bool>,
    pub recomp_count: usize,
    /// The developers a game page's button added (a game by any of them shows); not a row of their own.
    pub developers: Vec<String>,
    pub on_developers: EventHandler<Vec<String>>,
    /// The publishers a game page's button added, as `developers`.
    pub publishers: Vec<String>,
    pub on_publishers: EventHandler<Vec<String>>,
    /// Filters > Custom: the user's filters picked (settings.library.customFilters ids; a game in any of them shows);
    /// the row is there only while the user has a filter.
    pub custom: Vec<String>,
    pub on_custom: EventHandler<Vec<String>>,
    /// How many of this list's cards each filter holds (by filter id); absent: its games' number.
    #[props(default)]
    pub custom_counts: Option<HashMap<String, usize>>,
    /// The menu's Clear filters (shown while any choice is on), or its sub-menu's All (with a developer, publisher or
    /// genre on): turns every choice off, developers and publishers included.
    pub on_clear_filters: EventHandler<()>,
}

impl FiltersPillProps {
    /// The choices on, for filter_choice_count; `custom` is the picked filters this PC has.
    fn choices<'a>(&'a self, custom: &'a [String]) -> FilterChoiceInput<'a> {
        FilterChoiceInput {
            platforms: &self.platforms,
            tags: &self.tags,
            stores: &self.stores,
            eras: &self.eras,
            sizes: &self.sizes,
            hltb: &self.hltb,
            difficulty: &self.difficulty,
            reviews: &self.reviews,
            controls: &self.controls,
            players: &self.players,
            online: &self.online,
            hidden: self.hidden,
            favorites: self.favorites,
            recomp: self.recomp,
            developers: &self.developers,
            publishers: &self.publishers,
            custom,
            ..Default::default()
        }
    }

    fn base_key(&self) -> String {
        self.focus_key
            .clone()
            .unwrap_or_else(|| CATEGORY_KEY.to_string())
    }
}

/// The Filters menu's sub-menu rows (the keys of their sub-menus).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FilterRow {
    Genre,
    Era,
    Platform,
    Size,
    Hltb,
    Difficulty,
    Reviews,
    Controls,
    Players,
    Online,
    Custom,
}

impl FilterRow {
    const fn as_str(self) -> &'static str {
        match self {
            FilterRow::Genre => "genre",
            FilterRow::Era => "era",
            FilterRow::Platform => "platform",
            FilterRow::Size => "size",
            FilterRow::Hltb => "hltb",
            FilterRow::Difficulty => "difficulty",
            FilterRow::Reviews => "reviews",
            FilterRow::Controls => "controls",
            FilterRow::Players => "players",
            FilterRow::Online => "online",
            FilterRow::Custom => "custom",
        }
    }

    /// The row's name.
    fn label(self, t: &T) -> String {
        t.t(match self {
            FilterRow::Genre => "library.filters.genre",
            FilterRow::Era => "library.filters.release",
            FilterRow::Platform => "library.filters.platform",
            FilterRow::Size => "library.filters.size",
            FilterRow::Hltb => "library.filters.hltb",
            FilterRow::Difficulty => "library.filters.difficulty",
            FilterRow::Reviews => "library.filters.reviews",
            FilterRow::Controls => "library.filters.controls",
            FilterRow::Players => "library.filters.localMultiplayer",
            FilterRow::Online => "library.filters.onlineMultiplayer",
            FilterRow::Custom => "library.filters.custom",
        })
    }
}

/// The filters in the order Clear filters lists those whose row is not shown.
const CLEAR_ORDER: [FilterRow; 11] = [
    FilterRow::Controls,
    FilterRow::Custom,
    FilterRow::Difficulty,
    FilterRow::Genre,
    FilterRow::Hltb,
    FilterRow::Players,
    FilterRow::Online,
    FilterRow::Platform,
    FilterRow::Era,
    FilterRow::Reviews,
    FilterRow::Size,
];

/// The sub-menus a row of the Filters menu opens with its left arrow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SubMenuKind {
    Clear,
    Row(FilterRow),
}

impl SubMenuKind {
    const fn as_str(self) -> &'static str {
        match self {
            SubMenuKind::Clear => "clear",
            SubMenuKind::Row(row) => row.as_str(),
        }
    }

    /// What follows the pill's key in the sub-menu's.
    const fn suffix(self) -> &'static str {
        match self {
            SubMenuKind::Clear => "clear-filters",
            SubMenuKind::Row(FilterRow::Platform) => "platforms",
            SubMenuKind::Row(FilterRow::Genre) => "genres",
            SubMenuKind::Row(FilterRow::Era) => "eras",
            SubMenuKind::Row(FilterRow::Size) => "sizes",
            SubMenuKind::Row(FilterRow::Hltb) => "hltb-times",
            SubMenuKind::Row(FilterRow::Difficulty) => "difficulties",
            SubMenuKind::Row(FilterRow::Reviews) => "review-bands",
            SubMenuKind::Row(FilterRow::Controls) => "controls",
            SubMenuKind::Row(FilterRow::Players) => "local-multiplayer",
            SubMenuKind::Row(FilterRow::Online) => "online-multiplayer",
            SubMenuKind::Row(FilterRow::Custom) => "custom-filters",
        }
    }
}

fn sub_menu_key(base_key: &str, kind: SubMenuKind) -> String {
    format!("{base_key}:{}", kind.suffix())
}

/// A choice of a sub-menu (the original's `Option`).
#[derive(Debug, Clone, PartialEq)]
struct MenuOption {
    value: String,
    label: String,
    /// Shown in place of the label's words.
    art: Option<Element>,
    /// Shown before the label (Platform's console pictures).
    icon: Option<Element>,
    /// A line between two parts of the list (Platform's systems and stores), not a choice: never focused.
    separator: bool,
}

impl MenuOption {
    /// A choice without an icon (the "All …" rows).
    fn plain(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(value, label, None)
    }

    fn new(value: impl Into<String>, label: impl Into<String>, icon: Option<Element>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            art: None,
            icon,
            separator: false,
        }
    }

    /// The line between Filters > Platform's systems and its stores.
    fn separator() -> Self {
        Self {
            separator: true,
            ..Self::plain("--separator", "")
        }
    }
}

/// Filters > Platform's store choices' values: prefixed, as a store and a system can share an id (Xbox).
const STORE_PREFIX: &str = "store:";

fn online_options() -> Vec<MenuOption> {
    ONLINE_CHOICES
        .iter()
        .map(|c| MenuOption::new(c.id, c.label, online_choice_icon(c.id)))
        .collect()
}

/// `first` (an "All …" row), then `rest`.
fn after_all(first: MenuOption, rest: impl IntoIterator<Item = MenuOption>) -> Vec<MenuOption> {
    std::iter::once(first).chain(rest).collect()
}

fn players_options(t: &T) -> Vec<MenuOption> {
    let mut options = vec![MenuOption::plain(
        LOCAL_ALL,
        t.t("library.filters.allLocalMultiplayer"),
    )];
    // All Local Multiplayer of a length: Party Games (0-10 hours), then S.O. Games (10 hours and more).
    options.extend(
        LOCAL_LENGTH_CHOICES
            .iter()
            .map(|choice| MenuOption::new(choice.id, choice.label(), local_choice_icon(choice.id))),
    );
    // The games PeerParty is offered for, with the game page's PeerParty square's icon; then the same games for
    // split-screen, with the split-screen square's icon.
    options.extend(
        [LAN_PARTY, SPLIT_SCREEN]
            .iter()
            .map(|choice| MenuOption::new(choice.id, choice.label(), local_choice_icon(choice.id))),
    );
    // The player counts: their picture (a controller with the number) as the icon, then the words ("2-4 Players").
    options.extend(
        PLAYER_BANDS
            .iter()
            .map(|band| MenuOption::new(band.id, band.label(), local_choice_icon(band.id))),
    );
    options
}

fn size_options(t: &T) -> Vec<MenuOption> {
    after_all(
        MenuOption::plain(ALL, t.t("library.filters.allSizes")),
        // Each band with its pie ("All Sizes" has none): more filled and bigger as the band grows.
        SIZE_BUCKETS
            .iter()
            .map(|bucket| MenuOption::new(bucket.id, bucket.label, size_choice_icon(bucket.id))),
    )
}

/// Filters > Controls: "All Controls", then each choice with games (`available`) or picked (so it can be un-picked), in
/// the menu's order, with its picture ("All Controls" has none).
fn controls_options(t: &T, available: &[String], picked: &[String]) -> Vec<MenuOption> {
    let listed = |id: &str| available.iter().chain(picked).any(|listed| listed == id);
    after_all(
        MenuOption::plain(ALL, t.t("library.filters.allControls")),
        CONTROLS_FILTERS
            .iter()
            .filter(|c| listed(c.id))
            .map(|c| MenuOption::new(c.id, c.label(), controls_choice_icon(c.id))),
    )
}

fn hltb_options(t: &T) -> Vec<MenuOption> {
    after_all(
        MenuOption::plain(ALL, t.t("library.filters.allTimes")),
        // Each band with its stopwatch ("All Times" has none): more filled and bigger as the band grows.
        HLTB_BUCKETS
            .iter()
            .map(|bucket| MenuOption::new(bucket.id, bucket.label(), hltb_choice_icon(bucket.id))),
    )
}

fn difficulty_options(t: &T) -> Vec<MenuOption> {
    after_all(
        MenuOption::plain(ALL, t.t("library.filters.allDifficulties")),
        // Each level with its picture, easiest first ("All Difficulties" has none).
        DIFFICULTIES.iter().map(|d| {
            let id = d.id.as_str();
            MenuOption::new(id, d.label, difficulty_choice_icon(id))
        }),
    )
}

fn reviews_options(t: &T) -> Vec<MenuOption> {
    after_all(
        MenuOption::plain(ALL, t.t("library.filters.allReviews")),
        // Each band with its star, best first ("All Reviews" has none): full and brightest gold for 95-100, a dim
        // sliver for 0-40.
        REVIEW_BANDS
            .iter()
            .map(|band| MenuOption::new(band.id, band.label, review_choice_icon(band.id))),
    )
}

/// Filters > Genre: the genres and the Steam tags, one list (lib/steam_tags.rs TAG_FILTERS).
fn genre_options(t: &T, tag_options: &[TagFilter], tags: &[String]) -> Vec<MenuOption> {
    let icon = |id: &str| {
        let genre_id = id.to_string();
        Some(tinted(
            rsx! { GenreIcon { genre_id } },
            GENRE_COLORS.get(id).copied(),
        ))
    };
    // Each genre with its icon ("All Genres" has none).
    let offered = tag_options
        .iter()
        .map(|tag| MenuOption::new(tag.id.as_str(), tag.label(), icon(&tag.id)));
    // A picked genre no game in this list has any more stays listed, so it can be turned off.
    let gone = tags
        .iter()
        .filter(|id| !tag_options.iter().any(|tag| tag.id == **id))
        .map(|id| MenuOption::new(id.as_str(), tag_filter_label(id), icon(id)));
    after_all(
        MenuOption::plain(ALL, t.t("library.filters.allGenres")),
        offered.chain(gone),
    )
}

/// Filters > Release.
fn era_options(t: &T, era_options: &[ReleaseEra], eras: &[String]) -> Vec<MenuOption> {
    // Each era with its picture ("All Dates" has none).
    let offered = era_options
        .iter()
        .map(|era| MenuOption::new(era.id, era.label(), era_choice_icon(era.id)));
    // A picked era no game in this list is from any more stays listed, so it can be turned off.
    let gone = eras
        .iter()
        .filter(|id| !era_options.iter().any(|era| era.id == id.as_str()))
        .map(|id| MenuOption::new(id.as_str(), release_era_label(id), era_choice_icon(id)));
    after_all(
        MenuOption::plain(ALL, t.t("library.filters.allDates")),
        offered.chain(gone),
    )
}

/// Filters > Platform's two parts: the stores (fewer, so first), then (below a line) the systems; a part with no
/// choices is left out.
fn platform_menu_options(filters: &FiltersPillProps) -> Vec<MenuOption> {
    let FiltersPillProps {
        platforms,
        platform_options,
        stores,
        store_options,
        ..
    } = filters;
    let show_systems = !platform_options.is_empty() || !platforms.is_empty();
    let show_stores = !store_options.is_empty() || !stores.is_empty();
    let mut menu = Vec::new();
    if show_stores {
        // A store's badge before its name ("All Stores" has none).
        let store = |id: &str, label: String| {
            MenuOption::new(format!("{STORE_PREFIX}{id}"), label, store_choice_icon(id))
        };
        // Every PC game (the stores' and Other's, no emulation game); picked again, the stores' filter is off.
        menu.push(MenuOption::plain(
            format!("{STORE_PREFIX}{ALL_STORES}"),
            all_stores_label(),
        ));
        menu.extend(store_options.iter().map(|s| store(s.id, s.label())));
        // A picked store no game in this list is from any more stays listed, so it can be turned off.
        menu.extend(
            stores
                .iter()
                .filter(|id| {
                    *id != ALL_STORES && !store_options.iter().any(|s| s.id == id.as_str())
                })
                .map(|id| store(id, store_filter_label(id))),
        );
    }
    if show_systems && show_stores {
        menu.push(MenuOption::separator());
    }
    if show_systems {
        // Every ROM game (no PC game); picked again, the systems' filter is off.
        menu.push(MenuOption::plain(
            ALL_ROM_PLATFORMS,
            all_rom_platforms_label(),
        ));
        // Each platform with its console's picture before its name ("All Platforms" has none). Drawn here, not with
        // platform_choice_icon (lib/filter_choice_icons.rs), because the menu shows a plain controller for a system
        // without a picture while a tab keeps that system's words (Genre's sub-menu likewise keeps an empty box).
        menu.extend(platform_options.iter().map(|p| {
            let system_id = p.id.clone();
            MenuOption::new(
                p.id.as_str(),
                p.label.as_str(),
                Some(rsx! { ConsoleIcon { system_id } }),
            )
        }));
        // A picked platform with no games any more stays listed, so it can be turned off.
        menu.extend(
            platforms
                .iter()
                .filter(|id| {
                    *id != ALL_ROM_PLATFORMS && !platform_options.iter().any(|p| p.id == **id)
                })
                .map(|id| MenuOption::plain(id.as_str(), id.as_str())),
        );
    }
    menu
}

fn platform_label(options: &[PlatformFilter], id: &str) -> String {
    if id == ALL_ROM_PLATFORMS {
        return all_rom_platforms_label();
    }
    options
        .iter()
        .find(|p| p.id == id)
        .map_or_else(|| id.to_string(), |p| p.label.clone())
}

fn size_label(id: &str) -> String {
    SIZE_BUCKETS
        .iter()
        .find(|b| b.id == id)
        .map_or_else(|| id.to_string(), |b| b.label.to_string())
}

fn hltb_label(id: &str) -> String {
    HLTB_BUCKETS
        .iter()
        .find(|b| b.id == id)
        .map_or_else(|| id.to_string(), |b| b.label())
}

/// One handler of a layer that takes its button.
fn takes(run: impl Fn() + 'static) -> ActionHandler {
    Rc::new(move |_action, _source| {
        run();
        true
    })
}

/// The Library header's Filters pill. Its menu has Genre, Release, Tags, Platform, Size, H.L.T.B. (HowLongToBeat) and
/// Difficulty rows, whose left arrows open a sub-menu (the genres; the release-year ranges with games; the chosen Steam
/// tags; the systems, then the stores, with games; the install size bands; the time-to-beat bands; the difficulty
/// levels) to the left of the menu (the pill sits at the right of the header), a Hidden row that toggles the list of
/// hidden games, and a Favorites row that keeps only favourite games. A sub-menu takes several choices (a game matching
/// any of them shows; different filters narrow together), up to MAX_FILTER_CHOICES across the whole menu (Hidden and
/// Favorites count; a game page's developers and publishers do not, though the pill's number has them). Picking a
/// choice again turns it off. Clear filters (first, while any choice is on) turns them all off; with more than one on,
/// it opens a sub-menu instead: All, then one row per choice, each turning only itself off. The menu stays open while
/// choices are picked: B / Escape steps back one level, and the menu closes on RT (the controller's filter button) or a
/// click outside. Each menu is its own focus and action layer.
#[component]
pub fn FiltersPill(props: FiltersPillProps) -> Element {
    let t = use_t();
    let mut open = use_signal(|| false);
    // Where focus goes back to on close: the pill, or the card RT opened the menu from.
    let base_key = props.base_key();
    let mut return_to = use_ref(|| base_key.clone());
    let on_press = use_callback({
        let base_key = base_key.clone();
        move |_: ()| {
            return_to.set(base_key.clone());
            open.set(true);
        }
    });
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(base_key.clone()),
        on_press: Some(on_press),
        ..Default::default()
    });
    // RT in the Library (lib/popup_openers.rs) opens the header's menu over the focused card, which gets focus back
    // after.
    use_effect_with(base_key.clone(), move |base_key| {
        if base_key != CATEGORY_KEY {
            return no_cleanup();
        }
        Some(register_popup_opener(
            CATEGORY_KEY,
            Rc::new(move || {
                let (mut open, mut return_to) = (open, return_to);
                return_to.set(get_current_focus_key().unwrap_or_else(|| CATEGORY_KEY.to_string()));
                open.set(true);
            }),
        ))
    });
    // Only the user's filters this PC has count (a tab synced from another PC may name others).
    let custom_filters = use_custom_filters();
    let active =
        filter_choice_count(&props.choices(&known_custom_ids(&custom_filters, &props.custom)));
    let close = use_callback(move |_: ()| {
        open.set(false);
        let target = return_to.cloned();
        let base_key = base_key.clone();
        // Past the commit that removes the menus: the sub-menu's own restore target has gone with them. A card that
        // left the grid with the new filters falls back to the pill.
        rt::set_timeout(0, move || {
            set_focus(if does_focusable_exist(&target) {
                &target
            } else {
                &base_key
            });
        });
    });
    let label = t.t("library.filters.pill");
    let value = if active > 0 {
        t.tv(
            "library.filters.pillCount",
            translate_vars! { "n" => active },
        )
    } else {
        label.clone()
    };
    rsx! {
        div {
            "data-ref": "{control.node}",
            class: "select select--pill library__select library__select--category",
            role: "group",
            aria_label: "{label}",
            "aria-expanded": if open() { "true" } else { "false" },
            title: "{label}",
            ..control.props,
            span { class: "select__value", aria_live: "polite", "{value}" }
            span { class: "select__chevron", aria_hidden: "true", ChevronDown {} }
        }
        if open() {
            FiltersMenu { filters: props, anchor: control.node, on_close: close }
        }
    }
}

/// A row of Filters > Clear filters: one filter choice that is on, with its filter's name and how to turn it off.
#[derive(Clone)]
struct ClearRow {
    key: String,
    label: String,
    hint: String,
    remove: Rc<dyn Fn()>,
}

/// Equal when the same rows are shown (`remove` is remade on every render).
impl PartialEq for ClearRow {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.label == other.label && self.hint == other.hint
    }
}

/// The rows that are shown, in alphabetical order of their names in `language` ("H.L.T.B." sorts as "HLTB").
fn sorted_filter_rows(rows: &[(FilterRow, String, bool)], language: &str) -> Vec<FilterRow> {
    static NOT_SORTED_BY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}\s-]").expect("static regex"));
    let collator = base_collator(Some(language));
    let mut shown: Vec<_> = rows
        .iter()
        .filter(|(_, _, shown)| *shown)
        .map(|(row, label, _)| (*row, NOT_SORTED_BY.replace_all(label, "")))
        .collect();
    shown.sort_by(|(_, a), (_, b)| collator.compare(a, b));
    shown.into_iter().map(|(row, _)| row).collect()
}

/// "Action", or "Action +2" when several are picked; `None` when none is.
fn picked_text(t: &T, picked: &[String], label_of: impl Fn(&str) -> String) -> Option<String> {
    let first = label_of(picked.first()?);
    Some(if picked.len() == 1 {
        first
    } else {
        t.tv(
            "library.filters.picked",
            translate_vars! { "first" => first, "more" => picked.len() - 1 },
        )
    })
}

/// Clear filters' sub-menu rows: every filter choice on, in the Filters menu's order of its filters (then the
/// developers and publishers a game page added, and Hidden, Favorites, Recompilations), each with its filter's name.
fn clearable_rows(
    t: &T,
    filters: &FiltersPillProps,
    row_order: &[FilterRow],
    custom_picked: &[String],
    custom_name: &dyn Fn(&str) -> Option<String>,
) -> Vec<ClearRow> {
    let mut rows: Vec<ClearRow> = Vec::new();
    let mut add = |filter: &str,
                   hint: String,
                   picked: &[String],
                   label_of: &dyn Fn(&str) -> String,
                   set: EventHandler<Vec<String>>| {
        for id in picked {
            let without: Vec<String> = picked.iter().filter(|v| *v != id).cloned().collect();
            rows.push(ClearRow {
                key: format!("{filter}:{id}"),
                label: label_of(id),
                hint: hint.clone(),
                remove: Rc::new(move || set.call(without.clone())),
            });
        }
    };
    // Every filter's choices, also of a filter whose row is not shown now (a picked platform with no games left).
    let hidden_rows = CLEAR_ORDER.iter().filter(|row| !row_order.contains(row));
    for &row in row_order.iter().chain(hidden_rows) {
        let hint = row.label(t);
        let name = row.as_str();
        let f = filters;
        match row {
            FilterRow::Controls => add(
                name,
                hint,
                &f.controls,
                &controls_filter_label,
                f.on_controls,
            ),
            FilterRow::Custom => add(
                name,
                hint,
                custom_picked,
                &|id| custom_name(id).unwrap_or_else(|| id.to_string()),
                f.on_custom,
            ),
            FilterRow::Difficulty => {
                add(
                    name,
                    hint,
                    &f.difficulty,
                    &difficulty_label,
                    f.on_difficulty,
                );
            }
            FilterRow::Genre => add(name, hint, &f.tags, &tag_filter_label, f.on_tags),
            FilterRow::Hltb => add(name, hint, &f.hltb, &hltb_label, f.on_hltb),
            FilterRow::Players => add(
                name,
                hint,
                &f.players,
                &local_multiplayer_label,
                f.on_players,
            ),
            FilterRow::Online => add(
                name,
                hint,
                &f.online,
                &online_multiplayer_label,
                f.on_online,
            ),
            FilterRow::Platform => {
                add(
                    "store",
                    hint.clone(),
                    &f.stores,
                    &store_filter_label,
                    f.on_stores,
                );
                add(
                    name,
                    hint,
                    &f.platforms,
                    &|id| platform_label(&f.platform_options, id),
                    f.on_platforms,
                );
            }
            FilterRow::Era => add(name, hint, &f.eras, &release_era_label, f.on_eras),
            FilterRow::Reviews => add(name, hint, &f.reviews, &review_band_label, f.on_reviews),
            FilterRow::Size => add(name, hint, &f.sizes, &size_label, f.on_sizes),
        }
    }
    let creators = LibraryTabFilters {
        developers: Some(filters.developers.clone()),
        publishers: Some(filters.publishers.clone()),
        tags: filters.tags.clone(),
        ..Default::default()
    };
    for name in &filters.developers {
        let choice = TabChoice::Developer { name: name.clone() };
        let without = without_choice(&creators, &choice)
            .developers
            .unwrap_or_default();
        let on_developers = filters.on_developers;
        rows.push(ClearRow {
            key: format!("developer:{}", name.to_lowercase()),
            label: name.clone(),
            hint: t.t("lib.tabs.hint.developer"),
            remove: Rc::new(move || on_developers.call(without.clone())),
        });
    }
    for name in &filters.publishers {
        let choice = TabChoice::Publisher { name: name.clone() };
        let without = without_choice(&creators, &choice)
            .publishers
            .unwrap_or_default();
        let on_publishers = filters.on_publishers;
        rows.push(ClearRow {
            key: format!("publisher:{}", name.to_lowercase()),
            label: name.clone(),
            hint: t.t("lib.tabs.hint.publisher"),
            remove: Rc::new(move || on_publishers.call(without.clone())),
        });
    }
    let toggles = [
        (
            "hidden",
            "library.filters.hidden",
            filters.hidden,
            filters.on_hidden,
        ),
        (
            "favorites",
            "library.filters.favorites",
            filters.favorites,
            filters.on_favorites,
        ),
        (
            "recomp",
            "library.filters.recompilations",
            filters.recomp,
            filters.on_recomp,
        ),
    ];
    for (key, label, _, set) in toggles.into_iter().filter(|(_, _, on, _)| *on) {
        rows.push(ClearRow {
            key: key.to_string(),
            label: t.t(label),
            hint: t.t("library.filters.pill"),
            remove: Rc::new(move || set.call(false)),
        });
    }
    rows
}

/// A choice pressed in the sub-menu of `row`: turned on, off when it was on, or (the "All …" row) all of them off.
fn pick_choice(row: FilterRow, filters: &FiltersPillProps, custom_picked: &[String], value: &str) {
    let picked = |list: &[String]| {
        if value == ALL {
            Vec::new()
        } else {
            toggle_choice(list, value)
        }
    };
    let f = filters;
    match row {
        FilterRow::Platform => match value.strip_prefix(STORE_PREFIX) {
            Some(store) => f.on_stores.call(pick_store(&f.stores, store)),
            None => f.on_platforms.call(pick_platform(&f.platforms, value)),
        },
        FilterRow::Genre => f.on_tags.call(picked(&f.tags)),
        FilterRow::Era => f.on_eras.call(picked(&f.eras)),
        FilterRow::Size => f.on_sizes.call(picked(&f.sizes)),
        // These two have an "All …" choice of their own, picked like the others.
        FilterRow::Online => f.on_online.call(toggle_choice(&f.online, value)),
        FilterRow::Players => f.on_players.call(toggle_choice(&f.players, value)),
        FilterRow::Controls => f.on_controls.call(picked(&f.controls)),
        FilterRow::Hltb => f.on_hltb.call(picked(&f.hltb)),
        FilterRow::Difficulty => f.on_difficulty.call(picked(&f.difficulty)),
        FilterRow::Reviews => f.on_reviews.call(picked(&f.reviews)),
        FilterRow::Custom => f.on_custom.call(picked(custom_picked)),
    }
}

/// What a row that is on or off has at its right: the tick, or how many games it would show.
fn tick_or_count(on: bool, count: usize) -> Element {
    if on {
        rsx! {
            Check { class: "select-menu__check" }
        }
    } else {
        rsx! {
            span { class: "filters-menu__value", "{count}" }
        }
    }
}

/// The open sub-menu and its position.
#[derive(Debug, Clone, PartialEq)]
struct OpenSubMenu {
    kind: SubMenuKind,
    /// `None` until it is measured.
    style: Option<String>,
    /// The X (or Clear filters > All) was pressed with this sub-menu open; it closes next without handing focus back.
    clearing: bool,
    /// It closes next without handing focus back, and focus goes to this row of the menu instead (Clear filters' last
    /// choices removed).
    leaving: Option<String>,
}

#[component]
fn FiltersMenu(filters: FiltersPillProps, anchor: NodeRef, on_close: EventHandler<()>) -> Element {
    let t = use_t();
    let custom_filters = use_custom_filters();
    let custom_picked = known_custom_ids(&custom_filters, &filters.custom);
    let custom_name = custom_filter_names(&custom_filters);
    let language = use_language();
    let filters = Rc::new(filters);
    let base_key = filters.base_key();
    let focus_key = format!("{base_key}:menu");
    // The sub-menu rows, in alphabetical order of their names in the language shown (the sub-menus keep their own
    // order); Clear filters stays first and Hidden, Favorites and Recompilations stay at the bottom.
    let shows = |row: FilterRow| match row {
        FilterRow::Era => !filters.era_options.is_empty() || !filters.eras.is_empty(),
        FilterRow::Platform => {
            !filters.platform_options.is_empty()
                || !filters.platforms.is_empty()
                || !filters.store_options.is_empty()
                || !filters.stores.is_empty()
        }
        FilterRow::Custom => !custom_filters.is_empty(),
        _ => true,
    };
    let rows: Vec<(FilterRow, String, bool)> = [
        FilterRow::Genre,
        FilterRow::Era,
        FilterRow::Platform,
        FilterRow::Size,
        FilterRow::Hltb,
        FilterRow::Difficulty,
        FilterRow::Reviews,
        FilterRow::Controls,
        FilterRow::Players,
        FilterRow::Online,
        FilterRow::Custom,
    ]
    .into_iter()
    .map(|row| (row, row.label(&t), shows(row)))
    .collect();
    let row_order = sorted_filter_rows(&rows, &language);
    let first_row = row_order.first().copied().unwrap_or(FilterRow::Genre);
    let latest_first_row = use_latest(first_row);
    // Opens on the first row, not on the X above it: A right after opening must not clear everything.
    let layer = use_focus_layer(FocusLayerOptions {
        focus_key: focus_key.clone(),
        preferred_child_focus_key: Some(format!("{focus_key}:{}", first_row.as_str())),
        ..Default::default()
    });
    let node = layer.node;
    use_action_handlers_on_layer(
        &layer.layer_id,
        [
            (ButtonAction::Back, takes(move || on_close.call(()))),
            // RT, which opened the menu, closes it again.
            (ButtonAction::Rt, takes(move || on_close.call(()))),
        ]
        .into_iter()
        .collect::<ActionHandlers>(),
        None,
    );
    use_context_provider({
        let layer_id = layer.layer_id.clone();
        move || Signal::new(LayerContext(layer_id))
    });

    let mut sub = use_signal(|| None::<OpenSubMenu>);
    // The X pressed: every choice goes, the X with them, and the first row takes focus after that commit. With a
    // sub-menu open, it is first re-rendered with restore_focus off and closed in the next commit: its own restore to
    // the row that opened it would otherwise move focus a second time (and leave that row drawn as focused).
    let mut cleared_focus = use_signal(|| 0_u32);
    let on_clear_filters = filters.on_clear_filters;
    let clear_all = use_callback(move |_: ()| {
        on_clear_filters.call(());
        cleared_focus.with_mut(|n| *n += 1);
    });
    let clearing_sub = sub.read().as_ref().is_some_and(|sub| sub.clearing);
    use_effect_with(clearing_sub, move |&clearing_sub| {
        if !clearing_sub {
            return no_cleanup();
        }
        // After the commit that turned the sub-menu's restore off (its layer reads the option as it closes).
        let timer = rt::set_timeout(0, move || {
            sub.set(None);
            clear_all.call(());
        });
        cleanup(move || rt::clear_timeout(timer))
    });
    use_effect_with(
        (cleared_focus(), focus_key.clone()),
        move |(cleared_focus, focus_key)| {
            if *cleared_focus == 0 {
                return no_cleanup();
            }
            let focus_key = focus_key.clone();
            // The first row as it is when the focus moves (the effect runs only when a clear asks for it).
            let timer = rt::set_timeout(0, move || {
                let first_row = latest_first_row();
                set_focus(&format!("{focus_key}:{}", first_row.as_str()));
            });
            cleanup(move || rt::clear_timeout(timer))
        },
    );
    let leaving_to = sub.read().as_ref().and_then(|sub| sub.leaving.clone());
    use_effect_with(leaving_to, move |leaving_to| {
        let Some(leaving_to) = leaving_to.clone() else {
            return no_cleanup();
        };
        // As for clearing: after the commit that turned the sub-menu's restore off, it closes and focus goes to the
        // row.
        let timer = rt::set_timeout(0, move || {
            sub.set(None);
            rt::set_timeout(0, move || set_focus(&leaving_to));
        });
        cleanup(move || rt::clear_timeout(timer))
    });
    let close_sub = use_callback(move |_: ()| sub.set(None));
    // PORT-NOTE: the original measured the menu before it opened a sub-menu. The page answers a moment later here, so
    // the sub-menu opens at once and stays transparent until its place is known.
    let open_sub = use_callback(move |kind: SubMenuKind| {
        sub.set(Some(OpenSubMenu {
            kind,
            style: None,
            clearing: false,
            leaving: None,
        }));
        spawn(async move {
            let Some(style) = place_sub_menu(node).await else {
                return;
            };
            // Closed, or another one opened, meanwhile.
            if sub.peek().as_ref().is_some_and(|sub| sub.kind == kind) {
                sub.with_mut(|sub| {
                    if let Some(sub) = sub {
                        sub.style = Some(style);
                    }
                });
            }
        });
    });
    let is_open =
        move |kind: SubMenuKind| sub.peek().as_ref().is_some_and(|open| open.kind == kind);
    let press_row = use_callback(move |kind: SubMenuKind| {
        if is_open(kind) {
            close_sub.call(());
        } else {
            open_sub.call(kind);
        }
    });
    // Left on a row opens its sub-menu; with that sub-menu open, left moves into it.
    let arrow_on_row = use_callback({
        let base_key = base_key.clone();
        move |(kind, direction): (SubMenuKind, Direction)| -> bool {
            if direction != Direction::Left {
                return true;
            }
            if is_open(kind) {
                // Already open with the pointer back on this row: the layer took focus once, on mount.
                set_focus(&sub_menu_key(&base_key, kind));
            } else {
                open_sub.call(kind);
            }
            false
        }
    });

    // PORT-NOTE: the original measured the pill while rendering; until the page has answered, the menu is laid out but
    // transparent (as SelectField's).
    let mut position = use_signal(|| None::<MenuPosition>);
    use_effect_with(anchor, move |&anchor| {
        let measuring = Rc::new(RefCell::new(None::<Task>));
        let update = {
            let measuring = measuring.clone();
            move || {
                let task = rt::spawn_detached(async move {
                    if let Some(placed) = place_menu(anchor).await {
                        position.set(Some(placed));
                    }
                });
                if let Some(previous) = measuring.borrow_mut().replace(task) {
                    previous.cancel();
                }
            }
        };
        update();
        let off = dom::listen(
            NodeRef::window(),
            "resize",
            ListenOptions::FRAME,
            move |_event| {
                update();
                sub.set(None);
            },
        );
        cleanup(move || {
            off();
            if let Some(task) = measuring.borrow_mut().take() {
                task.cancel();
            }
        })
    });

    // A click on the backdrop itself (`event.target === event.currentTarget`) closes the menu.
    let backdrop = use_node_ref();
    let latest_close = use_latest(on_close);
    use_mount(move || {
        dom::listen(backdrop, "click", ListenOptions::SELF_ONLY, move |_event| {
            let on_close = latest_close.cloned();
            on_close.call(());
        })
    });

    // Every choice on (developers and publishers included: Clear filters shows for a developer-only tab); only the
    // Filters menu's own choices count toward MAX_FILTER_CHOICES, as before developers and publishers were lists.
    let active = filter_choice_count(&filters.choices(&custom_picked));
    let full = limited_choice_count(&filters.choices(&custom_picked)) >= MAX_FILTER_CHOICES;

    let row_value = |row: FilterRow| -> Option<String> {
        let f = &filters;
        match row {
            FilterRow::Genre => picked_text(&t, &f.tags, tag_filter_label),
            FilterRow::Era => picked_text(&t, &f.eras, release_era_label),
            // The stores, then the systems.
            FilterRow::Platform => {
                let parts: Vec<String> = [
                    picked_text(&t, &f.stores, store_filter_label),
                    picked_text(&t, &f.platforms, |id| {
                        platform_label(&f.platform_options, id)
                    }),
                ]
                .into_iter()
                .flatten()
                .collect();
                Some(parts.join(", ")).filter(|text| !text.is_empty())
            }
            FilterRow::Size => picked_text(&t, &f.sizes, size_label),
            FilterRow::Hltb => picked_text(&t, &f.hltb, hltb_label),
            FilterRow::Difficulty => picked_text(&t, &f.difficulty, difficulty_label),
            FilterRow::Reviews => picked_text(&t, &f.reviews, review_band_label),
            FilterRow::Controls => picked_text(&t, &f.controls, controls_filter_label),
            FilterRow::Players => picked_text(&t, &f.players, local_multiplayer_label),
            FilterRow::Online => picked_text(&t, &f.online, online_multiplayer_label),
            // The user's own filters (a game's options menu > Create a filter), once there is one.
            FilterRow::Custom => picked_text(&t, &custom_picked, |id| {
                custom_name(id).unwrap_or_else(|| id.to_string())
            }),
        }
    };
    // A row whose left arrow (or A) opens its sub-menu.
    let sub_row = |row: FilterRow| {
        let kind = SubMenuKind::Row(row);
        rsx! {
            MenuItem {
                key: "{row.as_str()}",
                focus_key: format!("{focus_key}:{}", row.as_str()),
                label: row.label(&t),
                icon: rsx! {
                    ChevronLeft { class: "filters-menu__arrow", aria_hidden: "true" }
                },
                trailing: row_value(row).map(|value| rsx! {
                    span { class: "filters-menu__value", "{value}" }
                }),
                on_press: move |_: ()| press_row.call(kind),
                on_arrow_press: move |direction: Direction| arrow_on_row.call((kind, direction)),
            }
        }
    };
    // Hidden / Favorites / Recompilations: a toggle; turning one on is not possible while the menu is full. `icon`
    // sits where the other rows have their arrow (Hidden's closed eye, Favorites' heart, Recompilations' up arrow), so
    // the names still line up; without one the name is indented instead.
    let toggle_row = |key: &str,
                      label: String,
                      on: bool,
                      count: usize,
                      on_toggle: EventHandler<bool>,
                      icon: Option<Element>| {
        let class = icon.is_none().then(|| "filters-menu__indented".to_string());
        rsx! {
            MenuItem {
                focus_key: format!("{focus_key}:{key}"),
                label,
                icon,
                class,
                selected: on,
                disabled: !on && full,
                trailing: tick_or_count(on, count),
                on_press: move |_: ()| on_toggle.call(!on),
            }
        }
    };

    let clearable = Rc::new(clearable_rows(
        &t,
        &filters,
        &row_order,
        &custom_picked,
        &custom_name,
    ));
    // Clear filters > one filter choice: only that one goes. The sub-menu stays open on the next row (the one before
    // when it was the last); once a single choice is left (no sub-menu any more) it closes, focus on Clear filters (or
    // on the first row when no filter is left, as that row goes too).
    let remove_choice = {
        let clearable = clearable.clone();
        let base_key = base_key.clone();
        let focus_key = focus_key.clone();
        move |key: String| {
            let Some(index) = clearable.iter().position(|c| c.key == key) else {
                return;
            };
            if sub.peek().is_none() {
                return;
            }
            (clearable[index].remove)();
            let next = clearable
                .get(index + 1)
                .or_else(|| clearable.get(index.checked_sub(1)?));
            match next {
                Some(next) if active > 2 => {
                    let target = format!(
                        "{}:{}",
                        sub_menu_key(&base_key, SubMenuKind::Clear),
                        next.key
                    );
                    rt::set_timeout(0, move || set_focus(&target));
                }
                _ => {
                    let target = if active > 1 {
                        format!("{focus_key}:clear")
                    } else {
                        format!("{focus_key}:{}", first_row.as_str())
                    };
                    sub.with_mut(|sub| {
                        if let Some(sub) = sub {
                            sub.leaving = Some(target);
                        }
                    });
                }
            }
        }
    };
    // Close the sub-menu without its restore, then clear everything; at once without one.
    let clear_from_menu = use_callback(move |_: ()| {
        if sub.peek().is_none() {
            clear_all.call(());
            return;
        }
        sub.with_mut(|sub| {
            if let Some(sub) = sub {
                sub.clearing = true;
            }
        });
    });

    let open = sub();
    let sub_style = open
        .as_ref()
        .and_then(|sub| sub.style.clone())
        .unwrap_or_else(|| UNPLACED_STYLE.to_string());
    let clearing = open.as_ref().is_some_and(|sub| sub.clearing);
    let leaving = open.as_ref().is_some_and(|sub| sub.leaving.is_some());
    let sub_menu = open.map(|sub| match sub.kind {
        SubMenuKind::Clear => rsx! {
            ClearSubMenu {
                key: "{SubMenuKind::Clear.as_str()}",
                base_key: base_key.clone(),
                style: sub_style,
                choices: clearable.to_vec(),
                on_all: clear_from_menu,
                on_remove: remove_choice,
                on_close: close_sub,
                on_close_all: on_close,
                restore_focus: !clearing && !leaving,
            }
        },
        SubMenuKind::Row(FilterRow::Custom) => rsx! {
            CustomSubMenu {
                key: "{FilterRow::Custom.as_str()}",
                base_key: base_key.clone(),
                style: sub_style,
                filters: custom_filters.to_vec(),
                picked: custom_picked.clone(),
                counts: filters.custom_counts.clone(),
                full,
                on_pick: {
                    let (filters, custom_picked) = (filters.clone(), custom_picked.clone());
                    move |value: String| {
                        pick_choice(FilterRow::Custom, &filters, &custom_picked, &value)
                    }
                },
                on_close: close_sub,
                on_close_all: on_close,
                restore_focus: !clearing,
            }
        },
        SubMenuKind::Row(row) => {
            let f = &filters;
            let (picked, options) = match row {
                FilterRow::Platform => (
                    f.stores
                        .iter()
                        .map(|id| format!("{STORE_PREFIX}{id}"))
                        .chain(f.platforms.iter().cloned())
                        .collect(),
                    platform_menu_options(f),
                ),
                FilterRow::Genre => (f.tags.clone(), genre_options(&t, &f.tag_options, &f.tags)),
                FilterRow::Era => (f.eras.clone(), era_options(&t, &f.era_options, &f.eras)),
                FilterRow::Size => (f.sizes.clone(), size_options(&t)),
                FilterRow::Online => (f.online.clone(), online_options()),
                FilterRow::Players => (f.players.clone(), players_options(&t)),
                FilterRow::Controls => (
                    f.controls.clone(),
                    controls_options(&t, &f.controls_options, &f.controls),
                ),
                FilterRow::Hltb => (f.hltb.clone(), hltb_options(&t)),
                FilterRow::Difficulty => (f.difficulty.clone(), difficulty_options(&t)),
                FilterRow::Reviews => (f.reviews.clone(), reviews_options(&t)),
                // Has a sub-menu of its own (above).
                FilterRow::Custom => (Vec::new(), Vec::new()),
            };
            let label = if row == FilterRow::Hltb {
                t.t("library.filters.hltbTitle")
            } else {
                row.label(&t)
            };
            // The systems and the stores each count as one choice: either part takes more once it has one.
            let full = if row == FilterRow::Platform {
                SubMenuFull {
                    stores: full && f.stores.is_empty(),
                    others: full && f.platforms.is_empty(),
                }
            } else {
                SubMenuFull {
                    stores: full,
                    others: full,
                }
            };
            let filters = filters.clone();
            rsx! {
                SubMenu {
                    key: "{row.as_str()}",
                    base_key: base_key.clone(),
                    kind: sub.kind,
                    label,
                    style: sub_style,
                    picked,
                    full,
                    options,
                    on_pick: move |value: String| pick_choice(row, &filters, &[], &value),
                    on_close: close_sub,
                    on_close_all: on_close,
                    restore_focus: !clearing,
                }
            }
        }
    });

    let position = position();
    let class = cx!(
        "select-menu",
        position
            .is_some_and(|position| position.above)
            .then_some("select-menu--above")
    );
    let style = position.map_or_else(|| UNPLACED_STYLE.to_string(), |position| position.css());
    // With more than one filter on: a sub-menu with All and one row for each of them. Its arrow sits on the left like
    // the other sub-menu rows', before the X.
    let several = active > 1;
    let clear_icon = if several {
        rsx! {
            span { class: "filters-menu__clear-icons", aria_hidden: "true",
                ChevronLeft { class: "filters-menu__arrow" }
                X {}
            }
        }
    } else {
        rsx! {
            X { aria_hidden: "true" }
        }
    };
    rsx! {
        Portal {
            div {
                "data-ref": "{backdrop}",
                class: "select-menu-backdrop",
                onclick: move |event: MouseEvent| event.stop_propagation(),
                FocusContext { value: focus_key.clone(),
                    div {
                        "data-ref": "{node}",
                        class: "{class}",
                        style: "{style}",
                        role: "menu",
                        aria_label: t.t("library.filters.pill"),
                        "data-focus-key": "{focus_key}",
                        Menu {
                            if active > 0 {
                                MenuItem {
                                    focus_key: format!("{focus_key}:clear"),
                                    label: t.t("library.filters.clear"),
                                    icon: clear_icon,
                                    on_press: move |_: ()| {
                                        if several {
                                            press_row.call(SubMenuKind::Clear);
                                        } else {
                                            clear_from_menu.call(());
                                        }
                                    },
                                    on_arrow_press: move |direction: Direction| {
                                        !several || arrow_on_row.call((SubMenuKind::Clear, direction))
                                    },
                                }
                            }
                            {row_order.iter().map(|row| sub_row(*row))}
                            {toggle_row(
                                "hidden",
                                t.t("library.filters.hidden"),
                                filters.hidden,
                                filters.hidden_count,
                                filters.on_hidden,
                                // A closed eye: the games kept out of sight.
                                Some(hidden_icon("filters-menu__arrow")),
                            )}
                            {toggle_row(
                                "favorites",
                                t.t("library.filters.favorites"),
                                filters.favorites,
                                filters.favorite_count,
                                filters.on_favorites,
                                // Filled while the filter is on, like the game page's favourite button.
                                Some(favorites_icon("filters-menu__arrow", filters.favorites)),
                            )}
                            {toggle_row(
                                "recomp",
                                t.t("library.filters.recompilations"),
                                filters.recomp,
                                filters.recomp_count,
                                filters.on_recomp,
                                // The recompilation mark (the UP button beside Play), filled while the filter is on.
                                Some(recomp_icon("filters-menu__arrow", filters.recomp)),
                            )}
                        }
                        if full {
                            p { class: "filters-menu__note", role: "status",
                                {t.tv("library.filters.full", translate_vars! { "max" => MAX_FILTER_CHOICES })}
                            }
                        }
                    }
                }
                {sub_menu}
            }
        }
    }
}

/// Whether the menu holds MAX_FILTER_CHOICES already, so choices not picked cannot be added: the same for every choice
/// of a sub-menu, but for Platform's two parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SubMenuFull {
    /// For Platform's stores.
    stores: bool,
    /// For every other choice.
    others: bool,
}

impl SubMenuFull {
    fn is_full(self, value: &str) -> bool {
        if value.starts_with(STORE_PREFIX) {
            self.stores
        } else {
            self.others
        }
    }
}

#[derive(Props, Clone, PartialEq)]
struct SubMenuProps {
    /// The pill's focus key (FiltersPillProps.focus_key).
    base_key: String,
    kind: SubMenuKind,
    label: String,
    style: String,
    /// The choices picked in this sub-menu (none: its "All …" option is ticked).
    picked: Vec<String>,
    full: SubMenuFull,
    options: Vec<MenuOption>,
    /// A choice was pressed (picked again: turned off; ALL: every choice of this sub-menu cleared).
    on_pick: EventHandler<String>,
    on_close: EventHandler<()>,
    /// RT: the whole Filters menu closes.
    on_close_all: EventHandler<()>,
    /// False while it closes for the X: focus goes to the first row instead of back to the row that opened it.
    restore_focus: bool,
}

/// A sub-menu of the Filters menu (Genre, Release, Tags, Platform, Size, H.L.T.B., Difficulty, Reviews): its options,
/// the picked ones ticked. Pressing a choice turns it on or off and the sub-menu stays open; right or B steps back to
/// the Filters menu, RT closes both.
#[component]
fn SubMenu(props: SubMenuProps) -> Element {
    let SubMenuProps {
        base_key,
        kind,
        label,
        style,
        picked,
        full,
        options,
        on_pick,
        on_close,
        on_close_all,
        restore_focus,
    } = props;
    let focus_key = sub_menu_key(&base_key, kind);
    let item_key = |option: &str| format!("{focus_key}:{option}");
    // The first picked choice, else the first option (ALL, or Platform's "All Stores").
    let first = picked
        .first()
        .or_else(|| options.iter().find(|o| !o.separator).map(|o| &o.value))
        .map_or(ALL, String::as_str);
    let layer = use_focus_layer(FocusLayerOptions {
        focus_key: focus_key.clone(),
        preferred_child_focus_key: Some(item_key(first)),
        restore_focus: Some(restore_focus),
        ..Default::default()
    });
    use_action_handlers_on_layer(
        &layer.layer_id,
        [
            (ButtonAction::Back, takes(move || on_close.call(()))),
            (ButtonAction::Rt, takes(move || on_close_all.call(()))),
        ]
        .into_iter()
        .collect::<ActionHandlers>(),
        None,
    );
    use_context_provider({
        let layer_id = layer.layer_id.clone();
        move || Signal::new(LayerContext(layer_id))
    });
    let rows = options.iter().map(|option| {
        let value = option.value.clone();
        if option.separator {
            return rsx! {
                // Only a line to look at: a listbox holds options only, so screen readers skip it.
                div {
                    key: "{value}",
                    class: "filters-menu__sep",
                    role: "separator",
                    "aria-orientation": "horizontal",
                    aria_hidden: "true",
                }
            };
        }
        let on = if value == ALL {
            picked.is_empty()
        } else {
            picked.contains(&value)
        };
        let blocked = !on && full.is_full(&value) && value != ALL;
        rsx! {
            MenuItem {
                key: "{value}",
                focus_key: item_key(&value),
                label: option.label.clone(),
                art: option.art.clone(),
                icon: option.icon.clone(),
                selected: on,
                // With every filter slot used, the other choices are greyed and do nothing, but stay focusable: a list
                // without an "All" row (Local / Online Multiplayer) must still hold the controller's focus.
                class: blocked.then(|| "control--disabled".to_string()),
                trailing: on.then(|| rsx! {
                    Check { class: "select-menu__check" }
                }),
                on_press: move |_: ()| {
                    if !blocked {
                        on_pick.call(value.clone());
                    }
                },
                on_arrow_press: move |direction: Direction| {
                    if direction != Direction::Right {
                        return true;
                    }
                    on_close.call(());
                    false
                },
            }
        }
    });
    rsx! {
        FocusContext { value: focus_key.clone(),
            div {
                "data-ref": "{layer.node}",
                class: "select-menu filters-menu--genres",
                style: "{style}",
                role: "listbox",
                aria_label: "{label}",
                "aria-multiselectable": "true",
                "data-focus-key": "{focus_key}",
                Menu { {rows} }
            }
        }
    }
}

#[derive(Props, Clone, PartialEq)]
struct ClearSubMenuProps {
    base_key: String,
    style: String,
    choices: Vec<ClearRow>,
    on_all: EventHandler<()>,
    /// A row pressed: its ClearRow.key.
    on_remove: EventHandler<String>,
    on_close: EventHandler<()>,
    on_close_all: EventHandler<()>,
    /// False while it closes for All or its last row: focus goes elsewhere, not back to Clear filters.
    restore_focus: bool,
}

/// Filters > Clear filters' sub-menu (while more than one choice is on): All turns every filter of the tab off; each
/// row below is one choice (what it is on the right), and pressing it turns only that one off. Right or B steps back
/// to the Filters menu, RT closes both.
#[component]
fn ClearSubMenu(props: ClearSubMenuProps) -> Element {
    let ClearSubMenuProps {
        base_key,
        style,
        choices,
        on_all,
        on_remove,
        on_close,
        on_close_all,
        restore_focus,
    } = props;
    let t = use_t();
    let focus_key = sub_menu_key(&base_key, SubMenuKind::Clear);
    let item_key = |value: &str| format!("{focus_key}:{value}");
    let layer = use_focus_layer(FocusLayerOptions {
        focus_key: focus_key.clone(),
        preferred_child_focus_key: Some(item_key(ALL)),
        restore_focus: Some(restore_focus),
        ..Default::default()
    });
    use_action_handlers_on_layer(
        &layer.layer_id,
        [
            (ButtonAction::Back, takes(move || on_close.call(()))),
            (ButtonAction::Rt, takes(move || on_close_all.call(()))),
        ]
        .into_iter()
        .collect::<ActionHandlers>(),
        None,
    );
    use_context_provider({
        let layer_id = layer.layer_id.clone();
        move || Signal::new(LayerContext(layer_id))
    });
    let close_on_right = use_callback(move |direction: Direction| {
        if direction != Direction::Right {
            return true;
        }
        on_close.call(());
        false
    });
    let rows = choices.into_iter().map(|entry| {
        let key = entry.key;
        rsx! {
            MenuItem {
                key: "{key}",
                focus_key: item_key(&key),
                label: entry.label,
                trailing: rsx! {
                    span { class: "filters-menu__value", "{entry.hint}" }
                },
                on_press: move |_: ()| on_remove.call(key.clone()),
                on_arrow_press: close_on_right,
            }
        }
    });
    rsx! {
        FocusContext { value: focus_key.clone(),
            div {
                "data-ref": "{layer.node}",
                class: "select-menu filters-menu--genres",
                style: "{style}",
                role: "menu",
                aria_label: t.t("library.filters.clear"),
                "data-focus-key": "{focus_key}",
                Menu {
                    MenuItem {
                        focus_key: item_key(ALL),
                        label: t.t("library.filters.all"),
                        on_press: on_all,
                        on_arrow_press: close_on_right,
                    }
                    {rows}
                }
            }
        }
    }
}

#[derive(Props, Clone, PartialEq)]
struct CustomSubMenuProps {
    base_key: String,
    style: String,
    filters: Vec<CustomFilter>,
    picked: Vec<String>,
    #[props(default)]
    counts: Option<HashMap<String, usize>>,
    full: bool,
    on_pick: EventHandler<String>,
    on_close: EventHandler<()>,
    on_close_all: EventHandler<()>,
    restore_focus: bool,
}

/// Filters > Custom's sub-menu: All Custom, then each of the user's filters with its icon (in its colour) and how many
/// cards it holds; picking works as the other sub-menus' (a game in any filter picked shows). Y or a right click on a
/// filter turns the sub-menu into that filter's actions: Rename, Change icon and Delete (asked first); B or right steps
/// back to the list. Each action closes the Filters menu first and opens the filter's dialog (or the question).
#[component]
fn CustomSubMenu(props: CustomSubMenuProps) -> Element {
    let CustomSubMenuProps {
        base_key,
        style,
        filters,
        picked,
        counts,
        full,
        on_pick,
        on_close,
        on_close_all,
        restore_focus,
    } = props;
    let t = use_t();
    let focus_key = sub_menu_key(&base_key, SubMenuKind::Row(FilterRow::Custom));
    let item_key = |value: &str| format!("{focus_key}:{value}");
    let edit_key = |action: &str| format!("{focus_key}:edit:{action}");
    // The filter whose actions are shown (none: the list).
    let mut editing = use_signal(|| None::<String>);
    let editing_filter = editing
        .read()
        .as_ref()
        .and_then(|id| filters.iter().find(|f| f.id == *id))
        .cloned();
    let layer = use_focus_layer(FocusLayerOptions {
        focus_key: focus_key.clone(),
        preferred_child_focus_key: Some(item_key(picked.first().map_or(ALL, String::as_str))),
        restore_focus: Some(restore_focus),
        ..Default::default()
    });
    // One step back: from a filter's actions to the list (focus on that filter), from the list to the Filters menu.
    let step_back = use_callback({
        let focus_key = focus_key.clone();
        move |_: ()| {
            let Some(id) = editing.peek().clone() else {
                on_close.call(());
                return;
            };
            editing.set(None);
            let key = format!("{focus_key}:{id}");
            rt::set_timeout(0, move || set_focus(&key));
        }
    });
    let edit = use_callback({
        let rename_key = edit_key("rename");
        move |id: String| {
            editing.set(Some(id));
            let rename_key = rename_key.clone();
            rt::set_timeout(0, move || set_focus(&rename_key));
        }
    });
    // Y on a filter: its actions.
    let on_y = {
        let filters = filters.clone();
        let prefix = item_key("");
        takes(move || {
            if editing.peek().is_some() {
                return;
            }
            let current = get_current_focus_key().unwrap_or_default();
            let id = current.strip_prefix(&prefix).unwrap_or_default();
            if filters.iter().any(|f| f.id == id) {
                edit.call(id.to_string());
            }
        })
    };
    use_action_handlers_on_layer(
        &layer.layer_id,
        [
            (ButtonAction::Back, takes(move || step_back.call(()))),
            (ButtonAction::Rt, takes(move || on_close_all.call(()))),
            (ButtonAction::Y, on_y),
        ]
        .into_iter()
        .collect::<ActionHandlers>(),
        None,
    );
    use_context_provider({
        let layer_id = layer.layer_id.clone();
        move || Signal::new(LayerContext(layer_id))
    });
    // Close the Filters menu, then run `open` (a dialog) once the menu has handed focus back.
    let leave_for = move |open: fn(&str), id: &str| {
        on_close_all.call(());
        let id = id.to_string();
        rt::set_timeout(0, move || open(&id));
    };
    let close_on_right = use_callback(move |direction: Direction| {
        if direction != Direction::Right {
            return true;
        }
        step_back.call(());
        false
    });
    let is_editing = editing_filter.is_some();
    let aria_label = editing_filter.as_ref().map_or_else(
        || t.t("library.filters.custom"),
        |filter| filter.name.clone(),
    );
    let content = if let Some(filter) = editing_filter {
        let (rename_id, icon_id, delete_id) =
            (filter.id.clone(), filter.id.clone(), filter.id.clone());
        rsx! {
            div { class: "filters-menu__heading",
                CustomFilterIconView { icon: filter.icon.clone(), class: "custom-filter-icon" }
                span { class: "u-truncate", "{filter.name}" }
            }
            Menu {
                MenuItem {
                    focus_key: edit_key("rename"),
                    label: t.t("library.filters.customRename"),
                    icon: rsx! {
                        Pencil {}
                    },
                    on_press: move |_: ()| {
                        leave_for(
                            |id| open_edit_custom_filter(id, Some(CustomFilterFocus::Name)),
                            &rename_id,
                        )
                    },
                    on_arrow_press: close_on_right,
                }
                MenuItem {
                    focus_key: edit_key("icon"),
                    label: t.t("library.filters.customIcon"),
                    icon: rsx! {
                        Palette {}
                    },
                    on_press: move |_: ()| {
                        leave_for(
                            |id| open_edit_custom_filter(id, Some(CustomFilterFocus::Icon)),
                            &icon_id,
                        )
                    },
                    on_arrow_press: close_on_right,
                }
                MenuItem {
                    focus_key: edit_key("delete"),
                    label: t.t("library.filters.customDelete"),
                    icon: rsx! {
                        Trash2 {}
                    },
                    danger: true,
                    on_press: move |_: ()| {
                        leave_for(|id| confirm_delete_custom_filter(id), &delete_id)
                    },
                    on_arrow_press: close_on_right,
                }
            }
        }
    } else {
        let rows = filters.iter().map(|filter| {
            let on = picked.contains(&filter.id);
            let blocked = !on && full;
            let count = counts
                .as_ref()
                .and_then(|counts| counts.get(&filter.id).copied())
                .unwrap_or(filter.game_ids.len());
            let (picked_id, edited_id) = (filter.id.clone(), filter.id.clone());
            rsx! {
                MenuItem {
                    key: "{filter.id}",
                    focus_key: item_key(&filter.id),
                    label: filter.name.clone(),
                    icon: custom_choice_icon(&filter.icon),
                    selected: on,
                    class: blocked.then(|| "control--disabled".to_string()),
                    trailing: tick_or_count(on, count),
                    on_press: move |_: ()| {
                        if !blocked {
                            on_pick.call(picked_id.clone());
                        }
                    },
                    on_arrow_press: close_on_right,
                    on_context_menu: move |event: MouseEvent| {
                        event.prevent_default();
                        edit.call(edited_id.clone());
                    },
                }
            }
        });
        rsx! {
            Menu {
                MenuItem {
                    focus_key: item_key(ALL),
                    label: t.t("library.filters.allCustom"),
                    selected: picked.is_empty(),
                    trailing: picked.is_empty().then(|| rsx! {
                        Check { class: "select-menu__check" }
                    }),
                    on_press: move |_: ()| on_pick.call(ALL.to_string()),
                    on_arrow_press: close_on_right,
                }
                {rows}
            }
            p { class: "filters-menu__note", {t.t("library.filters.customHint")} }
        }
    };
    rsx! {
        FocusContext { value: focus_key.clone(),
            div {
                "data-ref": "{layer.node}",
                class: "select-menu filters-menu--genres",
                style: "{style}",
                role: if is_editing { "menu" } else { "listbox" },
                aria_label: "{aria_label}",
                "aria-multiselectable": (!is_editing).then_some("true"),
                "data-focus-key": "{focus_key}",
                {content}
            }
        }
    }
}

/// The Filters menu's height for placing it: its twelve rows, the X and the padding, in px at 1080p.
const MENU_ESTIMATE_U: f64 = 13.0 * 60.0 + 24.0;

/// Where the Filters menu goes, in px.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct MenuPosition {
    pub(super) left: f64,
    pub(super) min_width: f64,
    pub(super) max_height: f64,
    /// The menu opens upward: `edge` is its distance from the window's bottom, not its top.
    pub(super) above: bool,
    pub(super) edge: f64,
}

impl MenuPosition {
    /// The declarations for a `style` attribute.
    fn css(&self) -> String {
        format!(
            "left: {}px; min-width: {}px; max-height: {}px; overflow-y: auto; {}: {}px;",
            self.left,
            self.min_width,
            self.max_height,
            if self.above { "bottom" } else { "top" },
            self.edge
        )
    }
}

/// Where the menu goes for this pill; `None` when the pill is gone.
async fn place_menu(anchor: NodeRef) -> Option<MenuPosition> {
    let (rect, window) = futures::join!(anchor.rect(), dom::window_info());
    Some(menu_position(&rect?, window?.inner_height))
}

/// Left-aligned with and at least as wide as the pill: below it, or above it when there is more room there (a pill low
/// in Settings > Library); never taller than the window has room for.
pub(super) fn menu_position(rect: &DomRect, inner_height: f64) -> MenuPosition {
    let gap = GAP_U * unit(inner_height);
    let below = inner_height - rect.bottom - gap * 2.0;
    let room_above = rect.top - gap * 2.0;
    let above = below < MENU_ESTIMATE_U * unit(inner_height) && room_above > below;
    MenuPosition {
        left: js_round(rect.left),
        min_width: js_round(rect.width),
        max_height: js_round(if above { room_above } else { below }),
        above,
        edge: js_round(if above {
            inner_height - rect.top + gap
        } else {
            rect.bottom + gap
        }),
    }
}

/// The style of a sub-menu left of the Filters menu (`menu`); `None` when the menu is gone.
async fn place_sub_menu(menu: NodeRef) -> Option<String> {
    let (rect, window) = futures::join!(menu.rect(), dom::window_info());
    let window = window?;
    Some(sub_menu_style(
        &rect?,
        window.inner_width,
        window.inner_height,
    ))
}

/// Left of the Filters menu, level with its top.
pub(super) fn sub_menu_style(menu: &DomRect, inner_width: f64, inner_height: f64) -> String {
    let gap = GAP_U * unit(inner_height);
    format!(
        "right: {}px; top: {}px; max-height: {}px;",
        js_round(inner_width - menu.left + gap),
        js_round(menu.top),
        js_round(inner_height - menu.top - gap)
    )
}
