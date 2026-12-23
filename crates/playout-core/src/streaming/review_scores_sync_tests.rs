use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::metadata_edit::MetadataEdit;
use playout_shared::types::{
    Game, GameMetadata, GameMetadataReviewScore, GameMetadataReviewScoreSource,
};
use serde_json::{json, Value};

use super::remote_library::{
    host_offer, local_matches, sanitize_host_game, HostGame, HostOfferOptions,
};
use super::review_scores_sync::{
    accepts_synced_igdb_score, igdb_score_exchange, igdb_score_of, offered_igdb_score,
    parse_synced_scores, IgdbScoreExchange, IgdbScoreFill, SyncedIgdbScore,
    MAX_REVIEW_SCORE_ENTRIES,
};
use super::streaming_service::offered_metadata;
use crate::game_database::files::iso_of_ms as iso;
use crate::scrapers::review_scores::{
    fill_synced_igdb_scores, rating_due, rating_lookup_key, ReviewScoresApplyOptions,
    ReviewScoresLibrary, SyncedIgdbEntry, SyncedIgdbFill, RATING_REFRESH_MS,
};

/// 2026-11-28T12:00:00.000Z.
const NOW: i64 = 1_795_867_200_000;
/// 2026-10-01T10:00:00.000Z.
const T1: i64 = 1_790_848_800_000;

