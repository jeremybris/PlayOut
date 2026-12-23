//! The Library's tabs as the user keeps them (Settings > Library; settings.ui.libraryTabs): each its filters and sort.
//! Pure helpers: names, defaults, the first run's tabs made from the platform tabs of earlier versions, and the
//! recommended tabs.
//!
//! PORT-NOTE: a TypeScript `Partial<LibraryTabFilters>` is a [`LibraryTabFilters`] here, with `..Default::default()`
//! for what is absent: every absent field read as its default ([] or false) in the original too.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::LazyLock;

use playout_shared::difficulty::{difficulty_label, is_difficulty_id};
use playout_shared::types::{
    Game, LibrarySortId, LibraryTabDef, LibraryTabFilters, Platform, PlatformKind, SourceId,
};
use serde_json::Value;

use crate::i18n::t;
use crate::lib::controls::controls_filter_label;
use crate::lib::format::intl::{js_slice_to, js_trim};
use crate::lib::hltb::HLTB_BUCKETS;
use crate::lib::install_size::SIZE_BUCKETS;
use crate::lib::library_view::{
    tab_label, LibraryTab, LIBRARY_ALL_TAB, LIBRARY_OTHER_TAB, LIBRARY_SETTINGS_TAB,
};
use crate::lib::local_multiplayer::{known_local_multiplayer_ids, local_multiplayer_label};
use crate::lib::online_multiplayer::{known_online_multiplayer_ids, online_multiplayer_label};
use crate::lib::platform_filters::{all_rom_platforms_label, ALL_ROM_PLATFORMS};
use crate::lib::release_eras::{current_era_ids, release_era_label};
use crate::lib::reviews::{is_review_band_id, review_band_label};
use crate::lib::steam_tags::{genre_filter_for, tag_filter_label};
use crate::lib::store_filters::{is_store_filter, store_filter_label};
use crate::rt;
use crate::window_local::WindowLocal;

/// Most tabs kept (the core's settings schema: MAX_LIBRARY_TABS): "+" and Add tab do nothing past it.
pub const MAX_LIBRARY_TABS_UI: usize = 40;

/// A new tab's sort order (Title A–Z), with the playable-first button on.
pub const DEFAULT_TAB_SORT: LibrarySortId = LibrarySortId::TitleAsc;

/// No filters: every list empty, every switch off.
///
/// `developers` / `publishers` / `difficulty` / `reviews` / `custom` are `None`: absent is none (left out of a saved
/// tab while empty, [`tab_filters_of`]).
pub fn empty_tab_filters() -> LibraryTabFilters {
    LibraryTabFilters::default()
}

/// Most names one developer / publisher list keeps (the core's settings schema: 100 choices per list).
pub const MAX_CREATOR_NAMES: usize = 100;

/// The longest developer / publisher name kept.
const MAX_CREATOR_NAME_LENGTH: usize = 200;

/// `list` with each value once, the first place kept (`[...new Set(list)]`).
fn each_once(list: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in list {
        if !out.contains(&value) {
            out.push(value);
        }
    }
    out
}

/// Developer / publisher names as a tab keeps them: trimmed, none empty, each once (case-insensitive, the first
/// spelling kept), at most MAX_CREATOR_NAMES of up to 200 characters.
pub fn creator_names(names: Option<&[String]>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in names.unwrap_or_default() {
        let name = js_slice_to(js_trim(raw), MAX_CREATOR_NAME_LENGTH);
        if !name.is_empty() && !out.iter().any(|n| same_name(Some(n), Some(name))) {
            out.push(name.to_string());
        }
        if out.len() >= MAX_CREATOR_NAMES {
            break;
        }
    }
    out
}

/// Whether a developer / publisher list holds this name (case-insensitive).
pub fn has_name(names: Option<&[String]>, name: &str) -> bool {
    !js_trim(name).is_empty()
        && names
            .unwrap_or_default()
            .iter()
            .any(|n| same_name(Some(n), Some(name)))
}

/// `names` with `name` added, or removed when it is there already (case-insensitive).
pub fn toggle_name(names: Option<&[String]>, name: &str) -> Vec<String> {
    let mut list = creator_names(names);
    if has_name(Some(&list), name) {
        list.retain(|n| !same_name(Some(n), Some(name)));
        return list;
    }
    list.push(name.to_string());
    creator_names(Some(&list))
}

/// A game page's developer / publisher filter: whether a card (any of its copies) is by one of the developers picked
/// (any one: names in one list are OR, as Genre's choices are) and by one of the publishers picked; both case-
/// insensitive, an empty list keeps every game.
///
/// `copies` may be games, `&Game`s or `Rc<Game>`s.
pub fn matches_creators<G: std::borrow::Borrow<Game>>(
    copies: &[G],
    developers: &[String],
    publishers: &[String],
) -> bool {
    if developers.is_empty() && publishers.is_empty() {
        return true;
    }
    let any_of = |names: Option<&[String]>, wanted: &[String]| -> bool {
        wanted.is_empty()
            || names
                .unwrap_or_default()
                .iter()
                .any(|n| wanted.iter().any(|w| same_name(Some(n), Some(w))))
    };
    copies.iter().any(|copy| {
        let metadata = &copy.borrow().metadata;
        any_of(metadata.developers.as_deref(), developers)
            && any_of(metadata.publishers.as_deref(), publishers)
    })
}

