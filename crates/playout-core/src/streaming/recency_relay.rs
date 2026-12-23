// When a store game the host does not offer was last played on a paired PC (part of the play time sync,
// playtime_sync.rs, and under its switch). Play sessions cross by the host's offered game id, so the play of a game
// the host has not installed (or does not have at all) had no way from one client to another: client B plays its GOG
// game, client A owns it (not installed) and the host has no copy. For those games only the date crosses, by the
// game's library id (`gog:1207658924`: a store game's id is its store and the store's own id, the same on every PC):
//  - a client sends, with POST /v1/playtime, `recent`: the last played of its store games the host's offer does not
//    match (never a hidden one), the most recent MAX_RECENCY_ENTRIES; and `want`: the ids of those games (played or
//    not), the only ones it is told about;
//  - the host keeps the latest date of each game with the PC it came from (this relay, userData/recency-relay.json)
//    and answers `recent`, for the games the caller named only: the dates the other PCs sent, and its own for the
//    store games it has a record of but does not offer. What a PC sends is its whole list: a date it sent before and
//    no longer lists (the game was hidden or removed there) leaves the table, as all of a PC's do when it is unpaired;
//  - the client raises the last played of its own records of those games. Nothing else: no play time, no play count,
//    and never a new card (a game only another client has stays unknown here).
// A date is a "latest wins" value, and "later" means later by more than RECENCY_TOLERANCE_MS: a date that went to
// another PC and comes back was put on two clocks on the way (each estimate off by the request's own timing), so it
// may return a little later than it left. Within the tolerance it is the same play, so sending a date again, or back,
// changes nothing. Dates are put on the receiver's clock and never land ahead of it (parse_recency).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::types::{Game, StoreSourceId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::playtime_sync::{
    date_parse_ms, effective_skew, is_plain_text, is_word_id, js_round, StateFile,
};
use crate::logger::Logger;
use crate::util::fs::read_json;

/// A store game's last play on some paired PC: `game` is its library id, `at` the time (ms).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct RecencyEntry {
    pub game: String,
    pub at: i64,
}

/// Most dates in one request or answer, and most the host keeps (the most recent ones).
pub const MAX_RECENCY_ENTRIES: usize = 500;
/// Most game ids a PC may ask about in one request (`want`).
pub const MAX_RECENCY_WANTED: usize = 10_000;
/// Two dates of a game no further apart than this are the same play: a date relayed through two clock corrections
/// comes back a little off, and must not count as a later play (it would go round between the PCs for ever).
pub const RECENCY_TOLERANCE_MS: i64 = 60_000;
/// A date further ahead than this (on this PC's clock) is dropped: a wrong clock, not a play.
const MAX_FUTURE_MS: i64 = 24 * 60 * 60 * 1000;

fn is_pc_id(id: &str) -> bool {
    is_word_id(id, 128)
}

/// Whether `id` is a store game's library id (the only games whose date is relayed): `<store>:<the store's own id>`,
/// of the stores whose games have the same library id on every PC.
pub fn is_store_game_id(id: &str) -> bool {
    id.split_once(':').is_some_and(|(store, own)| {
        store.parse::<StoreSourceId>().is_ok() && is_plain_text(own, 200)
    })
}

/// When `game` was last played (ms), 0 when never (or no valid date).
pub fn played_at(game: &Game) -> i64 {
    game.last_played
        .as_deref()
        .and_then(date_parse_ms)
        .filter(|at| *at > 0)
        .unwrap_or(0)
}

/// Whether the date `at` is a later play than the one `kept` (0: none kept): later by more than the tolerance.
pub fn is_later_play(at: i64, kept: i64) -> bool {
    if kept > 0 {
        at > kept.saturating_add(RECENCY_TOLERANCE_MS)
    } else {
        at > 0
    }
}

/// The game ids another PC asks about (`want`), checked: the store game ids among them. Empty when `raw` is not a
/// list, or one too long.
pub fn parse_wanted<'a>(raw: impl Into<Option<&'a Value>>) -> IndexSet<String> {
    match raw.into().and_then(Value::as_array) {
        Some(items) if items.len() <= MAX_RECENCY_WANTED => items
            .iter()
            .filter_map(Value::as_str)
            .filter(|id| is_store_game_id(id))
            .map(str::to_string)
            .collect(),
        _ => IndexSet::new(),
    }
}

