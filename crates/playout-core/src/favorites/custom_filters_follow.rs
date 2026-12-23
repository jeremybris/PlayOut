//! The user's own filters (settings.library.customFilters) keep the ids of their games (Game.id, as Favorites do). A
//! game's id can change while it stays the same game, and its filters follow it here, as its favourite does:
//!
//! - a card moved to another id (`movedTo` of a library change: a recompilation's own card absorbed into the original
//!   game's, a ROM converted to another file): the new id takes the old one's place;
//! - a manual game whose exe moved, or a ROM moved to another folder (a new card, the old one gone): matched by the
//!   key Favorites fall back to (favorites_file.rs fallback_key: source, platform and title, or a ROM's file name).
//!   That key is kept with the id (CustomFilter.gameKeys) while the game is in the library, so it is known after the
//!   old card is gone; the one game with that key takes the id's place (several such games: none, as Favorites do).
//!
//! Store games (Steam, Epic, GOG…) are matched by id alone. An id whose game is not in the library (and has no key
//! match) stays as it is: the game may come back.

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use playout_shared::types::{CustomFilter, Game};

use super::favorites_file::fallback_key;

/// Follow a chain of moves (a → b → c) to its end; at most 10 steps.
fn final_id<'a>(id: &'a str, moved_to: Option<&'a IndexMap<String, String>>) -> &'a str {
    let mut current = id;
    let Some(moved_to) = moved_to else {
        return current;
    };
    for _ in 0..10 {
        // An empty target is no move (JS: falsy).
        match moved_to.get(current) {
            Some(next) if !next.is_empty() => current = next,
            _ => break,
        }
    }
    current
}

/// The library's games by their fallback key, built the first time a key is looked up.
fn games_with_key<'a, 'g>(
    by_key: &'a mut Option<HashMap<String, Vec<&'g Game>>>,
    games: &'g [Game],
    key: &str,
) -> &'a [&'g Game] {
    let map = by_key.get_or_insert_with(|| {
        let mut map: HashMap<String, Vec<&'g Game>> = HashMap::new();
        for g in games {
            let Some(k) = fallback_key(g) else { continue };
            map.entry(k).or_default().push(g);
        }
        map
    });
    map.get(key).map(Vec::as_slice).unwrap_or(&[])
}

/// One filter's ids and keys as they are being rebuilt.
#[derive(Default)]
struct Rebuilt {
    ids: Vec<String>,
    next_keys: IndexMap<String, String>,
    seen: HashSet<String>,
}

impl Rebuilt {
    fn add(&mut self, id: &str, key: Option<&str>) {
        if !self.seen.insert(id.to_string()) {
            return;
        }
        self.ids.push(id.to_string());
        if let Some(key) = key.filter(|k| !k.is_empty()) {
            self.next_keys.insert(id.to_string(), key.to_string());
        }
    }
}

/// The filters with their games' ids brought up to date (moves, re-found manual games and ROMs) and each key kept for
/// the ids that have one; `None` when nothing changed. `games`: the library now.
pub fn follow_custom_filters(
    filters: &[CustomFilter],
    games: &[Game],
    moved_to: Option<&IndexMap<String, String>>,
) -> Option<Vec<CustomFilter>> {
    if filters.is_empty() {
        return None;
    }
    // Two games with one id: the last one (as `new Map(pairs)` keeps).
    let by_id: HashMap<&str, &Game> = games.iter().map(|g| (g.id.as_str(), g)).collect();
    let mut by_key: Option<HashMap<String, Vec<&Game>>> = None;
    let no_keys: IndexMap<String, String> = IndexMap::new();
    let mut changed = false;
    let out: Vec<CustomFilter> = filters
        .iter()
        .map(|filter| {
            let keys = filter.game_keys.as_ref().unwrap_or(&no_keys);
            let mut rebuilt = Rebuilt::default();
            for old in &filter.game_ids {
                let id = final_id(old, moved_to);
                if let Some(game) = by_id.get(id).copied() {
                    rebuilt.add(id, fallback_key(game).as_deref());
                    continue;
                }
                // Gone from the library: the one game now matching its key (not in this filter already) takes its
                // place.
                let key: Option<&str> = keys
                    .get(old.as_str())
                    .or_else(|| keys.get(id))
                    .map(String::as_str);
                let found: Option<&Game> = match key {
                    Some(k) if !k.is_empty() => {
                        let candidates = games_with_key(&mut by_key, games, k);
                        if candidates.len() == 1 {
                            Some(candidates[0])
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                match found {
                    Some(m) if !filter.game_ids.contains(&m.id) => rebuilt.add(&m.id, key),
                    _ => rebuilt.add(id, key),
                }
            }
            let same = rebuilt.ids == filter.game_ids && same_keys(keys, &rebuilt.next_keys);
            if same {
                return filter.clone();
            }
            changed = true;
            let mut next = filter.clone();
            next.game_ids = rebuilt.ids;
            next.game_keys = if rebuilt.next_keys.is_empty() {
                None
            } else {
                Some(rebuilt.next_keys)
            };
            next
        })
        .collect();
    if changed {
        Some(out)
    } else {
        None
    }
}

fn same_keys(a: &IndexMap<String, String>, b: &IndexMap<String, String>) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().all(|(k, v)| b.get(k) == Some(v))
}