/// A choice a game page adds to the Library's current tab and Filters > Clear filters lists: a developer, a publisher
/// (by name), or a genre / Steam tag (by its Genre filter id, lib/steam_tags.rs: the tab's `tags`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TabChoice {
    Developer { name: String },
    Publisher { name: String },
    Genre { id: String },
}

/// A change to the lists a [`TabChoice`] is in (each a fresh list); `None`: that list stays as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChoicePatch {
    pub developers: Option<Vec<String>>,
    pub publishers: Option<Vec<String>>,
    pub tags: Option<Vec<String>>,
}

/// Whether a tab's filters hold this choice (the game page's button or chip shows it is on).
pub fn has_tab_choice(filters: Option<&LibraryTabFilters>, choice: &TabChoice) -> bool {
    let Some(filters) = filters else {
        return false;
    };
    match choice {
        TabChoice::Genre { id } => filters.tags.contains(id),
        TabChoice::Developer { name } => has_name(filters.developers.as_deref(), name),
        TabChoice::Publisher { name } => has_name(filters.publishers.as_deref(), name),
    }
}

/// The filter change that adds the choice to `filters`, or removes it when they hold it already.
pub fn toggled_choice(filters: &LibraryTabFilters, choice: &TabChoice) -> ChoicePatch {
    match choice {
        TabChoice::Genre { id } => {
            let mut tags = filters.tags.clone();
            if tags.contains(id) {
                tags.retain(|tag| tag != id);
            } else {
                tags.push(id.clone());
            }
            ChoicePatch {
                tags: Some(tags),
                ..Default::default()
            }
        }
        TabChoice::Developer { name } => ChoicePatch {
            developers: Some(toggle_name(filters.developers.as_deref(), name)),
            ..Default::default()
        },
        TabChoice::Publisher { name } => ChoicePatch {
            publishers: Some(toggle_name(filters.publishers.as_deref(), name)),
            ..Default::default()
        },
    }
}

/// The filter change that removes one choice (Filters > Clear filters' row for it); nothing when it is not on.
pub fn without_choice(filters: &LibraryTabFilters, choice: &TabChoice) -> ChoicePatch {
    if has_tab_choice(Some(filters), choice) {
        toggled_choice(filters, choice)
    } else {
        ChoicePatch::default()
    }
}

/// A developer, publisher or genre / tag a tab's filters hold: a row of Filters > Clear filters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClearableChoice {
    pub choice: TabChoice,
    /// The name shown ("FromSoftware", "RPG").
    pub label: String,
    /// What it is, at the right of the row: "Developer", "Publisher", "Genre".
    pub hint: String,
    /// Unique within the list (the row's focus key).
    pub key: String,
}

/// The developers, publishers and genres / tags of a tab's filters, in that order (Filters > Clear filters' rows).
pub fn clearable_choices(
    filters: &LibraryTabFilters,
    tag_label: impl Fn(&str) -> String,
) -> Vec<ClearableChoice> {
    let developers = creator_names(filters.developers.as_deref())
        .into_iter()
        .map(|name| ClearableChoice {
            label: name.clone(),
            hint: t("lib.tabs.hint.developer"),
            key: format!("developer:{}", name.to_lowercase()),
            choice: TabChoice::Developer { name },
        });
    let publishers = creator_names(filters.publishers.as_deref())
        .into_iter()
        .map(|name| ClearableChoice {
            label: name.clone(),
            hint: t("lib.tabs.hint.publisher"),
            key: format!("publisher:{}", name.to_lowercase()),
            choice: TabChoice::Publisher { name },
        });
    let genres = filters.tags.iter().map(|id| ClearableChoice {
        choice: TabChoice::Genre { id: id.clone() },
        label: tag_label(id),
        hint: t("lib.tabs.hint.genre"),
        key: format!("genre:{id}"),
    });
    developers.chain(publishers).chain(genres).collect()
}

/// A saved single name (before 0.9.42) followed by the lists, as one list.
fn creators_of(list: Option<&[String]>, legacy: Option<&str>) -> Vec<String> {
    let all: Vec<String> = legacy
        .map(str::to_string)
        .into_iter()
        .chain(list.unwrap_or_default().iter().cloned())
        .collect();
    creator_names(Some(&all))
}

/// `n.toString(36)`.
fn base36(mut n: u64) -> String {
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit((n % 36) as u32, 36).unwrap_or('0'));
        n /= 36;
        if n == 0 {
            break;
        }
    }
    digits.iter().rev().collect()
}

