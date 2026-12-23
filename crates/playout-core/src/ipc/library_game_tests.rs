// Port of src/main/ipc/library-game.test.ts.

use std::sync::Arc;

use async_trait::async_trait;
use playout_shared::api::PlayOutApi;
use playout_shared::types::{Game, GameDetails, GameUserPatch, LibrarySnapshot, RemoteLibrary};
use serde_json::json;

use crate::ipc::handlers::testing::{game, unfaked_services};
use crate::ipc::handlers::{create_handlers, ApiHandlers, AppServices, LibraryApi, StreamingApi};

const LOCAL_ID: &str = "steam:620";
const HOST_ID: &str = "remote:host-1:rom:psx:abc";

fn local() -> Game {
    game(json!({
        "id": LOCAL_ID,
        "title": "Portal 2",
        "metadata": {
            "description": "Shown description",
            "shortDescription": "Short",
            "steamScreenshots": {
                "items": [{ "thumbnail": "t", "full": "f" }],
                "updatedAt": "2026-11-01"
            },
            "links": { "store": "https://store.steampowered.com/app/620" },
            "scrapeMissed": { "at": "2026-11-01", "count": 1 }
        }
    }))
}

fn host_base() -> Game {
    game(json!({
        "id": HOST_ID,
        "title": "Host game",
        "metadata": { "description": "The host's text" }
    }))
}

struct FakeLibrary;

impl LibraryApi for FakeLibrary {
    fn snapshot(&self) -> LibrarySnapshot {
        LibrarySnapshot {
            games: vec![local()],
            platforms: Vec::new(),
            generated_at: "now".to_string(),
        }
    }

    fn get_game_view(&self, id: &str) -> Option<Game> {
        (id == LOCAL_ID).then(local)
    }

    // The user's own edit of the host's game laid over (main's viewRemote).
    fn view_remote(&self, game: &Game) -> Game {
        let mut shown = game.clone();
        shown.metadata.description = Some("Edited".to_string());
        shown
    }

    fn view(&self, game: &Game) -> Game {
        game.clone()
    }

    fn update_game(
        &self,
        _id: &str,
        _patch: GameUserPatch,
        _by_user: bool,
    ) -> anyhow::Result<Game> {
        Ok(local())
    }
}

struct FakeStreaming;

#[async_trait]
impl StreamingApi for FakeStreaming {
    async fn remote_game_base(&self, game_id: &str) -> anyhow::Result<Option<Game>> {
        Ok((game_id == HOST_ID).then(host_base))
    }

    async fn remote_library(&self) -> anyhow::Result<RemoteLibrary> {
        Ok(RemoteLibrary {
            games: vec![host_base()],
            updated_at: "x".to_string(),
            ..Default::default()
        })
    }
}

fn services() -> ApiHandlers {
    create_handlers(AppServices {
        library: Arc::new(FakeLibrary),
        streaming: Arc::new(FakeStreaming),
        ..unfaked_services()
    })
}

#[tokio::test]
async fn leave_out_the_game_pages_long_fields_links_stay_get_game_details_has_them() {
    let handlers = services();
    let stored = local();
    let snapshot = handlers.get_library().await.unwrap();
    assert_eq!(
        serde_json::to_value(&snapshot.games[0].metadata).unwrap(),
        json!({ "links": { "store": "https://store.steampowered.com/app/620" } })
    );
    let shown = handlers
        .get_game(LOCAL_ID)
        .await
        .unwrap()
        .expect("the game");
    assert_eq!(shown.metadata.description, None);
    let updated = handlers
        .update_game(
            LOCAL_ID,
            GameUserPatch {
                favorite: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.metadata.description, None);
    assert_eq!(
        handlers.get_game_details(LOCAL_ID).await.unwrap(),
        Some(GameDetails {
            description: Some("Shown description".to_string()),
            short_description: Some("Short".to_string()),
            steam_screenshots: stored.metadata.steam_screenshots.clone(),
        })
    );
    // The stored game itself is untouched (main's own users keep the full game).
    assert_eq!(
        stored.metadata.description.as_deref(),
        Some("Shown description")
    );
}

#[tokio::test]
async fn answer_a_paired_hosts_game_from_the_hosts_copy_with_this_pcs_edit_and_an_unknown_game_with_null(
) {
    let handlers = services();
    assert_eq!(
        handlers.get_game_details(HOST_ID).await.unwrap(),
        Some(GameDetails {
            description: Some("Edited".to_string()),
            ..Default::default()
        })
    );
    assert_eq!(
        handlers
            .get_game_details("remote:host-1:nope")
            .await
            .unwrap(),
        None
    );
    assert_eq!(handlers.get_game_details("steam:1").await.unwrap(), None);
    let remote = handlers.get_remote_library().await.unwrap();
    assert_eq!(remote.games[0].metadata.description, None);
}
