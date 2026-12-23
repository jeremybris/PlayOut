// Port of src/main/ipc/live-players.test.ts.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use playout_shared::api::PlayOutApi;
use playout_shared::types::Game;
use serde_json::json;

use crate::ipc::handlers::testing::{game, unfaked_services, Calls};
use crate::ipc::handlers::{create_handlers, AppServices, LibraryApi, MetadataApi};

#[derive(Default)]
struct FakeMetadata {
    order: Calls,
    calls: Calls,
    done: Arc<AtomicBool>,
}

#[async_trait]
impl MetadataApi for FakeMetadata {
    async fn refresh_live(&self, game_id: &str) -> anyhow::Result<()> {
        self.calls.push("refreshLive");
        self.order.push(format!("refresh {game_id}"));
        Ok(())
    }

    async fn refresh_active_players(&self) -> anyhow::Result<()> {
        self.calls.push("refreshActivePlayers");
        tokio::task::yield_now().await;
        self.done.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn refresh_hltb_times(&self) -> anyhow::Result<()> {
        self.calls.push("refreshHltbTimes");
        tokio::task::yield_now().await;
        self.done.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn stop_hltb_times(&self) {
        self.calls.push("stopHltbTimes");
    }
}

struct FakeLibrary {
    order: Calls,
}

impl LibraryApi for FakeLibrary {
    // getGameView: the game as shown (metadata edits laid over; LibraryService.view).
    fn get_game_view(&self, id: &str) -> Option<Game> {
        self.order.push(format!("get {id}"));
        (id == "steam:620").then(|| game(json!({ "id": "steam:620", "source": "steam" })))
    }
}

#[tokio::test]
async fn reads_a_games_player_numbers_then_answers_with_the_game() {
    let order = Calls::default();
    let calls = Calls::default();
    let handlers = create_handlers(AppServices {
        metadata: Arc::new(FakeMetadata {
            order: order.clone(),
            calls: calls.clone(),
            ..Default::default()
        }),
        library: Arc::new(FakeLibrary {
            order: order.clone(),
        }),
        ..unfaked_services()
    });
    let answered = handlers
        .refresh_live_players("steam:620")
        .await
        .unwrap()
        .expect("the game");
    assert_eq!(answered.id, "steam:620");
    assert_eq!(order.all(), vec!["refresh steam:620", "get steam:620"]);
    assert_eq!(
        handlers.refresh_live_players("steam:1").await.unwrap(),
        None
    );
    // PORT-NOTE: the original also sent `42` and `null`: not values of `&str`.
    let long = "x".repeat(501);
    for bad in ["", long.as_str()] {
        assert!(handlers.refresh_live_players(bad).await.is_err());
    }
    assert_eq!(calls.of("refreshLive").len(), 2);
}

fn metadata_only() -> (Calls, Arc<AtomicBool>, crate::ipc::handlers::ApiHandlers) {
    let calls = Calls::default();
    let done = Arc::new(AtomicBool::new(false));
    let handlers = create_handlers(AppServices {
        metadata: Arc::new(FakeMetadata {
            calls: calls.clone(),
            done: done.clone(),
            ..Default::default()
        }),
        ..unfaked_services()
    });
    (calls, done, handlers)
}

#[tokio::test]
async fn runs_the_active_players_read_and_resolves_when_it_is_through() {
    let (calls, done, handlers) = metadata_only();
    handlers.refresh_active_players().await.unwrap();
    assert!(done.load(Ordering::SeqCst));
    assert_eq!(calls.all(), vec!["refreshActivePlayers"]);
}

#[tokio::test]
async fn runs_the_hltb_sort_lookups_and_resolves_when_they_are_through() {
    let (calls, done, handlers) = metadata_only();
    handlers.refresh_hltb_times().await.unwrap();
    assert!(done.load(Ordering::SeqCst));
    assert_eq!(calls.all(), vec!["refreshHltbTimes"]);
}

#[tokio::test]
async fn stops_the_hltb_sort_lookups() {
    let (calls, _done, handlers) = metadata_only();
    handlers.stop_hltb_times().await.unwrap();
    assert_eq!(calls.all(), vec!["stopHltbTimes"]);
}