/// The most recent `limit` (default MAX_RECENCY_ENTRIES) of `entries`, latest first (one per game: its latest).
pub fn latest_recency(
    entries: &[RecencyEntry],
    limit: impl Into<Option<usize>>,
) -> Vec<RecencyEntry> {
    let mut latest: IndexMap<&str, i64> = IndexMap::new();
    for e in entries {
        if e.at > latest.get(e.game.as_str()).copied().unwrap_or(0) {
            latest.insert(&e.game, e.at);
        }
    }
    let mut list: Vec<(&str, i64)> = latest.into_iter().collect();
    // Of the same time: by id, in JavaScript's string order (UTF-16 units).
    list.sort_by(|(a, a_at), (b, b_at)| {
        b_at.cmp(a_at)
            .then_with(|| a.encode_utf16().cmp(b.encode_utf16()))
    });
    list.truncate(limit.into().unwrap_or(MAX_RECENCY_ENTRIES));
    list.into_iter()
        .map(|(game, at)| RecencyEntry {
            game: game.to_string(),
            at,
        })
        .collect()
}

/// This PC's dates to send: the last played of its store games that `relayed` keeps (those the other PC cannot take
/// sessions of), never a hidden game's (the owner hid it here). The most recent MAX_RECENCY_ENTRIES.
pub fn own_recency(games: &[Game], relayed: impl Fn(&Game) -> bool) -> Vec<RecencyEntry> {
    let mut out: Vec<RecencyEntry> = Vec::new();
    for g in games {
        if g.hidden || !g.source.is_store() || !is_store_game_id(&g.id) || !relayed(g) {
            continue;
        }
        let at = played_at(g);
        if at != 0 {
            out.push(RecencyEntry {
                game: g.id.clone(),
                at,
            });
        }
    }
    latest_recency(&out, None)
}

/// Another PC's dates, checked: None when `raw` is not a list (or too long); otherwise the valid ones (a store game's
/// id, a time), the latest of each game, on this PC's clock (`skew_ms` = that PC's clock minus this PC's, 0 by
/// default). One more than a day ahead of `now_ms` is dropped; one less far ahead is taken as now, so another PC's
/// clock never outranks a play made here.
pub fn parse_recency<'a>(
    raw: impl Into<Option<&'a Value>>,
    now_ms: i64,
    skew_ms: impl Into<Option<f64>>,
) -> Option<Vec<RecencyEntry>> {
    let items = raw.into()?.as_array()?;
    if items.len() > MAX_RECENCY_ENTRIES {
        return None;
    }
    let skew = effective_skew(skew_ms.into());
    let mut out: Vec<RecencyEntry> = Vec::new();
    for item in items {
        let game = item.get("game").and_then(Value::as_str);
        let at = item.get("at").and_then(Value::as_f64);
        let (Some(game), Some(at)) = (game, at) else {
            continue;
        };
        if !is_store_game_id(game) || !at.is_finite() {
            continue;
        }
        let here = js_round(at - skew);
        if here <= 0.0 || here > (now_ms + MAX_FUTURE_MS) as f64 {
            continue;
        }
        out.push(RecencyEntry {
            game: game.to_string(),
            at: (here as i64).min(now_ms),
        });
    }
    Some(latest_recency(&out, None))
}

/// A game's date in the table, and the PC that sent it.
#[derive(Debug, Clone, Serialize)]
struct Kept {
    at: i64,
    from: String,
}

type Table = IndexMap<String, Kept>;

/// The file's shape.
#[derive(Serialize)]
struct SavedRelay<'a> {
    version: u32,
    games: &'a Table,
}

/// What [`create_recency_relay`] is made with.
#[derive(Debug, Clone)]
pub struct CreateRecencyRelayOptions {
    /// Where the table is kept; None: in memory only.
    pub file: Option<PathBuf>,
    pub log: Logger,
}

/// The host's table: the latest date of each game its clients sent, and who sent it. Cheap to clone: one table.
#[derive(Clone)]
pub struct RecencyRelay {
    table: Arc<Mutex<Table>>,
    saved: Option<Arc<StateFile>>,
}

