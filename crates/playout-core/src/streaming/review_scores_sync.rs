//! IGDB review scores, shared between a host and its paired clients: an IGDB score one PC read fills the same game on
//! the other PCs when they have none (none read yet, or IGDB found none for them), so the others need not ask IGDB,
//! and a PC whose IGDB login does not work still shows the scores. A score that is there (Steam's, IGDB's, or the
//! user's own from the game page's Edit sheet) is never replaced: each PC reads IGDB scores once, and again only on
//! Refresh (review_scores.rs), so a filled score is as static as one read there.
//!
//! The library goes host to client only, so the client does the matching (remote_library.rs local_matches, the games
//! the Library shows as one, and surely_same_game, like the other copies of the host's metadata): the host's offer
//! carries its own IGDB scores (HostGame.igdb_score: the host's record, not `metadata.review_score`, which shows the
//! metadata cloud's score when it has one, a value IGDB never gave; a client fills its copies from it), and the client
//! sends the scores of the matched games the host's offer has none for (POST /v1/review-scores, by the host's offered
//! ids), which the host fills the same way. A host-only game's card already shows the host's score; this PC reads no
//! score for it, so nothing goes back for it.

use indexmap::IndexMap;
use playout_shared::types::{js_num, Game, GameMetadataReviewScoreSource};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::remote_library::{surely_same_game, HostGame, OfferedIgdbScore};
use super::steam_achievements_sync::{local_time, optional_whole_number, shift_of, whole_number};
use crate::game_database::files::{date_parse_ms, iso_of_ms};
use crate::scrapers::review_scores::{SyncedIgdbEntry, SyncedIgdbFill};

pub use crate::scrapers::review_scores::accepts_synced_igdb_score;

/// One game's IGDB score as it travels: the host's offered id, and when it was read (ms, the holder's clock).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SyncedIgdbScore {
    pub id: String,
    #[serde(serialize_with = "js_num::serialize")]
    pub score: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub igdb_id: Option<i64>,
    pub at: i64,
}

/// The score without the id it travelled by, as `fill_synced_igdb_scores` takes it.
impl From<&SyncedIgdbScore> for SyncedIgdbEntry {
    fn from(score: &SyncedIgdbScore) -> Self {
        SyncedIgdbEntry {
            score: score.score,
            count: score.count,
            igdb_id: score.igdb_id,
            at: score.at,
        }
    }
}

/// A game of this PC and the score it takes (TS: the inline `{ gameId, entry }`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IgdbScoreFill {
    pub game_id: String,
    pub entry: SyncedIgdbScore,
}

impl From<&IgdbScoreFill> for SyncedIgdbFill {
    fn from(fill: &IgdbScoreFill) -> Self {
        SyncedIgdbFill {
            game_id: fill.game_id.clone(),
            entry: SyncedIgdbEntry::from(&fill.entry),
        }
    }
}

/// What [`igdb_score_exchange`] answers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IgdbScoreExchange {
    /// This PC's games that take the host's IGDB score.
    pub fill: Vec<IgdbScoreFill>,
    /// The scores to send the host, by its offered ids.
    pub send: Vec<SyncedIgdbScore>,
}

/// Most scores sent in one exchange.
pub const MAX_REVIEW_SCORE_ENTRIES: usize = 10_000;
/// Largest POST /v1/review-scores body (the host's request cap).
pub const MAX_REVIEW_SCORES_BODY_BYTES: usize = 1024 * 1024;

/// One entry, `None` when it is unreadable.
fn parse_score(item: &Value, now: i64, shift: i64) -> Option<SyncedIgdbScore> {
    let item = item.as_object()?;
    let id = item.get("id")?.as_str().filter(|id| {
        !id.is_empty()
            && id.encode_utf16().count() <= 512
            && !id.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}')
    })?;
    Some(SyncedIgdbScore {
        id: id.to_string(),
        score: whole_number(item.get("score")?, 0, 100)? as f64,
        count: optional_whole_number(item.get("count"), 0, 1_000_000_000)?,
        igdb_id: optional_whole_number(item.get("igdbId"), 1, 10_000_000_000)?,
        at: local_time(item.get("at"), now, shift)?,
    })
}

