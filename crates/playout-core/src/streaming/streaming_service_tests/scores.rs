//! IGDB review scores and Steam achievements answers, exchanged with paired computers.

use playout_shared::types::GameMetadata;

use super::super::host_client::{
    ReviewScoresAnswer, SteamAchievementsAnswer, SteamAchievementsRequest,
};
use super::super::review_scores_sync::offered_igdb_score;
use super::super::streaming_service::StreamingServiceDepsSteamAchievements;
use super::support::*;
use crate::achievements::achievements_service::{SteamRead, SteamReadKind, SteamReads};
use crate::scrapers::review_scores::{
    fill_synced_igdb_scores, ReviewScoresApplyOptions, ReviewScoresLibrary, SyncedIgdbFill,
};

const T1: &str = "2026-10-10T10:00:00.000Z";

// --- IGDB review scores with paired computers --------------------------------------------------------------------------

fn igdb_score(score: i64) -> Value {
    json!({
        "source": "igdb",
        "score": score,
        "count": 30,
        "igdbId": 500 + score,
        "via": "title:x",
        "updatedAt": T1
    })
}

fn plain(id: &str, title: &str) -> Game {
    game(json!({ "id": id, "source": id.split(':').next(), "title": title }))
}

fn scored(id: &str, title: &str, review_score: Value) -> Game {
    game(json!({
        "id": id,
        "source": id.split(':').next(),
        "title": title,
        "metadata": { "reviewScore": review_score }
    }))
}

/// The user's own score.
fn edited(id: &str, title: &str, score: i64) -> Game {
    game(json!({
        "id": id,
        "source": id.split(':').next(),
        "title": title,
        "user": { "metadataEdits": { "reviewScore": { "score": score } } }
    }))
}

fn score_of(games: &Games, index: usize) -> Value {
    js(games.at(index).metadata.review_score)
}

struct ScoredGames(Games);

impl ReviewScoresLibrary for ScoredGames {
    fn games(&self) -> Vec<Game> {
        self.0.list()
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        self.0.get(id)
    }

    fn apply_metadata(&self, id: &str, metadata: GameMetadata, _options: ReviewScoresApplyOptions) {
        self.0
            .edit(id, |g| {
                let mut merged = js(&g.metadata);
                let update = js(metadata).as_object().unwrap().clone();
                merged.as_object_mut().unwrap().extend(update);
                g.metadata = serde_json::from_value(merged).unwrap();
            })
            .unwrap();
    }
}

/// What the app does: fill_synced_igdb_scores over the test's games. Counts its calls.
fn filler(games: &Games) -> (Option<FillScoresFn>, Arc<AtomicUsize>) {
    let library = ScoredGames(games.clone());
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let fill: FillScoresFn = Arc::new(move |fills: Vec<SyncedIgdbFill>| {
        counted.fetch_add(1, Ordering::SeqCst);
        fill_synced_igdb_scores(&library, fills, now_ms())
    });
    (Some(fill), calls)
}