/// A fresh tab id: never one of the fixed ids (Settings), unique within a session and across sessions. `now`: the
/// time in ms (default: now).
pub fn new_tab_id(now: Option<i64>) -> String {
    static COUNTER: WindowLocal<Cell<u32>> = WindowLocal::new(|| Cell::new(0));
    let now = now.unwrap_or_else(rt::date_now);
    let counter = (COUNTER.get() + 1) % 1_000_000;
    COUNTER.set(counter);
    let sign = if now < 0 { "-" } else { "" };
    format!(
        "t{sign}{}{}",
        base36(now.unsigned_abs()),
        base36(u64::from(counter))
    )
}

/// What [`new_tab_def`] sets instead of its defaults.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewTabDefOptions {
    pub filters: Option<LibraryTabFilters>,
    pub sort: Option<LibrarySortId>,
    pub sort_reversed: Option<bool>,
    pub playable_first: Option<bool>,
}

/// A new tab: All Games (no filters) on Title A–Z with playable games first, or the filters and sort given. `id`:
/// default a fresh one ([`new_tab_id`]).
pub fn new_tab_def(partial: NewTabDefOptions, id: Option<&str>) -> LibraryTabDef {
    LibraryTabDef {
        id: id.map_or_else(|| new_tab_id(None), str::to_string),
        filters: partial.filters.unwrap_or_else(empty_tab_filters),
        sort: partial.sort.unwrap_or(DEFAULT_TAB_SORT),
        sort_reversed: partial.sort_reversed.unwrap_or(false),
        playable_first: partial.playable_first.unwrap_or(true),
        query: None,
    }
}

/// Whether an optional list is there but empty: a saved tab leaves it out.
fn is_empty_list(list: &Option<Vec<String>>) -> bool {
    list.as_ref().is_some_and(Vec::is_empty)
}

/// Whether one of the optional lists is there but empty.
fn has_empty_list(filters: &LibraryTabFilters) -> bool {
    [
        &filters.developers,
        &filters.publishers,
        &filters.difficulty,
        &filters.reviews,
        &filters.custom,
    ]
    .into_iter()
    .any(is_empty_list)
}

/// A saved tab as this version reads it: an empty `developers` / `publishers` / `difficulty` / `reviews` / `custom`
/// list is left out ([`tab_filters_of`]), as an older PlayOut syncing tabs would refuse it. Equal to `def` when
/// nothing changes.
///
/// PORT-NOTE: the older shapes the TypeScript also met here (the removed Playable First sort, a tab without the
/// playable-first button, one `developer` / `publisher` name instead of the lists) cannot be in a [`LibraryTabDef`]:
/// [`migrate_saved_tab_def`] reads those from the saved JSON.
pub fn migrate_tab_def(def: &LibraryTabDef) -> LibraryTabDef {
    if has_empty_list(&def.filters) {
        return LibraryTabDef {
            filters: tab_filters_of(&def.filters),
            ..def.clone()
        };
    }
    def.clone()
}

/// [`migrate_tab_def`] for a tab as it stands in settings.json, whatever version saved it: the removed Playable First
/// sort ('playable') becomes Recently played with the playable-first button on (the same order; a reversed one,
/// not-installed games first, has no match and loads unreversed), a tab saved before the button has it on, and one
/// developer / publisher name (before 0.9.42) is a list of one. The core reads settings.json the same way; this
/// covers tabs that did not pass through it. `None` for what is no tab at all (no id, or a sort order this version
/// does not know).
pub fn migrate_saved_tab_def(saved: &Value) -> Option<LibraryTabDef> {
    let saved_filters = saved.get("filters").unwrap_or(&Value::Null);
    let mut filters = saved_tab_filters(saved_filters);
    let developer = saved_filters.get("developer");
    let publisher = saved_filters.get("publisher");
    if developer.is_some() || publisher.is_some() {
        filters = tab_filters_with(
            &filters,
            developer.and_then(Value::as_str),
            publisher.and_then(Value::as_str),
        );
    }
    let flag = |key: &str| saved.get(key).and_then(Value::as_bool);
    let saved_sort = saved.get("sort")?.as_str()?;
    let removed_sort = saved_sort == "playable";
    let def = LibraryTabDef {
        id: saved.get("id")?.as_str()?.to_string(),
        filters,
        sort: if removed_sort {
            LibrarySortId::Recent
        } else {
            saved_sort.parse().ok()?
        },
        sort_reversed: !removed_sort && flag("sortReversed").unwrap_or(false),
        playable_first: removed_sort || flag("playableFirst").unwrap_or(true),
        query: saved
            .get("query")
            .and_then(Value::as_str)
            .map(str::to_string),
    };
    Some(migrate_tab_def(&def))
}

