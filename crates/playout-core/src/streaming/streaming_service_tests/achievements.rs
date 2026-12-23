//! A host game's achievements.

use playout_shared::types::AchievementsInfo;

use super::super::remote_library::offered_id;
use super::super::streaming_service::StreamingAchievements;
use super::support::*;

const CARD: &str = "remote:host-1:steam:620";

fn portal() -> Value {
    json!({
        "provider": "steam",
        "total": 2,
        "unlocked": 1,
        "list": [
            { "id": "A", "name": "First", "unlocked": true },
            { "id": "B", "name": "Second", "unlocked": false }
        ]
    })
}

/// This PC's achievements service: every game has Portal's list, with its id as the url.
#[derive(Default)]
struct FakeAchievements {
    asked: Calls<String>,
}

#[async_trait::async_trait]
impl StreamingAchievements for FakeAchievements {
    async fn get(&self, game_id: &str) -> Option<AchievementsInfo> {
        self.asked.push(game_id.to_string());
        let mut info = portal();
        if game_id != "steam:3" {
            info["url"] = json!(game_id);
        }
        Some(serde_json::from_value(info).unwrap())
    }
}

async fn host(
    games: Vec<Game>,
    achievements: Option<Arc<FakeAchievements>>,
    secrets: Option<Arc<dyn SecretsStore>>,
) -> (Setup, Arc<dyn HostHandlers>) {
    host_pc(Options {
        games: games.into(),
        achievements: achievements.map(|service| service as Arc<dyn StreamingAchievements>),
        secrets,
        ..Default::default()
    })
    .await
}

async fn list_of(handlers: &Arc<dyn HostHandlers>, id: &str) -> Option<Value> {
    handlers
        .achievements(&ctx_of("client-1"), id)
        .await
        .unwrap()
}

#[test]
fn as_host_offers_each_game_s_counts_and_answers_its_list_by_the_offered_id() {
    run(async {
        let manual = game(json!({
            "id": "manual:c:/users/someone/games/thing.exe",
            "source": "manual",
            "title": "Thing"
        }));
        let games = vec![
            game(json!({
                "id": "steam:620",
                "source": "steam",
                "title": "Portal 2",
                "metadata": {
                    "achievements": {
                        "unlocked": 1,
                        "total": 2,
                        "updatedAt": "2026-11-01T00:00:00.000Z"
                    }
                }
            })),
            game(json!({ "id": "steam:3", "source": "steam", "title": "Hidden", "hidden": true })),
            manual.clone(),
        ];
        let service = Arc::new(FakeAchievements::default());
        let (_s, handlers) = host(games, Some(service.clone()), None).await;
        let offer = handlers.library(&ctx_of("client-1")).await.unwrap();
        let entry = offer.iter().find(|g| g["id"] == "steam:620").unwrap();
        assert_eq!(entry["achievements"], json!({ "unlocked": 1, "total": 2 }));
        assert_lacks(&entry["metadata"], "achievements");
        assert_has(
            list_of(&handlers, "steam:620").await,
            json!({ "url": "steam:620" }),
        );
        // A game added by its .exe goes by its stand-in; this PC's service is asked by the real id.
        assert_has(
            list_of(&handlers, &offered_id(&manual)).await,
            json!({ "url": manual.id }),
        );
        // Not offered (hidden, unknown): none, and the service is not asked.
        assert_eq!(list_of(&handlers, "steam:3").await, None);
        assert_eq!(list_of(&handlers, "steam:404").await, None);
        assert_eq!(
            service.asked.list(),
            ["steam:620".to_string(), manual.id.clone()]
        );
    });
}

#[test]
fn as_host_none_for_a_pc_that_is_this_pc_s_own_host_or_without_an_achievements_service() {
    run(async {
        let games = || vec![steam("steam:620", "Portal 2")];
        let service = Arc::new(FakeAchievements::default());
        let secrets = paired_secrets(&temp_dir(), &[("client-1", "192.168.1.30")]).await;
        let (_mine, handlers) = host(games(), Some(service.clone()), Some(secrets)).await;
        assert_eq!(list_of(&handlers, "steam:620").await, None);
        assert!(service.asked.is_empty());
        let (_without, handlers) = host(games(), None, None).await;
        assert_eq!(list_of(&handlers, "steam:620").await, None);
    });
}

async fn client(
    host_game: Value,
    achievements: Answer<String, Option<Value>>,
    games: Vec<Game>,
) -> Setup {
    let s = setup(Options {
        secrets: Some(paired(&temp_dir()).await),
        games: games.into(),
        io: to_host(Conn {
            library: library_of(vec![host_game]),
            achievements,
            ..Default::default()
        }),
        ..Default::default()
    })
    .await;
    s.start().await;
    s
}

/// As the host offers it: the counts beside the metadata.
fn with_counts() -> Value {
    let mut offered = js(steam("steam:620", "Portal 2"));
    offered["achievements"] = json!({ "unlocked": 1, "total": 2 });
    offered
}

#[test]
fn as_client_a_host_only_game_shows_the_host_s_counts_and_gets_its_list_from_the_host() {
    run(async {
        let asked = Calls::<String>::default();
        let achievements = answers(with!([asked] move |id: String| {
            asked.push(id.clone());
            Ok((id == "steam:620").then(|| {
                let mut info = portal();
                info["list"].as_array_mut().unwrap().push(json!("junk"));
                info
            }))
        }));
        let s = client(with_counts(), achievements, Vec::new()).await;
        let lib = s.service.refresh_remote_library().await;
        assert_has(
            &lib.games[0],
            json!({
                "id": CARD,
                "metadata": { "achievements": { "unlocked": 1, "total": 2 } }
            }),
        );
        assert_same(s.service.achievements_for(CARD).await.unwrap(), portal());
        asked.assert_has("steam:620");
        // Only games shown here: not one the host does not offer, nor a game of this PC.
        for id in ["remote:host-1:steam:404", "steam:620"] {
            assert_eq!(s.service.achievements_for(id).await.unwrap(), None);
        }
        assert_eq!(asked.len(), 1);
    });
}

#[test]
fn as_client_the_host_s_counts_never_become_this_pc_s_own_copy_s() {
    run(async {
        let mine = vec![steam("steam:620", "Portal 2")];
        let s = client(with_counts(), answers(|_| Ok(Some(portal()))), mine).await;
        let lib = s.service.refresh_remote_library().await;
        assert!(lib.games.is_empty());
        assert_eq!(lib.also_on_host["steam:620"].len(), 1);
        assert_eq!(s.games.at(0).metadata.achievements, None);
    });
}

#[test]
fn as_client_an_older_host_no_endpoint_or_none_to_give_gives_none_an_unreachable_one_rejects() {
    run(async {
        let offered = || js(steam("steam:620", "Portal 2"));
        // An older host, then one with none to give.
        for achievements in [None, answers(|_| Ok(None))] {
            let s = client(offered(), achievements, Vec::new()).await;
            s.service.refresh_remote_library().await;
            assert_eq!(s.service.achievements_for(CARD).await.unwrap(), None);
        }

        let unreachable = answers(|_| Err(anyhow::anyhow!("ECONNRESET")));
        let failing = client(offered(), unreachable, Vec::new()).await;
        failing.service.refresh_remote_library().await;
        assert_fails(
            failing.service.achievements_for(CARD).await,
            "Living Room could not be reached",
        );
    });
}
