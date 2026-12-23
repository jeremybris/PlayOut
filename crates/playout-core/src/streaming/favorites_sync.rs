//! The favourites kept the same on paired PCs (Settings › Streaming › "Sync favourites with the host / clients"), game
//! by game: each PC stamps a game's favourite with the time the user last turned it on or off there (Game.favorite_at;
//! imports, scans and changes taken from another PC never stamp), and the newest change wins.
//!
//! The library goes host to client only, so the client does the matching: a host game is "the same" as this PC's games
//! that build_remote_library folds it into (remote_library.rs local_matches: exactly the Library's matches). Several
//! copies on either side (Steam and GOG) form one group whose favourite is "any copy is a favourite", changed when the
//! newest favourite copy was (when none is: the newest change of any copy). A client sends the groups whose favourite
//! differs from the host's offer (POST /v1/favorites, ids are the host's offered ids) with its clock; the host takes
//! each that is newer and answers with every favourite (or changed) game it offers; the client then takes, group by
//! group, the host's when it is newer. The host keeps what it took, so a change made on one client reaches the host
//! and then every other client.
//!
//! A game never changed since the sync came (no time) loses to any changed one; between two such copies a favourite
//! wins, so the favourites PCs already had are kept on both.

use std::collections::HashSet;

use indexmap::IndexMap;
use playout_shared::types::Game;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::remote_library::HostGame;
use crate::achievements::gog::js::js_date_parse;

/// One game's favourite, as sent between PCs: the host's offered id, and when it last changed (0 = never).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FavoriteEntry {
    pub id: String,
    pub favorite: bool,
    /// Milliseconds; on the clock of the PC that holds the entry (parse_favorite_entries corrects another PC's).
    pub at: i64,
}

impl FavoriteEntry {
    /// The entry without its id.
    pub fn state(&self) -> FavoriteState {
        FavoriteState {
            favorite: self.favorite,
            at: self.at,
        }
    }
}

/// `Pick<FavoriteEntry, 'favorite' | 'at'>`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FavoriteState {
    pub favorite: bool,
    pub at: i64,
}

/// Most entries taken or sent in one exchange.
pub const MAX_FAVORITE_ENTRIES: usize = 10_000;
/// Largest POST /v1/favorites body (the host's request cap).
pub const MAX_FAVORITES_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Times before this (`Date.UTC(2000, 0, 1)`) are "never changed": not clock-corrected.
const CHANGED_AFTER_MS: i64 = 946_684_800_000;
/// An entry dated further ahead than this (on this PC's clock) is dropped: a wrong clock must not win forever.
pub const MAX_FUTURE_MS: i64 = 24 * 60 * 60 * 1000;
/// Clock differences below this are the request's own timing, not the clocks: ignored, so the times of PCs whose
/// clocks agree go back and forth unchanged.
const MIN_SKEW_MS: f64 = 1000.0;

/// One copy of a game, for its favourite: what the TS read off any record with `favorite` and `favoriteAt`.
pub trait FavoriteCopy {
    fn favorite(&self) -> bool;
    fn favorite_at(&self) -> Option<&str>;
}

impl FavoriteCopy for Game {
    fn favorite(&self) -> bool {
        self.favorite
    }

    fn favorite_at(&self) -> Option<&str> {
        self.favorite_at.as_deref()
    }
}

impl FavoriteCopy for HostGame {
    fn favorite(&self) -> bool {
        self.favorite
    }

    fn favorite_at(&self) -> Option<&str> {
        self.favorite_at.as_deref()
    }
}

/// `{ favorite, favoriteAt }`.
impl FavoriteCopy for (bool, Option<String>) {
    fn favorite(&self) -> bool {
        self.0
    }

    fn favorite_at(&self) -> Option<&str> {
        self.1.as_deref()
    }
}

