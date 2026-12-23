use indexmap::IndexMap;
use playout_shared::recomp_play::{playable_here, stale_stand_ins};
use playout_shared::types::{Game, Platform, Settings};
use std::cmp::Ordering;
use unicode_normalization::UnicodeNormalization;

use super::format::intl::{date_parse, is_js_whitespace, js_trim};
pub use super::platforms::locale_compare;
use super::platforms::{sort_platforms, synthetic_platform};

// Pure library selectors. They never touch stores or the API so screens and tests can call them with any games; the
// store in state/library.rs holds the data they operate on.

/// The user-facing title: the user's override when set, else the scanned/scraped title.
pub fn display_title(game: &Game) -> String {
    match game.user.title_override.as_deref().map(js_trim) {
        Some(title) if !title.is_empty() => title.to_string(),
        _ => game.title.clone(),
    }
}

/// The settings visible_games and hidden_games read (the Library selects just these, not every settings change).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GameVisibility {
    pub show_uninstalled: bool,
    pub show_hidden: bool,
}

/// What no settings (not loaded yet) mean.
impl Default for GameVisibility {
    fn default() -> Self {
        GameVisibility {
            show_uninstalled: true,
            show_hidden: false,
        }
    }
}

impl From<&Settings> for GameVisibility {
    fn from(settings: &Settings) -> Self {
        GameVisibility {
            show_uninstalled: settings.library.show_uninstalled,
            show_hidden: settings.library.show_hidden,
        }
    }
}

/// Games the UI should show: installed, plus the uninstalled ones (owned store games, games a rescan no longer found)
/// while `library.show_uninstalled` (default true), and hidden ones only with show_hidden. The rule is `installed ||
/// (show_uninstalled && (owned || previously installed))`; every remaining uninstalled record is one of those two
/// (ARCHITECTURE.md §3), so the test stays `(installed || show_uninstalled) && (!hidden || show_hidden)`.
///
/// `settings`: `Option<&Settings>`, or just the two values (`Option<GameVisibility>`).
pub fn visible_games(games: &[Game], settings: Option<impl Into<GameVisibility>>) -> Vec<Game> {
    let GameVisibility {
        show_uninstalled,
        show_hidden,
    } = settings.map(Into::into).unwrap_or_default();
    // An old record standing in through its recompilation beside a copy on this PC shows once (stale_stand_ins).
    let stale = stale_stand_ins(games);
    games
        .iter()
        .filter(|g| {
            !stale.contains(&g.id)
                && (playable_here(g) || show_uninstalled)
                && (!g.hidden || show_hidden)
        })
        .cloned()
        .collect()
}

/// The list behind Filters > Hidden: every hidden game, whatever show_hidden says.
pub fn hidden_games(games: &[Game], settings: Option<impl Into<GameVisibility>>) -> Vec<Game> {
    let visibility: GameVisibility = settings.map(Into::into).unwrap_or_default();
    let stale = stale_stand_ins(games);
    games
        .iter()
        .filter(|g| {
            !stale.contains(&g.id) && g.hidden && (playable_here(g) || visibility.show_uninstalled)
        })
        .cloned()
        .collect()
}

fn time(iso: Option<&str>) -> i64 {
    iso.and_then(date_parse)
        .map_or(0, |at| at.timestamp_millis())
}

/// Sort key for titles: sort_title (lowercase, 'The ' stripped) falling back to the display title.
pub fn sort_key(game: &Game) -> String {
    if game.sort_title.is_empty() {
        display_title(game).to_lowercase()
    } else {
        game.sort_title.to_lowercase()
    }
}

/// Alphabetical comparator by sort_title, ties broken by id for stability.
pub fn compare_by_title(a: &Game, b: &Game) -> Ordering {
    locale_compare(&sort_key(a), &sort_key(b)).then_with(|| locale_compare(&a.id, &b.id))
}