/// The filters of a tab as they stand in settings.json, nothing changed but what cannot be read: a malformed list
/// counts as an empty one, a malformed switch as off.
fn saved_tab_filters(saved: &Value) -> LibraryTabFilters {
    let optional = |key: &str| -> Option<Vec<String>> {
        saved.get(key).map(|list| {
            list.as_array()
                .map(|list| {
                    list.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        })
    };
    let list = |key: &str| optional(key).unwrap_or_default();
    let flag = |key: &str| saved.get(key).and_then(Value::as_bool).unwrap_or(false);
    LibraryTabFilters {
        platforms: list("platforms"),
        stores: list("stores"),
        genres: list("genres"),
        eras: list("eras"),
        tags: list("tags"),
        sizes: list("sizes"),
        hltb: list("hltb"),
        difficulty: optional("difficulty"),
        reviews: optional("reviews"),
        controls: list("controls"),
        players: list("players"),
        online: list("online"),
        hidden: flag("hidden"),
        favorites: flag("favorites"),
        recomp: flag("recomp"),
        developers: optional("developers"),
        publishers: optional("publishers"),
        custom: optional("custom"),
    }
}

/// A tab as it is saved: an empty `developers` / `publishers` / `difficulty` / `reviews` / `custom` list left out (an
/// older PlayOut syncing tabs refuses a key it does not know). Equal to `def` when there is none.
pub fn savable_tab_def(def: &LibraryTabDef) -> LibraryTabDef {
    let mut out = def.clone();
    let filters = &mut out.filters;
    for list in [
        &mut filters.developers,
        &mut filters.publishers,
        &mut filters.difficulty,
        &mut filters.reviews,
        &mut filters.custom,
    ] {
        if is_empty_list(list) {
            *list = None;
        }
    }
    out
}

/// The tabs as they are saved ([`savable_tab_def`]); an equal list when no tab changes.
pub fn savable_tabs(defs: &[LibraryTabDef]) -> Vec<LibraryTabDef> {
    defs.iter().map(savable_tab_def).collect()
}

/// The filters of a tab as this version keeps them. `developers` / `publishers` (and the other optional lists) are
/// left out while empty, so a tab without them is exactly what an older PlayOut accepts (the Library tabs sync with
/// paired PCs); readers take absent as [].
pub fn tab_filters_of(source: &LibraryTabFilters) -> LibraryTabFilters {
    tab_filters_with(source, None, None)
}

/// [`tab_filters_of`] for a tab saved before 0.9.42, which had one `developer` / `publisher` name: it gets it as its
/// list of one.
fn tab_filters_with(
    source: &LibraryTabFilters,
    developer: Option<&str>,
    publisher: Option<&str>,
) -> LibraryTabFilters {
    // An empty list is none.
    let listed = |list: Vec<String>| (!list.is_empty()).then_some(list);
    // Filters > Genre and Tags are one Genre filter since 0.1.185: a genre picked before counts as its choice (by
    // name or another spelling of it); one that is no choice any more goes.
    let mut tags = source.tags.clone();
    for genre in &source.genres {
        if let Some(filter) = genre_filter_for(genre) {
            let id = filter.id.to_string();
            if !id.is_empty() && !tags.contains(&id) {
                tags.push(id);
            }
        }
    }
    let known = |list: &Option<Vec<String>>, keep: &dyn Fn(&str) -> bool| {
        each_once(
            list.iter()
                .flatten()
                .filter(|id| keep(id.as_str()))
                .cloned(),
        )
    };
    // Filters > Custom: the user's filters' ids, each once (one with no filter here is kept: it may be another PC's,
    // and matching ignores it).
    let mut custom = known(&source.custom, &|id| {
        !id.is_empty() && id.encode_utf16().count() <= 200
    });
    custom.truncate(100);
    LibraryTabFilters {
        platforms: source.platforms.clone(),
        stores: source.stores.clone(),
        genres: Vec::new(),
        eras: current_era_ids(&source.eras),
        tags,
        sizes: source.sizes.clone(),
        hltb: source.hltb.clone(),
        // Filters > Difficulty: its levels, each once (an id this version does not know goes).
        difficulty: listed(known(&source.difficulty, &is_difficulty_id)),
        // Filters > Reviews: its score bands, each once (an id this version does not know goes).
        reviews: listed(known(&source.reviews, &|id| is_review_band_id(id))),
        controls: source.controls.clone(),
        players: known_local_multiplayer_ids(&source.players),
        online: known_online_multiplayer_ids(&source.online),
        hidden: source.hidden,
        favorites: source.favorites,
        recomp: source.recomp,
        developers: listed(creators_of(source.developers.as_deref(), developer)),
        publishers: listed(creators_of(source.publishers.as_deref(), publisher)),
        custom: listed(custom),
    }
}

/// Whether two tabs' filters are the same choices (order inside a list ignored).
pub fn same_tab_filters(a: &LibraryTabFilters, b: &LibraryTabFilters) -> bool {
    let same = |x: &[String], y: &[String]| x.len() == y.len() && x.iter().all(|v| y.contains(v));
    let same_optional = |x: &Option<Vec<String>>, y: &Option<Vec<String>>| {
        same(
            x.as_deref().unwrap_or_default(),
            y.as_deref().unwrap_or_default(),
        )
    };
    same(&a.platforms, &b.platforms)
        && same(&a.stores, &b.stores)
        && same(&a.genres, &b.genres)
        && same(&a.eras, &b.eras)
        && same(&a.tags, &b.tags)
        && same(&a.sizes, &b.sizes)
        && same(&a.hltb, &b.hltb)
        && same(&a.controls, &b.controls)
        && same(&a.players, &b.players)
        && same(&a.online, &b.online)
        && same_optional(&a.difficulty, &b.difficulty)
        && same_optional(&a.reviews, &b.reviews)
        && same_optional(&a.custom, &b.custom)
        && a.hidden == b.hidden
        && a.favorites == b.favorites
        && a.recomp == b.recomp
        && same_names(a.developers.as_deref(), b.developers.as_deref())
        && same_names(a.publishers.as_deref(), b.publishers.as_deref())
}

/// Whether two developer / publisher lists hold the same names (case-insensitive, order ignored).
fn same_names(a: Option<&[String]>, b: Option<&[String]>) -> bool {
    let x = creator_names(a);
    let y = creator_names(b);
    x.len() == y.len() && x.iter().all(|n| has_name(Some(&y), n))
}

/// Whether two developer / publisher names are the same one (case-insensitive; '' and absent are none).
pub fn same_name(a: Option<&str>, b: Option<&str>) -> bool {
    js_trim(a.unwrap_or_default()).to_lowercase() == js_trim(b.unwrap_or_default()).to_lowercase()
}

/// The name All Games: a tab with no filters, in the language shown.
///
/// PORT-NOTE: `ALL_GAMES_NAME` was a `let` reassigned when the language changed; it is read from the language here.
pub fn all_games_name() -> String {
    t("lib.tabs.allGames")
}

/// What importing this module did in the renderer (it subscribed the name above to the language).
pub fn init() {
    // Nothing is left to start: all_games_name reads the language itself. Kept for `app`'s list of modules.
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

/// Which filter a part of a tab's name comes from ([`TabNamePart`]): the icon the tab shows for it when "Icons for
/// tabs" is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TabNameKind {
    Platform,
    Store,
    GenreName,
    Era,
    Genre,
    Size,
    Hltb,
    Difficulty,
    Reviews,
    Controls,
    Players,
    Online,
    Recomp,
    Developer,
    Publisher,
    Custom,
    Favorites,
    Hidden,
}

impl TabNameKind {
    /// The original string (`data-choice`, keys).
    pub const fn as_str(&self) -> &'static str {
        match self {
            TabNameKind::Platform => "platform",
            TabNameKind::Store => "store",
            TabNameKind::GenreName => "genreName",
            TabNameKind::Era => "era",
            TabNameKind::Genre => "genre",
            TabNameKind::Size => "size",
            TabNameKind::Hltb => "hltb",
            TabNameKind::Difficulty => "difficulty",
            TabNameKind::Reviews => "reviews",
            TabNameKind::Controls => "controls",
            TabNameKind::Players => "players",
            TabNameKind::Online => "online",
            TabNameKind::Recomp => "recomp",
            TabNameKind::Developer => "developer",
            TabNameKind::Publisher => "publisher",
            TabNameKind::Custom => "custom",
            TabNameKind::Favorites => "favorites",
            TabNameKind::Hidden => "hidden",
        }
    }
}

impl std::fmt::Display for TabNameKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One active choice of a tab's filters: its filter, its id (a name for a developer / publisher) and its words.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TabNamePart {
    pub kind: TabNameKind,
    pub id: String,
    pub label: String,
}