/// The entry schema (zod in the original): `None` for an invalid entry.
fn parse_entry(item: &Value) -> Option<(&str, bool, f64)> {
    let id = item.get("id")?.as_str()?;
    if !(1..=512).contains(&id.encode_utf16().count())
        || id
            .chars()
            .any(|c| matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'))
    {
        return None;
    }
    let favorite = item.get("favorite")?.as_bool()?;
    let at = item.get("at")?.as_f64()?;
    (at.is_finite() && at >= 0.0).then_some((id, favorite, at))
}

/// A game's favourite time in milliseconds (0: never changed, or unreadable).
pub fn favorite_at_ms(game: &impl FavoriteCopy) -> i64 {
    game.favorite_at()
        .and_then(js_date_parse)
        .map(|date| date.timestamp_millis())
        .filter(|t| *t >= CHANGED_AFTER_MS)
        .unwrap_or(0)
}

/// Another PC's entries, checked: None when `raw` is not a list (or too long); otherwise the entries that are valid,
/// the first of each id, on this PC's clock (`skew_ms` = that PC's clock minus this PC's, default 0), without those
/// dated more than a day ahead.
pub fn parse_favorite_entries(
    raw: &Value,
    now_ms: i64,
    skew_ms: impl Into<Option<f64>>,
) -> Option<Vec<FavoriteEntry>> {
    let raw = raw
        .as_array()
        .filter(|list| list.len() <= MAX_FAVORITE_ENTRIES)?;
    let skew = skew_ms
        .into()
        .filter(|skew| skew.is_finite() && skew.abs() >= MIN_SKEW_MS)
        .unwrap_or(0.0);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in raw {
        let Some((id, favorite, at)) = parse_entry(item) else {
            continue;
        };
        if !seen.insert(id) {
            continue;
        }
        let local = if at < CHANGED_AFTER_MS as f64 {
            0.0
        } else {
            // Math.round: halves go up.
            (at - skew + 0.5).floor()
        };
        if local > now_ms.saturating_add(MAX_FUTURE_MS) as f64 {
            continue;
        }
        out.push(FavoriteEntry {
            id: id.to_string(),
            favorite,
            at: local.max(0.0) as i64,
        });
    }
    Some(out)
}

/// Several copies of one game as one favourite: any copy is a favourite. Changed when the newest favourite copy was,
/// when one is (another copy turned off later must not date a favourite still kept), else when the newest copy
/// changed.
pub fn combined_favorite<C: FavoriteCopy>(copies: &[C]) -> FavoriteState {
    let states: Vec<FavoriteState> = copies
        .iter()
        .map(|c| FavoriteState {
            favorite: c.favorite(),
            at: favorite_at_ms(c),
        })
        .collect();
    combined_states(&states)
}

/// combined_favorite of states already in milliseconds (another PC's entries).
pub fn combined_states(states: &[FavoriteState]) -> FavoriteState {
    let newest = |only_favorites: bool| {
        states
            .iter()
            .filter(|s| s.favorite || !only_favorites)
            .map(|s| s.at)
            .fold(0, i64::max)
    };
    let favorite = states.iter().any(|s| s.favorite);
    FavoriteState {
        favorite,
        at: newest(favorite),
    }
}

/// Whose favourite wins (pick_favorite).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FavoritePick {
    Mine,
    Theirs,
    Same,
}

impl FavoritePick {
    pub fn as_str(self) -> &'static str {
        match self {
            FavoritePick::Mine => "mine",
            FavoritePick::Theirs => "theirs",
            FavoritePick::Same => "same",
        }
    }
}

/// Which favourite wins for one game: Same when both agree; else the newer change; a change beats a favourite never
/// changed; between two never changed, the favourite; an exact tie goes to the host (`theirs_is_host`).
pub fn pick_favorite(
    mine: &FavoriteState,
    theirs: &FavoriteState,
    theirs_is_host: bool,
) -> FavoritePick {
    if mine.favorite == theirs.favorite {
        return FavoritePick::Same;
    }
    let theirs_wins = if theirs.at != mine.at {
        theirs.at > mine.at
    } else if theirs.at == 0 {
        theirs.favorite
    } else {
        theirs_is_host
    };
    if theirs_wins {
        FavoritePick::Theirs
    } else {
        FavoritePick::Mine
    }
}

/// One game on both PCs: this PC's copies and the host's (offered) copies of it.
#[derive(Debug, Clone, Default)]
pub struct FavoriteGroup {
    pub local: Vec<Game>,
    pub host: Vec<HostGame>,
}

/// Union-find over copies, by number.
#[derive(Default)]
struct Links {
    parent: Vec<usize>,
}