/// A game with `partial`'s fields over the defaults.
fn game(id: &str, title: &str, partial: Value) -> Game {
    let (source, external_id) = id.split_once(':').unwrap_or((id, ""));
    let mut base = json!({
        "id": id,
        "source": source,
        "externalId": external_id,
        "platformId": if source == "rom" { "snes" } else { source },
        "title": title,
        "sortTitle": title.to_lowercase(),
        "installed": true,
        "launch": { "kind": "uri", "uri": "" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Some(base), Value::Object(partial)) = (base.as_object_mut(), partial) {
        base.extend(partial);
    }
    serde_json::from_value(base).expect("a game")
}

/// A game with this review score record.
fn scored(id: &str, title: &str, review_score: Value) -> Game {
    game(
        id,
        title,
        json!({ "metadata": { "reviewScore": review_score } }),
    )
}

fn igdb_at(score: i64, at: i64, igdb_id: i64) -> Value {
    json!({
        "source": "igdb",
        "score": score,
        "count": 40,
        "igdbId": igdb_id,
        "via": "title:x",
        "updatedAt": iso(at)
    })
}

fn igdb(score: i64) -> Value {
    igdb_at(score, T1, 77)
}

fn miss(title: &str) -> Value {
    json!({ "via": format!("title:{title}"), "missedAt": iso(T1) })
}

/// `user` with the user's own review score (the Edit sheet).
fn edited(score: i64) -> Value {
    json!({ "user": { "metadataEdits": { "reviewScore": { "score": score } } } })
}

fn synced(id: &str, score: i64, count: i64, igdb_id: i64, at: i64) -> SyncedIgdbScore {
    SyncedIgdbScore {
        id: id.to_string(),
        score: score as f64,
        count: Some(count),
        igdb_id: Some(igdb_id),
        at,
    }
}

fn fill(game_id: &str, entry: SyncedIgdbScore) -> IgdbScoreFill {
    IgdbScoreFill {
        game_id: game_id.to_string(),
        entry,
    }
}

/// What crosses the wire, checked as the client checks it (`shown`: the games as offered, cloud fields laid on).
fn offer_of_shown(games: &[Game], shown: &[Game]) -> Vec<HostGame> {
    let own: HashMap<String, Game> = games.iter().map(|g| (g.id.clone(), g.clone())).collect();
    let offer = host_offer(
        shown,
        HostOfferOptions {
            igdb_score: Some(Arc::new(move |g: &Game| {
                own.get(&g.id).and_then(offered_igdb_score)
            })),
            ..Default::default()
        },
    );
    let wire = serde_json::to_value(&offer).expect("the offer as JSON");
    wire.as_array()
        .into_iter()
        .flatten()
        .filter_map(sanitize_host_game)
        .collect()
}

fn offer_of(games: &[Game]) -> Vec<HostGame> {
    offer_of_shown(games, games)
}

// describe('acceptsSyncedIgdbScore')

#[test]
fn only_a_game_without_a_score_of_its_own_and_without_the_users() {
    assert!(accepts_synced_igdb_score(&game("gog:a", "A", json!({}))));
    assert!(accepts_synced_igdb_score(&scored("gog:b", "B", miss("B"))));
    assert!(!accepts_synced_igdb_score(&scored(
        "steam:c",
        "C",
        json!({ "source": "steam", "score": 90, "updatedAt": iso(T1) })
    )));
    assert!(!accepts_synced_igdb_score(&scored("gog:d", "D", igdb(70))));
    assert!(!accepts_synced_igdb_score(&game("gog:e", "E", edited(55))));
}

// describe('parseSyncedScores')

#[test]
fn reads_the_entries_their_times_on_this_pc_clock_and_drops_the_unreadable_ones() {
    let raw = json!([
        { "id": "steam:1", "score": 80, "count": 3, "igdbId": 5, "at": T1 + 60_000 },
        { "id": "steam:2", "score": 101, "at": T1 },
        { "id": "", "score": 50, "at": T1 },
        { "id": "steam:3", "score": 50.5, "at": T1 },
        { "id": "steam:4", "score": 60, "at": NOW + 10 * 24 * 3_600_000 },
        "junk"
    ]);
    assert_eq!(
        parse_synced_scores(&raw, NOW, 60_000),
        Some(vec![synced("steam:1", 80, 3, 5, T1)])
    );
    assert_eq!(parse_synced_scores(&json!({}), NOW, 0), None);
    let many: Vec<Value> = (0..MAX_REVIEW_SCORE_ENTRIES + 5)
        .map(|i| json!({ "id": format!("g:{i}"), "score": 1, "at": 1 }))
        .collect();
    assert_eq!(
        parse_synced_scores(&Value::Array(many), NOW, 0).map(|scores| scores.len()),
        Some(MAX_REVIEW_SCORE_ENTRIES)
    );
}

// describe('igdbScoreExchange')

#[test]
fn fills_this_pcs_copies_without_a_score_from_the_hosts_igdb_scores_and_sends_its_own_the_host_lacks(
) {
    let steam = |score: i64| json!({ "source": "steam", "score": score, "updatedAt": iso(T1) });
    let host_games = [
        // IGDB score on the host; none here (a miss): filled.
        scored("gog:1", "Gris", igdb(81)),
        // IGDB score on the host; this PC has a Steam score: kept.
        scored("steam:2", "Celeste", igdb(60)),
        // IGDB score on the host; the user set this PC's: kept.
        scored("gog:3", "Inside", igdb(70)),
        // A Steam score on the host: not this sync's.
        scored("gog:4", "Limbo", steam(90)),
        // No score on the host (a miss): this PC's IGDB score goes there.
        scored("gog:5", "Tunic", miss("Tunic")),
        // Only on the host.
        scored("gog:6", "Hades", igdb(93)),
    ];
    let local = [
        scored("gog:1", "Gris", miss("Gris")),
        scored("steam:2", "Celeste", steam(94)),
        game("gog:3", "Inside", edited(10)),
        game("gog:4", "Limbo", json!({})),
        scored("gog:5", "Tunic", igdb_at(85, T1 + 1000, 12)),
    ];
    let offer = offer_of(&host_games);
    let exchange = igdb_score_exchange(&offer, &local_matches(&local, &offer), 0);
    assert_eq!(
        exchange.fill,
        [fill("gog:1", synced("gog:1", 81, 40, 77, T1))]
    );
    assert_eq!(exchange.send, [synced("gog:5", 85, 40, 12, T1 + 1000)]);
}

#[test]
fn takes_nothing_from_a_host_game_that_is_not_surely_the_same_only_the_title_agrees() {
    let offer = offer_of(&[game(
        "gog:1",
        "Doom",
        json!({ "metadata": { "releaseDate": "1993", "reviewScore": igdb(80) } }),
    )]);
    let local = [game(
        "epic:1",
        "Doom",
        json!({ "metadata": { "releaseDate": "2016" } }),
    )];
    assert_eq!(
        igdb_score_exchange(&offer, &local_matches(&local, &offer), 0),
        IgdbScoreExchange::default()
    );
}

#[test]
fn a_users_edit_is_not_sent_as_igdbs_score_the_stored_igdb_answer_still_is() {
    let mut g = scored("gog:1", "X", igdb(66));
    assert_eq!(igdb_score_of(&g, "gog:1").map(|s| s.score), Some(66.0));
    g.metadata.review_score = Some(GameMetadataReviewScore {
        source: Some(GameMetadataReviewScoreSource::Steam),
        score: Some(50.0),
        ..Default::default()
    });
    assert_eq!(igdb_score_of(&g, "gog:1"), None);
}

// describe('fillSyncedIgdbScores')

/// A library that keeps the games it is given and what was applied to them.
struct FakeLibrary {
    games: Mutex<HashMap<String, Game>>,
    applied: Mutex<Vec<(String, ReviewScoresApplyOptions)>>,
}

impl ReviewScoresLibrary for FakeLibrary {
    fn games(&self) -> Vec<Game> {
        self.games.lock().values().cloned().collect()
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        self.games.lock().get(id).cloned()
    }

    fn apply_metadata(&self, id: &str, metadata: GameMetadata, options: ReviewScoresApplyOptions) {
        self.applied.lock().push((id.to_string(), options));
        if let Some(game) = self.games.lock().get_mut(id) {
            game.metadata.review_score = metadata.review_score;
        }
    }
}

#[test]
fn writes_the_other_pcs_score_keyed_for_this_pcs_copy_static_and_never_over_a_score_or_an_edit() {
    let empty = game("gog:1", "Gris", json!({}));
    let library = FakeLibrary {
        games: Mutex::new(
            [
                empty.clone(),
                scored("gog:2", "Tunic", igdb(50)),
                game("gog:3", "Inside", edited(10)),
            ]
            .into_iter()
            .map(|g| (g.id.clone(), g))
            .collect(),
        ),
        applied: Mutex::new(Vec::new()),
    };
    let fills: Vec<SyncedIgdbFill> = ["gog:1", "gog:2", "gog:3", "missing"]
        .into_iter()
        .map(|id| SyncedIgdbFill {
            game_id: id.to_string(),
            entry: SyncedIgdbEntry {
                score: 81.0,
                count: Some(4),
                igdb_id: Some(9),
                at: T1,
            },
        })
        .collect();
    assert_eq!(fill_synced_igdb_scores(&library, fills, NOW), ["gog:1"]);
    let applied = library.applied.lock().clone();
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].0, "gog:1");
    assert_eq!(applied[0].1.quiet, Some(true));
    let score_of = |id: &str| {
        library
            .get_game(id)
            .expect("the game")
            .metadata
            .review_score
    };
    assert_eq!(
        score_of("gog:1"),
        Some(GameMetadataReviewScore {
            source: Some(GameMetadataReviewScoreSource::Igdb),
            score: Some(81.0),
            count: Some(4),
            igdb_id: Some(9),
            via: Some(rating_lookup_key(&empty, true)),
            // When this PC took it, not when the other PC read it.
            updated_at: Some(iso(NOW)),
            ..Default::default()
        })
    );
    assert_eq!(score_of("gog:2").and_then(|r| r.score), Some(50.0));
    assert_eq!(score_of("gog:3"), None);
    // As static as one read here: not due by its age, nor while IGDB is off.
    let filled = library.get_game("gog:1").expect("the game");
    assert!(!rating_due(
        &filled,
        NOW + 3 * RATING_REFRESH_MS,
        true,
        None
    ));
    assert!(!rating_due(&filled, NOW, false, None));
    // A "Refresh all metadata" pressed here before (long served) does not read a score taken since, however old.
    assert!(!rating_due(
        &filled,
        NOW + 1000,
        true,
        NOW - 30 * 24 * 3_600_000
    ));
}