/// Most recently played first (last_played desc), never-played games after them by added_at desc; at most `count`
/// (every game for a negative one).
pub fn recent_games(games: &[Game], count: i64) -> Vec<Game> {
    let mut sorted: Vec<(i64, i64, &Game)> = games
        .iter()
        .map(|g| (time(g.last_played.as_deref()), time(Some(&g.added_at)), g))
        .collect();
    sorted.sort_by(|(played_a, added_a, a), (played_b, added_b, b)| {
        played_b
            .cmp(played_a)
            .then_with(|| added_b.cmp(added_a))
            .then_with(|| compare_by_title(a, b))
    });
    sorted
        .into_iter()
        .take(usize::try_from(count).unwrap_or(usize::MAX))
        .map(|(_, _, game)| game.clone())
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlatformGroup {
    pub platform: Platform,
    pub games: Vec<Game>,
}

/// Group games by platform in row order (platform sort_order); only platforms that have games are returned and each
/// group is alphabetical by sort_title. Games whose platform_id has no row get a synthetic platform.
pub fn games_by_platform(games: &[Game], platforms: &[Platform]) -> Vec<PlatformGroup> {
    let mut by_platform: IndexMap<&str, Vec<&Game>> = IndexMap::new();
    for game in games {
        by_platform
            .entry(game.platform_id.as_str())
            .or_default()
            .push(game);
    }
    let group = |platform: Platform, mut list: Vec<&Game>| -> PlatformGroup {
        list.sort_by(|a, b| compare_by_title(a, b));
        PlatformGroup {
            platform,
            games: list.into_iter().cloned().collect(),
        }
    };
    let mut groups: Vec<PlatformGroup> = Vec::new();
    for platform in sort_platforms(platforms) {
        if let Some(list) = by_platform.shift_remove(platform.id.as_str()) {
            groups.push(group(platform, list));
        }
    }
    let mut leftovers: Vec<(&str, Vec<&Game>)> = by_platform.into_iter().collect();
    leftovers.sort_by(|(a, _), (b, _)| locale_compare(a, b));
    for (id, list) in leftovers {
        groups.push(group(synthetic_platform(id), list));
    }
    groups
}

/// Lower case without accents.
fn normalize(text: &str) -> String {
    text.to_lowercase()
        .nfd()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect()
}

/// Case- and accent-insensitive search over the display title, original title and sort_title. Every word of the query
/// must match; results are ranked by prefix matches first, then alphabetically. Empty query -> [].
pub fn search_games(games: &[Game], query: &str) -> Vec<Game> {
    let query = normalize(query);
    let words: Vec<&str> = query
        .split(is_js_whitespace)
        .filter(|word| !word.is_empty())
        .collect();
    let Some(first) = words.first() else {
        return Vec::new();
    };
    let mut ranked: Vec<(u8, &Game)> = Vec::new();
    for game in games {
        let haystacks: Vec<String> = [
            display_title(game).as_str(),
            game.title.as_str(),
            game.sort_title.as_str(),
        ]
        .into_iter()
        .filter(|text| !text.is_empty())
        .map(normalize)
        .collect();
        if !words
            .iter()
            .all(|w| haystacks.iter().any(|h| h.contains(w)))
        {
            continue;
        }
        let rank = if haystacks.iter().any(|h| h.starts_with(first)) {
            0
        } else if haystacks.iter().any(|h| {
            h.split(is_js_whitespace)
                .any(|token| token.starts_with(first))
        }) {
            1
        } else {
            2
        };
        ranked.push((rank, game));
    }
    ranked.sort_by(|(rank_a, a), (rank_b, b)| {
        rank_a.cmp(rank_b).then_with(|| compare_by_title(a, b))
    });
    ranked.into_iter().map(|(_, game)| game.clone()).collect()
}

/// Favourites first, then alphabetical: handy for a "Favourites" row.
pub fn favorite_games(games: &[Game]) -> Vec<Game> {
    let mut favorites: Vec<Game> = games.iter().filter(|g| g.favorite).cloned().collect();
    favorites.sort_by(compare_by_title);
    favorites
}
