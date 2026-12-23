//! Which cards a Library tab shows: the Library grid's filtering (screens/library/library.rs), as pure steps it keeps
//! in separate memos, and whole (tab_shows_game) for a game page that asks whether the Library would show its card.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use playout_shared::difficulty::{
    picked_difficulty, tag_difficulty, EffectiveDifficulty, DEFAULT_DIFFICULTY,
};
use playout_shared::types::{CustomFilter, Game, Platform, RemoteLibrary};

use super::controls::controls_filter_ids;
use super::copies::{CopyGroup, CopyOptions};
use super::custom_filters::custom_game_ids;
use super::format::intl::js_trim;
use super::hltb::{hltb_bucket_of, hltb_hours};
use super::install_size::{install_size_bytes, size_bucket_of};
use super::library::{hidden_games, visible_games, GameVisibility};
use super::library_tabs::matches_creators;
use super::library_view::{active_players_of, filter_library, LibraryFilterInput, LIBRARY_ALL_TAB};
use super::local_multiplayer::{is_peer_party_choice, matches_local_multiplayer};
use super::online_multiplayer::matches_online_multiplayer;
use super::platform_filters::{matches_platform_filter, ALL_ROM_PLATFORMS};
use super::release_eras::{release_era_of, release_time, release_year};
use super::reviews::{review_band_of, review_score_of, review_value_of, ReviewValue};
use super::store_filters::{matches_store_filter, platform_kind_of, PlatformKindOf, ALL_STORES};
use super::streaming::{collapse_with_remote, host_games_shown, with_remote_games};

/// The view's filters that pick the cards (state/ui.rs LibraryFilters).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TabCardFilters {
    pub query: String,
    pub platforms: Vec<String>,
    pub stores: Vec<String>,
    pub genres: Vec<String>,
    pub tags: Vec<String>,
    pub eras: Vec<String>,
    pub sizes: Vec<String>,
    pub hltb: Vec<String>,
    /// Filters > Difficulty: playout_shared::difficulty ids; empty = every level.
    pub difficulty: Vec<String>,
    /// Filters > Reviews: lib/reviews.rs REVIEW_BANDS ids; empty = every game.
    pub reviews: Vec<String>,
    pub controls: Vec<String>,
    pub players: Vec<String>,
    pub online: Vec<String>,
    pub hidden: bool,
    pub favorites: bool,
    pub recomp: bool,
    pub developers: Vec<String>,
    pub publishers: Vec<String>,
    /// Filters > Custom: the user's filters picked (ids); empty = every game.
    pub custom: Vec<String>,
    /// The user's filters (settings.library.custom_filters) the `custom` ids are looked up in; an id not among them is
    /// ignored (none known: the filter keeps every card).
    pub custom_filters: Vec<CustomFilter>,
    /// Local Multiplayer > L.A.N. Party: the ids of the games PeerParty is offered for (state/peerparty.rs, from the
    /// core). None: none yet, so the choice keeps no card.
    pub lan_party: Option<HashSet<String>>,
}

/// The first value `of` knows: the card's own copy's, else the first other copy's.
fn of_card<T>(group: &CopyGroup, of: impl Fn(&Game) -> Option<T>) -> Option<T> {
    of(&group.game).or_else(|| group.copies.iter().find_map(of))
}

/// The card's own copy, then every copy of the game.
fn all_copies(group: &CopyGroup) -> impl Iterator<Item = &Game> {
    std::iter::once(&group.game).chain(&group.copies)
}

/// Filters > Recompilations: a card any copy of which has a recompilation available (Game.metadata.recomp, written by
/// the core's recomp module when a catalog entry matches; the UP button beside Play).
pub fn has_recomp(group: &CopyGroup) -> bool {
    // Installed or not, and host-only games ready to download too (this PC matches those itself, core streaming).
    all_copies(group).any(|copy| copy.metadata.recomp.is_some())
}