/// A tab's active choices, one list per filter (the choices [`tab_name`] joins by "+"; the lists it joins by " · "),
/// in tab_name's order; [] with none (All Games). Settings > Library "Icons for tabs" draws them as icons (TabStrip).
///
/// `platform_label`: a platform's name (default: its id). `custom_name`: the name of one of the user's own filters
/// (default: none is known).
pub fn tab_name_groups(
    filters: &LibraryTabFilters,
    platform_label: Option<&dyn Fn(&str) -> String>,
    custom_name: Option<&dyn Fn(&str) -> Option<String>>,
) -> Vec<Vec<TabNamePart>> {
    fn parts(
        kind: TabNameKind,
        ids: &[String],
        label: impl Fn(&str) -> String,
    ) -> Vec<TabNamePart> {
        ids.iter()
            .map(|id| TabNamePart {
                kind,
                id: id.clone(),
                label: label(id),
            })
            .collect()
    }
    fn flag(kind: TabNameKind, on: bool, key: &str) -> Vec<TabNamePart> {
        if !on {
            return Vec::new();
        }
        vec![TabNamePart {
            kind,
            id: kind.as_str().to_string(),
            label: t(key),
        }]
    }
    let own_name = |name: &str| name.to_string();
    // A publisher that is also a developer picked is named once.
    let publishers: Vec<String> = creator_names(filters.publishers.as_deref())
        .into_iter()
        .filter(|name| !has_name(filters.developers.as_deref(), name))
        .collect();
    // A custom filter this PC does not know is left out.
    let custom = filters
        .custom
        .iter()
        .flatten()
        .filter_map(|id| {
            let label = custom_name.and_then(|name| name(id))?;
            (!label.is_empty()).then(|| TabNamePart {
                kind: TabNameKind::Custom,
                id: id.clone(),
                label,
            })
        })
        .collect();
    let groups = [
        parts(TabNameKind::Platform, &filters.platforms, |id| {
            platform_label.map_or_else(|| id.to_string(), |label| label(id))
        }),
        parts(TabNameKind::Store, &filters.stores, |id| {
            store_filter_label(id).to_string()
        }),
        parts(TabNameKind::GenreName, &filters.genres, own_name),
        parts(TabNameKind::Era, &filters.eras, |id| {
            release_era_label(id).to_string()
        }),
        parts(TabNameKind::Genre, &filters.tags, |id| {
            tag_filter_label(id).to_string()
        }),
        parts(TabNameKind::Size, &filters.sizes, size_label),
        parts(TabNameKind::Hltb, &filters.hltb, hltb_label),
        parts(
            TabNameKind::Difficulty,
            filters.difficulty.as_deref().unwrap_or_default(),
            difficulty_label,
        ),
        parts(
            TabNameKind::Reviews,
            filters.reviews.as_deref().unwrap_or_default(),
            |id| review_band_label(id).to_string(),
        ),
        parts(TabNameKind::Controls, &filters.controls, |id| {
            controls_filter_label(id).to_string()
        }),
        parts(TabNameKind::Players, &filters.players, |id| {
            local_multiplayer_label(id).to_string()
        }),
        parts(
            TabNameKind::Online,
            &filters.online,
            online_multiplayer_label,
        ),
        flag(TabNameKind::Recomp, filters.recomp, "lib.tabs.recomp"),
        parts(
            TabNameKind::Developer,
            &creator_names(filters.developers.as_deref()),
            own_name,
        ),
        parts(TabNameKind::Publisher, &publishers, own_name),
        custom,
        flag(
            TabNameKind::Favorites,
            filters.favorites,
            "lib.tabs.favorites",
        ),
        flag(TabNameKind::Hidden, filters.hidden, "lib.tabs.hidden"),
    ];
    groups.into_iter().filter(|list| !list.is_empty()).collect()
}