// describe("the host offer carries its own IGDB scores, never the metadata cloud's")

fn cloud(score: i64) -> MetadataEdit {
    serde_json::from_value(json!({ "reviewScore": { "source": "igdb", "score": score } }))
        .expect("a metadata edit")
}

#[test]
fn fills_from_the_host_record_not_from_a_cloud_review_score_laid_over_it() {
    // The host's own record is a miss; the metadata cloud shows 90 "IGDB" for the game.
    let raw_miss = scored("gog:1", "Gris", miss("Gris"));
    // The host's own record is IGDB's 70; the cloud shows 95 over it.
    let raw_scored = scored("gog:2", "Tunic", igdb(70));
    let shown = [
        offered_metadata(&raw_miss, Some(&cloud(90))),
        offered_metadata(&raw_scored, Some(&cloud(95))),
    ];
    let shown_score = |r: &Option<GameMetadataReviewScore>| r.as_ref().and_then(|r| r.score);
    assert_eq!(shown_score(&shown[0].metadata.review_score), Some(90.0));
    let offer = offer_of_shown(&[raw_miss, raw_scored], &shown);
    // The client's cards still show what the host shows.
    assert_eq!(shown_score(&offer[0].metadata.review_score), Some(90.0));
    assert!(offer[0].igdb_score.is_none());
    assert_eq!(
        serde_json::to_value(&offer[1].igdb_score).expect("JSON"),
        json!({ "score": 70, "count": 40, "igdbId": 77, "updatedAt": iso(T1) })
    );
    let local = [
        game("gog:1", "Gris", json!({})),
        game("gog:2", "Tunic", json!({})),
    ];
    let exchange = igdb_score_exchange(&offer, &local_matches(&local, &offer), 0);
    assert_eq!(
        exchange.fill,
        [fill("gog:2", synced("gog:2", 70, 40, 77, T1))]
    );
    assert_eq!(exchange.send, []);
}

#[test]
fn reads_a_sent_score_field_by_field() {
    let offered = |id: &str, title: &str, igdb_score: Value| {
        let offer = host_offer(&[game(id, title, json!({}))], HostOfferOptions::default());
        let mut wire = serde_json::to_value(&offer[0]).expect("the offer as JSON");
        wire["igdbScore"] = igdb_score;
        sanitize_host_game(&wire).expect("a usable offer")
    };
    let first = offered("gog:1", "A", json!({ "score": 101 }));
    assert!(first.igdb_score.is_none());
    let second = offered(
        "gog:2",
        "B",
        json!({ "score": 50, "count": -1, "igdbId": "x", "updatedAt": "no" }),
    );
    assert_eq!(
        serde_json::to_value(&second.igdb_score).expect("JSON"),
        json!({ "score": 50 })
    );
}