/// Filters > Platform with both "All Platforms" (every emulation game) and "All Stores" (every PC game) on: the two
/// sides of the line would each keep only their own half and so, together, no game; picked together they mean every
/// game instead, as if neither were on (one card per game). The other filters still apply as usual.
pub fn every_platform_and_store(platforms: &[String], stores: &[String]) -> bool {
    platforms.iter().any(|id| id == ALL_ROM_PLATFORMS) && stores.iter().any(|id| id == ALL_STORES)
}

/// Filters > Platform's systems and stores narrow the games before the same game's copies collapse into one card
/// (lib/copies.rs), so an Epic tab shows the Epic copy of a game owned on Epic and Steam.
pub fn tab_pool_of(
    pool: &[Game],
    platforms: &[String],
    stores: &[String],
    kind_of: &PlatformKindOf,
) -> Vec<Game> {
    if platforms.is_empty() && stores.is_empty() || every_platform_and_store(platforms, stores) {
        return pool.to_vec();
    }
    let on_platforms: HashSet<String> = platforms.iter().cloned().collect();
    let in_stores: HashSet<String> = stores.iter().cloned().collect();
    pool.iter()
        .filter(|g| {
            matches_platform_filter(g, &on_platforms, kind_of)
                && matches_store_filter(g, &in_stores, kind_of)
        })
        .cloned()
        .collect()
}

/// Every copy has its own card while searching or with Filters > Platform / PC on (so the PS2 and the Xbox copy can
/// both be found); otherwise one card per game.
pub fn every_copy_of(query: &str, platforms: &[String], stores: &[String]) -> bool {
    if !js_trim(query).is_empty() {
        return true;
    }
    if every_platform_and_store(platforms, stores) {
        return false;
    }
    !platforms.is_empty() || !stores.is_empty()
}

/// The cards of a tab's games (tab_pool_of), before the other filters.
pub fn tab_groups_of(tab_pool: &[Game], every_copy: bool, show_duplicates: bool) -> Vec<CopyGroup> {
    if !every_copy {
        let options = CopyOptions {
            show_duplicates: Some(show_duplicates),
        };
        return collapse_with_remote(tab_pool, options);
    }
    tab_pool
        .iter()
        .map(|game| CopyGroup {
            game: game.clone(),
            copies: vec![game.clone()],
        })
        .collect()
}

/// What [`filter_tab_groups`] answers: the cards kept, and what the sorts go by for **every** card, by the id of the
/// card's game. A map has no entry for a card whose value is not known.
#[derive(Clone, Debug, PartialEq)]
pub struct FilteredTabGroups<G = CopyGroup> {
    pub kept: Vec<G>,
    pub size_of_group: HashMap<String, i64>,
    pub release_of_group: HashMap<String, i64>,
    pub players_of_group: HashMap<String, i64>,
    pub reviews_of_group: HashMap<String, ReviewValue>,
    pub difficulty_of_group: HashMap<String, EffectiveDifficulty>,
    pub hltb_of_group: HashMap<String, f64>,
}