/// A tab's name, from its filters: every active choice, the choices of one filter joined by "+" and the filters by
/// " · " ("Epic · RPG · 2020-2025", "Epic + G.O.G · RPG"); "All Games" with none. Platform first, then PC (stores),
/// Genre, Release, Tags, Size, H.L.T.B., Difficulty, Reviews, Recompilations, developer, publisher (a game page's
/// buttons), the user's own filters (Filters > Custom, by `custom_name`; one it does not know is left out),
/// Favorites, Hidden.
pub fn tab_name(
    filters: &LibraryTabFilters,
    platform_label: Option<&dyn Fn(&str) -> String>,
    custom_name: Option<&dyn Fn(&str) -> Option<String>>,
) -> String {
    name_of_groups(&tab_name_groups(filters, platform_label, custom_name))
}

/// Most choices a tab draws as icons (TabStrip); the rest are counted in a "+N".
pub const MAX_TAB_ICONS: usize = 6;

/// How many of a tab's first icons share one bubble (TabStrip), drawn like All Platforms' three.
pub const TAB_TRIO_SIZE: usize = 3;

/// One stretch of a tab's drawn choices: one filter's choices, or TAB_TRIO_SIZE icons sharing one bubble.
#[derive(Debug, Clone, PartialEq)]
pub struct TabRun<P> {
    pub parts: Vec<P>,
    pub trio: bool,
}

/// A tab's choices in drawing order, its icons (`is_icon`; default: every choice) taken TAB_TRIO_SIZE at a time to
/// share one bubble each (the first three in one, the next three in a second; one or two left over keep bubbles of
/// their own). A shared bubble is drawn where the first of its icons was; every other choice keeps its order and
/// stays with its filter's choices (a filter split by a shared bubble goes on after it), and words between that
/// bubble's icons follow it.
///
/// PORT-NOTE: the original knew a choice again by object identity; here it is known by its place in `groups`.
pub fn tab_runs<P: Clone>(
    groups: &[Vec<P>],
    is_icon: Option<&dyn Fn(&P) -> bool>,
) -> Vec<TabRun<P>> {
    let icon = |part: &P| is_icon.map_or(true, |f| f(part));
    let icons: Vec<&P> = groups.iter().flatten().filter(|part| icon(part)).collect();
    // The icons in a shared bubble: whole trios from the front.
    let shared = icons.len() - icons.len() % TAB_TRIO_SIZE;
    let mut runs = Vec::new();
    let mut seen_icons = 0;
    for group in groups {
        let mut current: Vec<P> = Vec::new();
        let flush = |current: &mut Vec<P>, runs: &mut Vec<TabRun<P>>| {
            if !current.is_empty() {
                runs.push(TabRun {
                    parts: std::mem::take(current),
                    trio: false,
                });
            }
        };
        for part in group {
            let place = icon(part).then_some(seen_icons);
            if place.is_some() {
                seen_icons += 1;
            }
            match place {
                Some(place) if place < shared => {
                    if place % TAB_TRIO_SIZE == 0 {
                        flush(&mut current, &mut runs);
                        runs.push(TabRun {
                            parts: icons[place..place + TAB_TRIO_SIZE]
                                .iter()
                                .map(|part| (*part).clone())
                                .collect(),
                            trio: true,
                        });
                    }
                }
                _ => current.push(part.clone()),
            }
        }
        flush(&mut current, &mut runs);
    }
    runs
}