/// Another PC's IGDB scores from its message, their times on this PC's clock (`skew_ms`: their clock minus this PC's;
/// a time ahead of this PC's clock is now). Unreadable entries are left out; `None` when it is not a list.
pub fn parse_synced_scores(raw: &Value, now: i64, skew_ms: i64) -> Option<Vec<SyncedIgdbScore>> {
    let shift = shift_of(skew_ms);
    Some(
        raw.as_array()?
            .iter()
            .take(MAX_REVIEW_SCORE_ENTRIES)
            .filter_map(|item| parse_score(item, now, shift))
            .collect(),
    )
}

/// A game's own IGDB score as this PC's offer carries it (HostGame.igdb_score), or `None` when it has none.
pub fn offered_igdb_score(game: &Game) -> Option<OfferedIgdbScore> {
    let s = igdb_score_of(game, "-")?;
    Some(OfferedIgdbScore {
        score: s.score,
        count: s.count,
        igdb_id: s.igdb_id,
        updated_at: (s.at > 0).then(|| iso_of_ms(s.at)),
    })
}

/// A record's time (ms); 0 when it has none that reads.
fn time_of(iso: Option<&str>) -> i64 {
    iso.and_then(date_parse_ms)
        .filter(|at| *at > 0)
        .unwrap_or(0)
}

/// A game's IGDB score to send (by `id`), or `None` when its score is not IGDB's.
pub fn igdb_score_of(game: &Game, id: &str) -> Option<SyncedIgdbScore> {
    let r = game.metadata.review_score.as_ref()?;
    // A score the user typed over (the Edit sheet) is not IGDB's answer: the stored one still is.
    if r.source != Some(GameMetadataReviewScoreSource::Igdb) {
        return None;
    }
    let score = r
        .score
        .filter(|score| score.fract() == 0.0 && (0.0..=100.0).contains(score))?;
    Some(SyncedIgdbScore {
        id: id.to_string(),
        score,
        count: r.count.filter(|count| *count >= 0),
        igdb_id: r.igdb_id.filter(|igdb_id| *igdb_id > 0),
        at: time_of(r.updated_at.as_deref()),
    })
}

/// The client's side of the exchange with one host, from the host's offer (sanitized) and this PC's matches of it:
/// `fill`, this PC's games that take the host's IGDB score (times on this PC's clock: `skew_ms` is the host's clock
/// minus this PC's); `send`, the IGDB scores of this PC's copies of the host games that have none in the offer (the
/// newest copy's when several have one), by the host's ids.
pub fn igdb_score_exchange(
    offer: &[HostGame],
    matches: &IndexMap<String, Vec<Game>>,
    skew_ms: i64,
) -> IgdbScoreExchange {
    let mut fill: Vec<IgdbScoreFill> = Vec::new();
    let mut send: Vec<SyncedIgdbScore> = Vec::new();
    let shift = shift_of(skew_ms);
    for host in offer {
        let copies: Vec<&Game> = matches
            .get(&host.id)
            .into_iter()
            .flatten()
            .filter(|g| surely_same_game(g, host))
            .collect();
        if copies.is_empty() {
            continue;
        }
        // The host's own IGDB score (never the metadata cloud's, which `metadata.review_score` may show instead).
        if let Some(r) = &host.igdb_score {
            let at = time_of(r.updated_at.as_deref());
            let entry = SyncedIgdbScore {
                id: host.id.clone(),
                score: r.score,
                count: r.count,
                igdb_id: r.igdb_id.filter(|igdb_id| *igdb_id > 0),
                at: if at > 0 {
                    at.saturating_sub(shift).max(0)
                } else {
                    0
                },
            };
            fill.extend(
                copies
                    .iter()
                    .filter(|g| accepts_synced_igdb_score(g))
                    .map(|g| IgdbScoreFill {
                        game_id: g.id.clone(),
                        entry: entry.clone(),
                    }),
            );
            continue;
        }
        // A host showing a score (its Steam score, or the metadata cloud's) gets none from here.
        if host
            .metadata
            .review_score
            .as_ref()
            .is_some_and(|r| r.score.is_some())
        {
            continue;
        }
        let mut best: Option<SyncedIgdbScore> = None;
        for g in copies {
            if let Some(mine) = igdb_score_of(g, &host.id) {
                if best.as_ref().is_none_or(|best| mine.at > best.at) {
                    best = Some(mine);
                }
            }
        }
        if let Some(best) = best.filter(|_| send.len() < MAX_REVIEW_SCORE_ENTRIES) {
            send.push(best);
        }
    }
    IgdbScoreExchange { fill, send }
}
