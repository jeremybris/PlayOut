//! Search selector for the overlay: title matches first (the foundation's ranked search_games), then games whose
//! platform name, genre, Steam tag, developer or publisher matches every word of the query, alphabetical. The port of
//! query.ts.

use std::collections::{HashMap, HashSet};

use playout_shared::genres::game_genres;
use playout_shared::types::{Game, Platform};
use unicode_normalization::UnicodeNormalization;

use crate::lib::format::intl::is_js_whitespace;
use crate::lib::library::{compare_by_title, search_games};

/// Lower case without accents.
fn normalize(text: &str) -> String {
    text.to_lowercase()
        .nfd()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect()
}

fn field_haystacks(game: &Game, platforms_by_id: &HashMap<&str, &Platform>) -> Vec<String> {
    let platform = platforms_by_id.get(game.platform_id.as_str()).copied();
    let metadata = &game.metadata;
    let genres = game_genres(game);
    let steam_tags = metadata.steam_tags.as_ref().map(|steam| &steam.tags);
    [
        platform.map(|p| p.name.as_str()),
        platform.and_then(|p| p.short_name.as_deref()),
        platform.and_then(|p| p.manufacturer.as_deref()),
        Some(game.platform_id.as_str()),
    ]
    .into_iter()
    .flatten()
    .chain(genres.iter().map(String::as_str))
    .chain(steam_tags.into_iter().flatten().map(String::as_str))
    .chain(metadata.developers.iter().flatten().map(String::as_str))
    .chain(metadata.publishers.iter().flatten().map(String::as_str))
    .filter(|value| !value.is_empty())
    .map(normalize)
    .collect()
}

/// The games the query finds: title matches (ranked), then field matches (alphabetical), each game once. An empty
/// query finds nothing.
pub fn search_library(games: &[Game], platforms: &[Platform], query: &str) -> Vec<Game> {
    let normalized = normalize(query);
    let words: Vec<&str> = normalized
        .split(is_js_whitespace)
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() {
        return Vec::new();
    }
    let by_title = search_games(games, query);
    let seen: HashSet<&str> = by_title.iter().map(|g| g.id.as_str()).collect();
    let platforms_by_id: HashMap<&str, &Platform> =
        platforms.iter().map(|p| (p.id.as_str(), p)).collect();
    let mut by_field: Vec<Game> = games
        .iter()
        .filter(|game| {
            if seen.contains(game.id.as_str()) {
                return false;
            }
            let haystacks = field_haystacks(game, &platforms_by_id);
            words
                .iter()
                .all(|w| haystacks.iter().any(|h| h.contains(w)))
        })
        .cloned()
        .collect();
    by_field.sort_by(compare_by_title);
    let mut found = by_title;
    found.append(&mut by_field);
    found
}