/// What [`capped_tab_groups`] keeps, and how many choices are left after it.
#[derive(Debug, Clone, PartialEq)]
pub struct CappedTabGroups<P> {
    pub groups: Vec<Vec<P>>,
    pub more: usize,
}

/// The choices a tab draws while "Icons for tabs" is on, in [`tab_name_groups`]' order: every choice up to and
/// including the `max`-th one drawn as an icon (`is_icon`, default every choice; a choice kept as words does not count
/// toward the limit), a filter's list cut short where the limit falls, and how many choices are left after it (shown
/// as "+N"). `max`: default MAX_TAB_ICONS.
pub fn capped_tab_groups<P: Clone>(
    groups: &[Vec<P>],
    is_icon: Option<&dyn Fn(&P) -> bool>,
    max: Option<usize>,
) -> CappedTabGroups<P> {
    let max = max.unwrap_or(MAX_TAB_ICONS);
    let mut out = Vec::new();
    let mut icons = 0;
    let mut more = 0;
    for group in groups {
        let mut kept = Vec::new();
        for part in group {
            if icons >= max {
                more += 1;
            } else {
                kept.push(part.clone());
                if is_icon.map_or(true, |f| f(part)) {
                    icons += 1;
                }
            }
        }
        if !kept.is_empty() {
            out.push(kept);
        }
    }
    CappedTabGroups { groups: out, more }
}