/// The relay table, kept in `file` when given (written soon after each change), else in memory only.
pub fn create_recency_relay(deps: CreateRecencyRelayOptions) -> RecencyRelay {
    let table: Arc<Mutex<Table>> = Arc::default();
    let CreateRecencyRelayOptions { file, log } = deps;
    let saved = file.map(|file| {
        let kept = Arc::clone(&table);
        StateFile::new(
            file,
            move || {
                serde_json::to_string(&SavedRelay {
                    version: 1,
                    games: &kept.lock(),
                })
            },
            move |err| log.warn(format!("saving the last played relay: {err:#}")),
        )
    });
    RecencyRelay { table, saved }
}

/// Only the most recent MAX_RECENCY_ENTRIES are kept: the table never grows with every game ever played.
fn trim(table: &mut Table) {
    let over = table.len().saturating_sub(MAX_RECENCY_ENTRIES);
    if over == 0 {
        return;
    }
    let mut oldest: Vec<(i64, String)> = table.iter().map(|(g, v)| (v.at, g.clone())).collect();
    // Stable: of two games of one time, the one in the table longer goes first.
    oldest.sort_by_key(|(at, _)| *at);
    for (_, game) in oldest.into_iter().take(over) {
        table.shift_remove(&game);
    }
}

impl RecencyRelay {
    fn save(&self) {
        if let Some(saved) = &self.saved {
            saved.save();
        }
    }

    pub async fn load(&self) {
        let Some(file) = &self.saved else {
            return;
        };
        let saved: Option<Value> = read_json(file.path()).await;
        let raw = saved.as_ref().and_then(|saved| saved.get("games"));
        let Some(raw) = raw.and_then(Value::as_object) else {
            return;
        };
        let mut table = self.table.lock();
        for (game, value) in raw {
            if !is_store_game_id(game) {
                continue;
            }
            let at = value.get("at").and_then(Value::as_f64);
            let from = value.get("from").and_then(Value::as_str);
            let (Some(at), Some(from)) = (at, from) else {
                continue;
            };
            let at = at as i64;
            if at <= 0 || !is_pc_id(from) {
                continue;
            }
            // A date taken while this was loading stays when it is the later one.
            if at > table.get(game).map_or(0, |kept| kept.at) {
                let from = from.to_string();
                table.insert(game.clone(), Kept { at, from });
            }
        }
        trim(&mut table);
    }

    /// The dates a client sent (already checked, on this PC's clock), its whole list: each one a later play than the
    /// one kept (is_later_play) replaces it, and a date kept from this client that it no longer lists is dropped.
    /// Returns how many entries changed.
    pub fn take(&self, entries: &[RecencyEntry], from: &str) -> usize {
        if !is_pc_id(from) {
            return 0;
        }
        let mut changed = 0;
        {
            let mut table = self.table.lock();
            let mut listed: HashSet<&str> = HashSet::new();
            for e in entries {
                listed.insert(&e.game);
                if !is_later_play(e.at, table.get(&e.game).map_or(0, |kept| kept.at)) {
                    continue;
                }
                let from = from.to_string();
                table.insert(e.game.clone(), Kept { at: e.at, from });
                changed += 1;
            }
            // No longer on its list (hidden or removed there, or offered by this PC now): not this PC's to pass on.
            let before = table.len();
            table.retain(|game, kept| kept.from != from || listed.contains(game.as_str()));
            changed += before - table.len();
            if changed > 0 {
                trim(&mut table);
            }
        }
        if changed > 0 {
            self.save();
        }
        changed
    }

    /// The dates the other PCs sent of the games `wanted`: not those `client` sent itself.
    pub fn entries_for(&self, client: &str, wanted: &IndexSet<String>) -> Vec<RecencyEntry> {
        let entries: Vec<RecencyEntry> = self
            .table
            .lock()
            .iter()
            .filter(|(game, v)| v.from != client && wanted.contains(game.as_str()))
            .map(|(game, v)| RecencyEntry {
                game: game.clone(),
                at: v.at,
            })
            .collect();
        latest_recency(&entries, None)
    }

    /// Drop every date `client` sent (it is no longer paired). Returns how many.
    pub fn forget(&self, client: &str) -> usize {
        let dropped = {
            let mut table = self.table.lock();
            let before = table.len();
            table.retain(|_, kept| kept.from != client);
            before - table.len()
        };
        if dropped > 0 {
            self.save();
        }
        dropped
    }

    pub async fn flush(&self) {
        if let Some(saved) = &self.saved {
            saved.flush().await;
        }
    }
}