/// The cards the rest of the filters keep (search, Genre, developers / publishers, Favorites, Local and Online
/// Multiplayer, Recompilations, Release, Size, H.L.T.B., Difficulty, Reviews, Controls), with each card's size, release
/// time and players online now and review score (its own copy's, else another copy's) for the sort.
///
/// `tab_groups` may be `CopyGroup`s or `Rc<CopyGroup>`s; the kept ones are clones of them.
pub fn filter_tab_groups<G: Borrow<CopyGroup> + Clone>(
    tab_groups: &[G],
    tab_pool: &[Game],
    filters: &TabCardFilters,
) -> FilteredTabGroups<G> {
    fn by_card<G: Borrow<CopyGroup>, T>(
        groups: &[G],
        value_of: impl Fn(&CopyGroup) -> Option<T>,
    ) -> HashMap<String, T> {
        groups
            .iter()
            .map(Borrow::borrow)
            .filter_map(|group| Some((group.game.id.clone(), value_of(group)?)))
            .collect()
    }
    fn holds(picked: &[String], id: Option<&str>) -> bool {
        id.is_some_and(|id| picked.iter().any(|on| on == id))
    }

    // Filters > Size: by the card's size (lib/install_size.rs): its own copy's, else the first other copy's that is
    // known, as the search and genre filters keep a card when any copy matches. A game of unknown size has no band.
    // Several bands picked: a game in any of them.
    let size_of_group = by_card(tab_groups, |g| of_card(g, install_size_bytes));
    // Sort > Release Date: by the card's release date, its own copy's else another copy's, like Size.
    let release_of_group = by_card(tab_groups, |g| of_card(g, release_time));
    // Sort > Active Players: the card's players online now, its own copy's else another copy's (a card shown as its
    // Epic copy counts with its Steam copy's count), like Size.
    let players_of_group = by_card(tab_groups, |g| of_card(g, active_players_of));
    // Sort > Reviews: the card's review score (and that game's review count), its own copy's else another copy's, like
    // the Reviews filter below.
    let reviews_of_group = by_card(tab_groups, |g| {
        of_card(g, |copy| review_value_of(&copy.metadata))
    });
    // Filters > H.L.T.B.: by the card's HowLongToBeat time (lib/hltb.rs), its own copy's else another copy's, like
    // Size. Sort > H.L.T.B. sorts by the same time.
    let hltb_of_group = by_card(tab_groups, |g| of_card(g, hltb_hours));
    // Filters > Difficulty: by the card's level (playout_shared::difficulty): its own copy's pick, else another
    // copy's, like H.L.T.B.; without a pick, the level a Steam tag gives (Visual Novel, Casual, Free to Play,
    // Relaxing, Souls-like, Difficult; own copy first); else Medium, so every card is under exactly one level. A card
    // Steam tags Utilities (and nobody picked a level for) is N/A (Tools): under no level, so it only shows with none
    // picked. Sort > Difficulty sorts by the same level.
    let difficulty_of = |group: &CopyGroup| -> EffectiveDifficulty {
        of_card(group, picked_difficulty)
            .map(EffectiveDifficulty::from)
            .or_else(|| of_card(group, |copy| tag_difficulty(copy).map(|tag| tag.level)))
            .unwrap_or(EffectiveDifficulty::from(DEFAULT_DIFFICULTY))
    };
    let difficulty_of_group = by_card(tab_groups, |g| Some(difficulty_of(g)));

    // Filters > Genre / Tags: a game with any of the genres picked, and any of the tags picked (its Steam tags).
    let filtered =
        !filters.query.is_empty() || !filters.genres.is_empty() || !filters.tags.is_empty();
    let matching: Option<HashSet<String>> = filtered.then(|| {
        let input = LibraryFilterInput {
            tab: LIBRARY_ALL_TAB.to_string(),
            folded: None,
            query: filters.query.clone(),
            genres: filters.genres.clone(),
            tags: Some(filters.tags.clone()),
            stores: None,
        };
        filter_library(tab_pool, &input)
            .into_iter()
            .map(|g| g.id)
            .collect()
    });
    // Filters > Custom: a card any copy of which is in any of the user's filters picked.
    let in_custom = custom_game_ids(&filters.custom_filters, &filters.custom);
    let matches_players = |copy: &Game, id: &String| -> bool {
        // L.A.N. Party and Split-screen: the core's list of the games PeerParty is offered for (the same games).
        if is_peer_party_choice(id) {
            filters
                .lan_party
                .as_ref()
                .is_some_and(|offered| offered.contains(&copy.id))
        } else {
            matches_local_multiplayer(copy, id)
        }
    };
    let keeps = |g: &CopyGroup| -> bool {
        let id = &g.game.id;
        matching
            .as_ref()
            .is_none_or(|ids| g.copies.iter().any(|c| ids.contains(&c.id)))
            && in_custom
                .as_ref()
                .is_none_or(|ids| all_copies(g).any(|c| ids.contains(&c.id)))
            // A game page's developer / publisher buttons: a card any copy of which names one of them
            // (case-insensitive).
            && matches_creators(
                &all_copies(g).collect::<Vec<&Game>>(),
                &filters.developers,
                &filters.publishers,
            )
            && (!filters.favorites || g.game.favorite)
            // Filters > Local Multiplayer: any of its choices (player counts, all local multiplayer).
            && (filters.players.is_empty()
                || all_copies(g)
                    .any(|copy| filters.players.iter().any(|id| matches_players(copy, id))))
            // Filters > Online Multiplayer: any of its choices (Steam tags).
            && (filters.online.is_empty()
                || all_copies(g).any(|copy| {
                    filters
                        .online
                        .iter()
                        .any(|id| matches_online_multiplayer(copy, id))
                }))
            && (!filters.recomp || has_recomp(g))
            // Filters > Release: a card with a copy released in any of the ranges picked (lib/release_eras.rs), as
            // Genre and PC keep a card when any copy matches, so every range the menu lists (from every copy) shows a
            // game. A game whose year is unknown has no range.
            && (filters.eras.is_empty()
                || all_copies(g)
                    .any(|copy| holds(&filters.eras, release_era_of(release_year(copy)))))
            && (filters.sizes.is_empty()
                || holds(
                    &filters.sizes,
                    size_bucket_of(size_of_group.get(id).copied()),
                ))
            && (filters.hltb.is_empty()
                || holds(&filters.hltb, hltb_bucket_of(hltb_of_group.get(id).copied())))
            && (filters.difficulty.is_empty() || {
                let level = difficulty_of(g);
                !level.is_tools() && holds(&filters.difficulty, Some(level.as_str()))
            })
            // Filters > Reviews: by the card's review score as its game page shows it (lib/reviews.rs
            // review_score_of), its own copy's else another copy's, like H.L.T.B. A game without a score is in no band.
            && (filters.reviews.is_empty()
                || holds(
                    &filters.reviews,
                    review_band_of(of_card(g, |copy| review_score_of(&copy.metadata))),
                ))
            // Filters > Controls: a card any copy of which is played the way picked (lib/controls.rs).
            && (filters.controls.is_empty()
                || all_copies(g).any(|copy| {
                    controls_filter_ids(copy)
                        .iter()
                        .any(|id| filters.controls.contains(id))
                }))
    };
    FilteredTabGroups {
        kept: tab_groups
            .iter()
            .filter(|g| keeps((*g).borrow()))
            .cloned()
            .collect(),
        size_of_group,
        release_of_group,
        players_of_group,
        reviews_of_group,
        difficulty_of_group,
        hltb_of_group,
    }
}