#[test]
fn as_client_takes_the_host_s_igdb_scores_it_has_none_for_and_gives_the_host_the_ones_the_host_lacks_once(
) {
    run(async {
        let mine = Games::from(vec![
            scored(
                "gog:1",
                "Gris",
                json!({ "via": "title:Gris", "missedAt": T1 }),
            ),
            edited("gog:2", "Inside", 12),
            scored("gog:3", "Tunic", igdb_score(85)),
            scored(
                "steam:4",
                "Celeste",
                json!({ "source": "steam", "score": 94, "updatedAt": T1 }),
            ),
        ]);
        // The offer as a host sends it: each game's own IGDB score beside its metadata.
        let offer = [
            scored("gog:1", "Gris", igdb_score(81)),
            scored("gog:2", "Inside", igdb_score(70)),
            plain("gog:3", "Tunic"),
            scored("steam:4", "Celeste", igdb_score(60)),
        ]
        .iter()
        .map(|g| {
            let mut offered = js(g);
            if let Some(score) = offered_igdb_score(g) {
                offered["igdbScore"] = js(score);
            }
            offered
        })
        .collect();
        let sent = Calls::<Vec<Value>>::default();
        let (fill_review_scores, _) = filler(&mine);
        let s = setup(Options {
            secrets: Some(paired(&temp_dir()).await),
            games: mine.clone(),
            fill_review_scores,
            io: to_host(Conn {
                library: library_of(offer),
                review_scores: answers(with!([sent] move |(scores, _): (Vec<Value>, i64)| {
                    sent.push(scores);
                    Ok(Some(ReviewScoresAnswer {
                        taken: json!(1),
                        now: Some(json!(now_ms())),
                    }))
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await;
        s.refreshed().await;
        until(|| !sent.is_empty()).await;
        // Filled: the miss. Never over the user's own score, nor over this PC's Steam score.
        assert_has(
            score_of(&mine, 0),
            json!({ "source": "igdb", "score": 81, "igdbId": 581 }),
        );
        assert_eq!(score_of(&mine, 1), Value::Null);
        assert_has(
            score_of(&mine, 3),
            json!({ "source": "steam", "score": 94 }),
        );
        // Sent: this PC's IGDB score of the game the host has none for.
        assert_has(
            sent.at(0),
            json!([{ "id": "gog:3", "score": 85, "igdbId": 585, "at": ms(T1) }]),
        );
        // The next refresh sends nothing new.
        s.service.refresh_remote_library().await;
        later(50).await;
        assert_eq!(sent.len(), 1);
    });
}

#[test]
fn as_host_offers_each_game_s_own_igdb_score_never_the_metadata_cloud_s_laid_over_it() {
    run(async {
        let games = vec![
            scored("gog:1", "A", json!({ "via": "title:A", "missedAt": T1 })),
            scored("gog:2", "B", igdb_score(40)),
        ];
        let cloud = json!({ "reviewScore": { "source": "igdb", "score": 90 } });
        let (_s, handlers) = host_pc(Options {
            games: games.into(),
            library: LibraryParts {
                cloud_fields: Some(Arc::new(move |g| {
                    (g.id == "gog:1").then(|| serde_json::from_value(cloud.clone()).unwrap())
                })),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        let offer = handlers.library(&ctx_of("client-1")).await.unwrap();
        let of = |id: &str| offer.iter().find(|g| g["id"] == id).unwrap();
        // The client's card shows the cloud's score, but no client copy takes it as IGDB's.
        assert_has(
            &of("gog:1")["metadata"],
            json!({ "reviewScore": { "score": 90 } }),
        );
        assert_lacks(of("gog:1"), "igdbScore");
        assert_same(
            &of("gog:2")["igdbScore"],
            json!({ "score": 40, "count": 30, "igdbId": 540, "updatedAt": T1 }),
        );
    });
}

#[test]
fn as_host_fills_only_the_offered_games_without_a_score_never_a_score_or_the_user_s_edit() {
    run(async {
        let games = Games::from(vec![
            plain("gog:1", "A"),
            scored("gog:2", "B", igdb_score(40)),
            edited("gog:3", "C", 1),
            game(json!({ "id": "gog:4", "source": "gog", "title": "D", "hidden": true })),
        ]);
        let (fill_review_scores, _) = filler(&games);
        let (_s, handlers) = host_pc(Options {
            games: games.clone(),
            fill_review_scores,
            ..Default::default()
        })
        .await;
        let scores: Vec<Value> = ["gog:1", "gog:2", "gog:3", "gog:4", "gog:404"]
            .iter()
            .map(|id| json!({ "id": id, "score": 77, "at": ms(T1) }))
            .collect();
        let body = json!({ "scores": scores, "now": now_ms() });
        assert_has(
            handlers.review_scores(&ctx_of("client-1"), &body).unwrap(),
            json!({ "taken": 1 }),
        );
        assert_has(
            score_of(&games, 0),
            json!({ "source": "igdb", "score": 77 }),
        );
        assert_has(score_of(&games, 1), json!({ "score": 40 }));
        assert_eq!(score_of(&games, 2), Value::Null);
        assert_eq!(score_of(&games, 3), Value::Null);
    });
}

#[test]
fn as_host_no_review_scores_with_a_pc_that_is_this_pc_s_own_host() {
    run(async {
        let games = Games::from(vec![plain("gog:1", "A")]);
        let (fill_review_scores, filled) = filler(&games);
        let (_s, handlers) = host_pc(Options {
            games,
            fill_review_scores,
            secrets: Some(paired_secrets(&temp_dir(), &[("client-1", "192.168.1.30")]).await),
            ..Default::default()
        })
        .await;
        let body = json!({
            "scores": [{ "id": "gog:1", "score": 50, "at": ms(T1) }],
            "now": now_ms()
        });
        let answer = handlers.review_scores(&ctx_of("client-1"), &body).unwrap();
        assert_eq!(js(answer), Value::Null);
        assert_eq!(filled.load(Ordering::SeqCst), 0);
    });
}

// --- Steam achievements answers with paired computers ------------------------------------------------------------------

const ME: &str = "76561197984228275";

fn counts(app_id: i64, at: i64) -> SteamRead {
    SteamRead {
        kind: SteamReadKind::Counts,
        unlocked: Some(1),
        total: Some(10),
        ..none(app_id, at)
    }
}

fn none(app_id: i64, at: i64) -> SteamRead {
    SteamRead {
        game_id: format!("steam:{app_id}"),
        app_id,
        at,
        kind: SteamReadKind::None,
        unlocked: None,
        total: None,
    }
}

/// What this PC took: the answers and the Steam account they came with.
type Taken = Calls<(Vec<SteamRead>, Option<String>)>;

/// This PC's side: the account `ME` and these answers.
fn fake_sync(own: Vec<SteamRead>) -> (Option<StreamingServiceDepsSteamAchievements>, Taken) {
    let taken = Taken::default();
    let deps = StreamingServiceDepsSteamAchievements {
        identity: Arc::new(|| Box::pin(async { Some(ME.to_string()) })),
        reads: Arc::new(move |since| {
            let up_to = own.iter().map(|r| r.at).fold(since, i64::max);
            let reads = own.iter().filter(|r| r.at > since).cloned().collect();
            Box::pin(async move { SteamReads { reads, up_to } })
        }),
        take: Arc::new(with!([taken] move |reads: Vec<SteamRead>, steam_id| {
            let count = reads.len();
            taken.push((reads, steam_id));
            Box::pin(async move { count })
        })),
    };
    (Some(deps), taken)
}

/// The games of these answers.
fn games_of(reads: &[Value]) -> Vec<String> {
    sorted(
        reads
            .iter()
            .map(|r| r["gameId"].as_str().unwrap().to_string()),
    )
}

fn is_portal_of(taken: &(Vec<SteamRead>, Option<String>), steam_id: &str) -> bool {
    taken.0.len() == 1 && taken.0[0].game_id == "steam:440" && taken.1.as_deref() == Some(steam_id)
}

#[test]
fn as_client_sends_its_answers_and_takes_the_host_s_counts_only_once_the_accounts_match_then_only_newer_ones(
) {
    run(async {
        let t1 = ms(T1);
        let (steam_achievements, taken) = fake_sync(vec![counts(620, t1), none(2640, t1)]);
        let asked = Calls::<SteamAchievementsRequest>::default();
        let s = setup(Options {
            secrets: Some(paired(&temp_dir()).await),
            steam_achievements,
            io: to_host(Conn {
                library: library_of(Vec::new()),
                steam_achievements: answers(with!([asked] move |body: SteamAchievementsRequest| {
                    let reads = if body.since == 0 {
                        json!([js(counts(440, t1 + 5))])
                    } else {
                        json!([])
                    };
                    asked.push(body);
                    Ok(Some(SteamAchievementsAnswer {
                        reads,
                        up_to: json!(77),
                        steam_id64: json!(ME),
                        taken: json!(0),
                        now: Some(json!(now_ms())),
                    }))
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await;
        s.refreshed().await;
        until(|| asked.len() >= 2).await;
        // First: the accounts are not known to match yet, only "no achievements" goes; the same account found, at once
        // everything goes.
        let first = asked.at(0);
        assert_same(&first.reads, json!([js(none(2640, t1))]));
        assert_eq!(first.since, 0);
        assert_eq!(first.steam_id64.as_deref(), Some(ME));
        assert_eq!(games_of(&asked.at(1).reads), ["steam:2640", "steam:620"]);
        // The host's counts were taken as the same account's.
        assert!(taken.any(|t| is_portal_of(t, ME)));
        // Next time: nothing old is sent again, and the host is asked only for newer answers.
        s.service.refresh_remote_library().await;
        until(|| asked.len() >= 3).await;
        let third = asked.at(2);
        assert!(third.reads.is_empty());
        assert_eq!(third.since, 77);
    });
}

#[test]
fn as_host_takes_the_client_s_answers_and_gives_its_own_another_account_gets_only_no_achievements()
{
    run(async {
        let t1 = ms(T1);
        let (steam_achievements, taken) = fake_sync(vec![counts(620, t1), none(2640, t1)]);
        let (_s, handlers) = host_pc(Options {
            steam_achievements,
            ..Default::default()
        })
        .await;
        let ask = |steam_id: &'static str| {
            let handlers = handlers.clone();
            async move {
                let body = json!({
                    "reads": [js(counts(440, t1))],
                    "since": 0,
                    "steamId64": steam_id,
                    "now": now_ms()
                });
                js(handlers
                    .steam_achievements(&ctx_of("client-1"), &body)
                    .await
                    .unwrap())
            }
        };
        let same = ask(ME).await;
        assert_has(&same, json!({ "steamId64": ME, "taken": 1 }));
        assert!(is_portal_of(&taken.last().unwrap(), ME));
        assert_eq!(same["reads"].as_array().unwrap().len(), 2);
        assert_eq!(same["upTo"], t1);
        const OTHER: &str = "76561190000000001";
        let other = ask(OTHER).await;
        assert_eq!(taken.last().unwrap().1.as_deref(), Some(OTHER));
        assert_same(&other["reads"], json!([js(none(2640, t1))]));
    });
}

#[test]
fn as_host_no_steam_achievements_with_a_pc_that_is_this_pc_s_own_host() {
    run(async {
        let (steam_achievements, taken) = fake_sync(Vec::new());
        let (_s, handlers) = host_pc(Options {
            steam_achievements,
            secrets: Some(paired_secrets(&temp_dir(), &[("client-1", "192.168.1.30")]).await),
            ..Default::default()
        })
        .await;
        let body = json!({ "reads": [js(none(1, ms(T1)))], "now": now_ms() });
        let answer = handlers
            .steam_achievements(&ctx_of("client-1"), &body)
            .await
            .unwrap();
        assert_eq!(js(answer), Value::Null);
        assert!(taken.is_empty());
    });
}
