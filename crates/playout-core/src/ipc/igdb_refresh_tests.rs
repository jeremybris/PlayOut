// Port of src/main/ipc/igdb-refresh.test.ts.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::DateTime;
use playout_shared::api::{PlayOutApi, RefreshMetadataOptions};
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    Game, IgdbCredentials, MetadataCandidate, ScrapersSettingsPatch, Settings, SettingsPatch,
};
use serde_json::json;

use crate::ipc::handlers::testing::{game, unfaked_services, Calls};
use crate::ipc::handlers::{
    create_handlers, stamp_igdb_change, ApiHandlers, AppServices, EnqueueRequest, LibraryApi,
    MetadataApi, RatingsApi,
};

const NOW_ISO: &str = "2026-11-28T12:00:00.000Z";

fn now() -> i64 {
    DateTime::parse_from_rfc3339(NOW_ISO)
        .expect("a date")
        .timestamp_millis()
}

fn current() -> Settings {
    let mut s = default_settings();
    s.scrapers.igdb = IgdbCredentials {
        client_id: "app-id".to_string(),
        client_secret: "old-secret".to_string(),
        changed_at: None,
    };
    s
}

fn igdb_patch(client_id: &str, client_secret: &str, changed_at: Option<&str>) -> SettingsPatch {
    SettingsPatch {
        scrapers: Some(ScrapersSettingsPatch {
            igdb: Some(IgdbCredentials {
                client_id: client_id.to_string(),
                client_secret: client_secret.to_string(),
                changed_at: changed_at.map(str::to_string),
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn igdb_of(patch: &SettingsPatch) -> IgdbCredentials {
    patch
        .scrapers
        .as_ref()
        .and_then(|scrapers| scrapers.igdb.clone())
        .expect("the igdb pair")
}

// PORT-NOTE: the typed patch carries the whole pair (client ID and secret), where the original's patches named one
// of them; the unchanged half is the saved one here.
#[test]
fn stamps_a_patch_that_changes_the_client_id_or_secret_with_the_time() {
    let mut patch = igdb_patch("app-id", "new-secret", None);
    stamp_igdb_change(&mut patch, &current(), now());
    assert_eq!(
        igdb_of(&patch),
        IgdbCredentials {
            client_id: "app-id".to_string(),
            client_secret: "new-secret".to_string(),
            changed_at: Some(NOW_ISO.to_string()),
        }
    );
}

#[test]
fn does_not_stamp_an_unchanged_pair_and_never_takes_a_stamp_the_renderer_sent() {
    let mut same = igdb_patch(" app-id ", "old-secret", None);
    stamp_igdb_change(&mut same, &current(), now());
    assert_eq!(igdb_of(&same).client_id, " app-id ");
    assert_eq!(igdb_of(&same).changed_at, None);

    let mut forged = igdb_patch("app-id", "old-secret", Some("2099-01-01T00:00:00.000Z"));
    stamp_igdb_change(&mut forged, &current(), now());
    assert_eq!(igdb_of(&forged).changed_at, None);

    let other = SettingsPatch {
        scrapers: Some(ScrapersSettingsPatch {
            auto_scrape: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut stamped = other.clone();
    stamp_igdb_change(&mut stamped, &current(), now());
    assert_eq!(stamped, other);
}

struct FakeRatings {
    calls: Calls,
}

impl RatingsApi for FakeRatings {
    fn refresh_igdb(&self, game_ids: Option<&[String]>) {
        self.calls.push(format!("refreshIgdb {game_ids:?}"));
    }

    fn refresh_missing(&self) {
        self.calls.push("refreshMissing");
    }
}

struct FakeMetadata {
    applied: Game,
}

#[async_trait]
impl MetadataApi for FakeMetadata {
    fn enqueue(&self, _game_ids: &[String], _options: EnqueueRequest) -> u32 {
        1
    }

    async fn apply(&self, _game_id: &str, _candidate: MetadataCandidate) -> anyhow::Result<Game> {
        Ok(self.applied.clone())
    }
}

struct FakeLibrary;

impl LibraryApi for FakeLibrary {
    fn games(&self) -> Vec<Game> {
        vec![game(json!({ "id": "g1" })), game(json!({ "id": "g2" }))]
    }

    fn view(&self, game: &Game) -> Game {
        game.clone()
    }
}

fn services() -> (Calls, ApiHandlers) {
    let ratings = Calls::default();
    let handlers = create_handlers(AppServices {
        ratings: Some(Arc::new(FakeRatings {
            calls: ratings.clone(),
        })),
        metadata: Arc::new(FakeMetadata {
            applied: game(json!({ "id": "g1" })),
        }),
        library: Arc::new(FakeLibrary),
        ..unfaked_services()
    });
    (ratings, handlers)
}

fn force() -> Option<RefreshMetadataOptions> {
    Some(RefreshMetadataOptions { force: Some(true) })
}

#[tokio::test]
async fn the_games_refresh_reads_that_games_igdb_score_again() {
    let (ratings, handlers) = services();
    handlers
        .refresh_metadata(Some(&["g1".to_string()]), force())
        .await
        .unwrap();
    assert_eq!(ratings.all(), vec!["refreshIgdb Some([\"g1\"])"]);
}

#[tokio::test]
async fn refresh_all_metadata_reads_every_igdb_score_again() {
    let (ratings, handlers) = services();
    handlers.refresh_metadata(None, force()).await.unwrap();
    assert_eq!(ratings.all(), vec!["refreshIgdb None"]);
}

#[tokio::test]
async fn refresh_missing_looks_up_again_the_games_without_a_review_score() {
    let (ratings, handlers) = services();
    handlers.refresh_metadata(None, None).await.unwrap();
    assert_eq!(ratings.of("refreshMissing").len(), 1);
    assert!(ratings.of("refreshIgdb").is_empty());
}

#[tokio::test]
async fn a_scrape_of_a_never_scraped_game_is_no_refresh_of_its_score() {
    let (ratings, handlers) = services();
    handlers
        .refresh_metadata(Some(&["g1".to_string()]), None)
        .await
        .unwrap();
    assert!(ratings.of("refreshIgdb").is_empty());
}

#[tokio::test]
async fn picking_a_match_search_metadata_reads_that_games_igdb_score_again() {
    let (ratings, handlers) = services();
    let candidate: MetadataCandidate =
        serde_json::from_value(json!({ "scraper": "igdb", "externalId": "42", "title": "Right" }))
            .expect("a candidate");
    handlers.apply_metadata("g1", candidate).await.unwrap();
    assert_eq!(ratings.all(), vec!["refreshIgdb Some([\"g1\"])"]);
}