/// What the Library's games come from: this PC's games, the paired hosts' and the Library settings.
#[derive(Clone, Copy, Debug)]
pub struct LibrarySources<'a> {
    pub games: &'a [Game],
    pub remote: Option<&'a RemoteLibrary>,
    pub platforms_by_id: &'a IndexMap<String, Platform>,
    pub show_uninstalled: bool,
    pub show_hidden: bool,
    pub show_host_games: bool,
    pub show_duplicates: bool,
}

/// Whether the Library, on a tab with these filters, shows the card of game `game_id` (that copy's card, or the card
/// standing for it): the grid's own filtering, Show hidden / uninstalled games and Filters > Hidden included. A search
/// in `filters` counts too.
pub fn tab_shows_game(
    game_id: &str,
    sources: &LibrarySources<'_>,
    filters: &TabCardFilters,
) -> bool {
    let visibility = Some(GameVisibility {
        show_uninstalled: sources.show_uninstalled,
        show_hidden: sources.show_hidden,
    });
    let pool = if filters.hidden {
        hidden_games(sources.games, visibility)
    } else {
        with_remote_games(
            &visible_games(sources.games, visibility),
            &host_games_shown(sources.games, sources.remote, sources.show_host_games),
        )
    };
    let kind_of = platform_kind_of(sources.platforms_by_id);
    let (platforms, stores) = (&filters.platforms, &filters.stores);
    let tab_pool = tab_pool_of(&pool, platforms, stores, &kind_of);
    if !tab_pool.iter().any(|g| g.id == game_id) {
        return false;
    }
    let every_copy = every_copy_of(&filters.query, platforms, stores);
    let groups = tab_groups_of(&tab_pool, every_copy, sources.show_duplicates);
    filter_tab_groups(&groups, &tab_pool, filters)
        .kept
        .iter()
        .any(|g| all_copies(g).any(|c| c.id == game_id))
}