/// tab_name_groups' words as one name ("All Games" with none).
fn name_of_groups(groups: &[Vec<TabNamePart>]) -> String {
    if groups.is_empty() {
        return all_games_name();
    }
    groups
        .iter()
        .map(|list| {
            list.iter()
                .map(|part| part.label.as_str())
                .collect::<Vec<_>>()
                .join(" + ")
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The platform label [`tab_name`] uses: its short name ("SNES"), as the strip showed platform tabs; the id of a
/// platform that is not in `platforms_by_id` (a `&HashMap` or `&IndexMap` of platforms by id).
pub fn platform_label_of<'a>(
    platforms_by_id: impl IntoIterator<Item = (&'a String, &'a Platform)>,
) -> Rc<dyn Fn(&str) -> String> {
    let labels: HashMap<String, String> = platforms_by_id
        .into_iter()
        .map(|(id, platform)| (id.clone(), tab_label(platform)))
        .collect();
    Rc::new(move |id| {
        if id == ALL_ROM_PLATFORMS {
            return all_rom_platforms_label();
        }
        labels.get(id).cloned().unwrap_or_else(|| id.to_string())
    })
}

/// The strip's tabs: Settings first, then the user's tabs, each named by its filters (its choices kept for their
/// icons).
pub fn strip_tabs(
    defs: &[LibraryTabDef],
    platform_label: &dyn Fn(&str) -> String,
    custom_name: Option<&dyn Fn(&str) -> Option<String>>,
) -> Vec<LibraryTab> {
    let settings = LibraryTab {
        id: LIBRARY_SETTINGS_TAB.to_string(),
        label: t("lib.tabs.settings"),
        platform: None,
        platform_ids: None,
        groups: None,
    };
    std::iter::once(settings)
        .chain(defs.iter().map(|def| {
            let groups = tab_name_groups(&def.filters, Some(platform_label), custom_name);
            LibraryTab {
                id: def.id.clone(),
                label: name_of_groups(&groups),
                platform: None,
                platform_ids: None,
                groups: Some(groups),
            }
        }))
        .collect()
}

/// Whether an id (a tab's or a platform's) is one of the stores below Filters > Platform's line.
fn is_store_id(id: &str) -> bool {
    id.parse::<SourceId>().is_ok_and(is_store_filter)
}

/// The first run's tabs, made from the platform tabs of earlier versions (library_view's library_tabs) in their order:
/// All Games with no filters, a store's tab with Filters > Platform (below the line) on that store, a console's with
/// Filters > Platform on it, Other with Filters > Platform (below the line) on the stores folded into it and Filters >
/// Platform on the other systems (two tabs when it folded both). All on Title A–Z with playable games first. The All
/// Games tab keeps the id 'all', so a remembered position on it carries over.
pub fn migrate_tabs(tabs: &[LibraryTab]) -> Vec<LibraryTabDef> {
    let on_stores = |stores: Vec<String>, id: &str| {
        let filters = LibraryTabFilters {
            stores,
            ..Default::default()
        };
        new_tab_def(
            NewTabDefOptions {
                filters: Some(filters),
                ..Default::default()
            },
            Some(id),
        )
    };
    let on_platforms = |platforms: Vec<String>, id: &str| {
        let filters = LibraryTabFilters {
            platforms,
            ..Default::default()
        };
        new_tab_def(
            NewTabDefOptions {
                filters: Some(filters),
                ..Default::default()
            },
            Some(id),
        )
    };
    let all_games = || new_tab_def(NewTabDefOptions::default(), Some(LIBRARY_ALL_TAB));
    let mut out: Vec<LibraryTabDef> = Vec::new();
    for tab in tabs {
        if tab.id == LIBRARY_SETTINGS_TAB {
            continue;
        }
        if tab.id == LIBRARY_ALL_TAB {
            out.push(all_games());
        } else if tab.id == LIBRARY_OTHER_TAB {
            // Other folded stores and systems alike: its stores go below Filters > Platform's line and its systems
            // above it, two tabs when it had both (the two filters narrow together, so one tab would show neither).
            let (stores, systems): (Vec<String>, Vec<String>) = tab
                .platform_ids
                .iter()
                .flatten()
                .cloned()
                .partition(|id| is_store_id(id));
            if !stores.is_empty() {
                let id = if systems.is_empty() {
                    tab.id.clone()
                } else {
                    format!("{}-stores", tab.id)
                };
                out.push(on_stores(stores, &id));
            }
            if !systems.is_empty() {
                out.push(on_platforms(systems, &tab.id));
            }
        } else if tab
            .platform
            .as_ref()
            .is_some_and(|platform| platform.kind == PlatformKind::Store)
            && is_store_id(&tab.id)
        {
            out.push(on_stores(vec![tab.id.clone()], &tab.id));
        } else {
            out.push(on_platforms(vec![tab.id.clone()], &tab.id));
        }
    }
    if !out.iter().any(|def| def.id == LIBRARY_ALL_TAB) {
        out.insert(0, all_games());
    }
    out
}

/// A tab Settings > Library recommends: what it is called and the tab it adds.
#[derive(Debug, Clone)]
pub struct RecommendedTab {
    pub key: &'static str,
    name: fn() -> String,
    description: fn() -> String,
    pub filters: LibraryTabFilters,
    pub sort: LibrarySortId,
    /// The playable-first button.
    pub playable_first: bool,
}

impl RecommendedTab {
    /// What it is called, in the language shown.
    pub fn name(&self) -> String {
        (self.name)()
    }

    /// What it shows, in the language shown.
    pub fn description(&self) -> String {
        (self.description)()
    }
}

/// Each recommended tab has a key of its own.
impl PartialEq for RecommendedTab {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

/// Settings > Library's recommended tabs (more to come). Names and descriptions are read in the language shown.
pub static RECOMMENDED_TABS: LazyLock<Vec<RecommendedTab>> = LazyLock::new(|| {
    vec![RecommendedTab {
        key: "all-games",
        name: all_games_name,
        description: || t("lib.tabs.recommended.allGames"),
        filters: empty_tab_filters(),
        sort: DEFAULT_TAB_SORT,
        playable_first: true,
    }]
});

/// Whether a recommended tab is already one of the tabs: a tab with the same filters (the same games), whatever its
/// sort and playable-first button, so an All Games tab saved on another sort (or migrated from Playable First) counts.
pub fn has_recommended_tab(defs: &[LibraryTabDef], tab: &RecommendedTab) -> bool {
    let filters = tab_filters_of(&tab.filters);
    defs.iter().any(|d| same_tab_filters(&d.filters, &filters))
}

/// `defs` with tab `id` moved `delta` places (clamped to the ends); the same list when it cannot move.
pub fn move_tab(defs: &[LibraryTabDef], id: &str, delta: i32) -> Vec<LibraryTabDef> {
    let mut next = defs.to_vec();
    let Some(from) = defs.iter().position(|d| d.id == id) else {
        return next;
    };
    let to = from
        .saturating_add_signed(delta as isize)
        .min(defs.len() - 1);
    if to != from {
        let tab = next.remove(from);
        next.insert(to, tab);
    }
    next
}

/// The tab that takes the place of a removed one: the next to its right, else the one to its left. None when the
/// removed tab was the only one.
pub fn neighbour_after_removal(defs: &[LibraryTabDef], removed_id: &str) -> Option<String> {
    let neighbour = match defs.iter().position(|d| d.id == removed_id) {
        None => defs.first(),
        Some(index) => defs
            .get(index + 1)
            .or_else(|| index.checked_sub(1).and_then(|left| defs.get(left))),
    };
    neighbour.map(|def| def.id.clone())
}