impl Links {
    fn add(&mut self) -> usize {
        self.parent.push(self.parent.len());
        self.parent.len() - 1
    }

    fn find(&mut self, x: usize) -> usize {
        let mut root = x;
        while self.parent[root] != root {
            root = self.parent[root];
        }
        let mut node = x;
        while node != root {
            node = std::mem::replace(&mut self.parent[node], root);
        }
        root
    }

    fn link(&mut self, a: usize, b: usize) {
        let (a, b) = (self.find(a), self.find(b));
        self.parent[a] = b;
    }
}

/// The games a host and this PC both have, as groups (copies linked by a match on either side are one group), from
/// `matches` (remote_library.rs local_matches: the host's game id -> this PC's games).
pub fn favorite_groups(
    host_games: &[HostGame],
    matches: &IndexMap<String, Vec<Game>>,
) -> Vec<FavoriteGroup> {
    let mut links = Links::default();
    let mut by_host: IndexMap<&str, (usize, &HostGame)> = IndexMap::new();
    let mut by_local: IndexMap<&str, (usize, &Game)> = IndexMap::new();
    for h in host_games {
        let Some(locals) = matches.get(&h.id).filter(|locals| !locals.is_empty()) else {
            continue;
        };
        if by_host.contains_key(h.id.as_str()) {
            continue;
        }
        let host_node = links.add();
        by_host.insert(&h.id, (host_node, h));
        for l in locals {
            let local = by_local
                .entry(l.id.as_str())
                .or_insert_with(|| (links.add(), l));
            // The same game each time; the last one given is the one kept.
            local.1 = l;
            let local_node = local.0;
            links.link(host_node, local_node);
        }
    }
    let mut groups: IndexMap<usize, FavoriteGroup> = IndexMap::new();
    for (node, h) in by_host.into_values() {
        groups
            .entry(links.find(node))
            .or_default()
            .host
            .push(h.clone());
    }
    for (node, l) in by_local.into_values() {
        groups
            .entry(links.find(node))
            .or_default()
            .local
            .push(l.clone());
    }
    groups.into_values().collect()
}

/// What a client proposes to its host for one group whose favourite differs from the host's (offered) one: turned on,
/// on one host copy (a favourite is one copy: the first); turned off, on every host copy that is a favourite. The host
/// decides with the times (pick_favorite), so a proposal that is older does nothing.
pub fn proposals(group: &FavoriteGroup) -> Vec<FavoriteEntry> {
    let mine = combined_favorite(&group.local);
    let theirs = combined_favorite(&group.host);
    let Some(first) = group.host.first() else {
        return Vec::new();
    };
    if mine.favorite == theirs.favorite {
        return Vec::new();
    }
    // Not a favourite and never changed here: it cannot win anywhere (pick_favorite), so nothing to say.
    if !mine.favorite && mine.at == 0 {
        return Vec::new();
    }
    let entry = |h: &HostGame| FavoriteEntry {
        id: h.id.clone(),
        favorite: mine.favorite,
        at: mine.at,
    };
    if mine.favorite {
        return vec![entry(first)];
    }
    group
        .host
        .iter()
        .filter(|h| h.favorite)
        .map(entry)
        .collect()
}

/// A copy whose favourite is to change (copies_to_change).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FavoriteChange {
    pub id: String,
    pub favorite: bool,
}

/// How this PC's copies of a game take another PC's favourite: turned on, on one copy (the preferred copy, else an
/// installed one, else the first) unless one already is; turned off, on every copy that is one. Returns the copies to
/// change (their id and new favourite).
pub fn copies_to_change(local: &[Game], favorite: bool) -> Vec<FavoriteChange> {
    let change = |g: &Game| FavoriteChange {
        id: g.id.clone(),
        favorite,
    };
    if favorite {
        if local.iter().any(|g| g.favorite) {
            return Vec::new();
        }
        return local
            .iter()
            .find(|g| g.user.preferred_copy == Some(true))
            .or_else(|| local.iter().find(|g| g.installed))
            .or_else(|| local.first())
            .map(change)
            .into_iter()
            .collect();
    }
    local.iter().filter(|g| g.favorite).map(change).collect()
}
