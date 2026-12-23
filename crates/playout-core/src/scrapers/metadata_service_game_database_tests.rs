// Port of src/main/scrapers/metadata-service.game-database.test.ts.
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::game_database::GameDbRow;
use playout_shared::types::{
    Game, GameMetadata, GameMetadataStatus, MetadataProgressStatus, ScannedGame, ScraperId,
    SourceId,
};
use serde_json::{json, Value};

use super::metadata_service_tests::support::*;
use super::types::{EnqueueOptions, MetadataService};
use crate::game_database::service::{GameDatabaseLookup, GameDbMatch};
use crate::services::library_service::{ApplyMetadataOptions, ApplyMetadataUpdate};

const PORTAL: &str = "steam:620";

fn row() -> GameDbRow {
    serde_json::from_value(json!({
        "key": "steam-620",
        "title": "Portal 2",
        "platform": "pc",
        "releaseDate": "2011-04-19",
        "genres": ["Puzzle"],
        "tags": ["Co-op", "Puzzle"],
        "developers": ["Valve"],
        "publishers": ["Valve"],
        "localPlayers": 2,
        "steamAppId": 620
    }))
    .expect("a valid row")
}

fn scan(overrides: Value) -> ScannedGame {
    scanned(merged(json!({ "tracking": { "mode": "none" } }), overrides))
}

/// A scraper that is down: it never answers.
fn down_scraper() -> Arc<FakeScraper> {
    FakeScraper::new(ScraperId::Igdb)
        .search_error("down")
        .fetch_error("down")
        .arc()
}

/// A scraper that finds every game, with a description and its own (different) facts.
fn text_scraper(title: Option<&str>) -> FakeScraper {
    FakeScraper::new(ScraperId::Igdb)
        .candidates(|game, _| vec![found(ScraperId::Igdb, "1", &game.title)])
        .gives(json!({
            "title": title,
            "metadata": {
                "description": "from igdb",
                "releaseDate": "2011-01-01",
                "developers": ["Someone"],
                "sources": { "igdb": "1" }
            }
        }))
}

#[derive(Default)]
struct FakeDatabase {
    rows: Mutex<HashMap<String, GameDbRow>>,
    /// Rows lookup_cached sees only once prefetch_games ran.
    later: Mutex<HashMap<String, GameDbRow>>,
    lookups: AtomicUsize,
    noted: Mutex<Vec<String>>,
    /// How long a lookup waits first.
    lookup_delay_ms: u64,
}

impl FakeDatabase {
    fn with_portal() -> Arc<Self> {
        let db = FakeDatabase::default();
        db.rows.lock().insert("steam-620".to_string(), row());
        Arc::new(db)
    }

    fn find(&self, game: &Game) -> Option<GameDbMatch> {
        if game.source != SourceId::Steam {
            return None;
        }
        let key = format!("steam-{}", game.external_id);
        let row = self.rows.lock().get(&key).cloned()?;
        Some(GameDbMatch {
            row,
            key,
            alias: false,
        })
    }

    fn lookups(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }

    fn noted(&self) -> Vec<String> {
        self.noted.lock().clone()
    }
}

#[async_trait]
impl GameDatabaseLookup for FakeDatabase {
    async fn lookup(&self, game: &Game) -> Option<GameDbMatch> {
        if self.lookup_delay_ms > 0 {
            sleep_ms(self.lookup_delay_ms).await;
        }
        self.lookups.fetch_add(1, Ordering::SeqCst);
        self.find(game)
    }

    fn lookup_cached(&self, game: &Game) -> Option<GameDbMatch> {
        self.find(game)
    }

    async fn prefetch_games(&self, _games: &[Game]) {
        let later = self.later.lock().clone();
        self.rows.lock().extend(later);
    }

    fn note_scraped(&self, game_id: &str) {
        self.noted.lock().push(game_id.to_string());
    }
}

async fn setup() -> Harness {
    let h = Harness::new().await;
    h.no_hltb(&[]);
    h
}

fn create(h: &Harness, db: &Arc<FakeDatabase>, scraper: Arc<FakeScraper>) -> MetadataService {
    h.create(
        &[&scraper],
        Extras {
            image_cache: Some(FakeImageCache::empty()),
            // The service's default window.
            changed_interval_ms: Some(250),
            game_database: Some(Arc::clone(db) as Arc<dyn GameDatabaseLookup>),
            ..Default::default()
        },
    )
}

fn force() -> Option<EnqueueOptions> {
    Some(EnqueueOptions {
        force: Some(true),
        ..Default::default()
    })
}

async fn until_done(h: &Harness, id: &str) {
    h.until(|| {
        h.progress
            .lock()
            .iter()
            .any(|p| p.game_id == id && p.status != MetadataProgressStatus::Pending)
            && h.status(id) != GameMetadataStatus::Pending
    })
    .await;
    sleep_ms(20).await;
}

// describe('the PlayOut database in the metadata pipeline')

#[tokio::test]
async fn fills_a_new_game_facts_first_the_scrapers_adding_the_description() {
    let h = setup().await;
    h.scan(SourceId::Steam, &[scan(json!({}))]);
    let db = FakeDatabase::with_portal();
    create(&h, &db, text_scraper(None).arc()).enqueue(&ids(&[PORTAL]), None);
    until_done(&h, PORTAL).await;
    let game = h.game(PORTAL);
    assert_eq!(game.metadata_status, GameMetadataStatus::Done);
    assert_match(
        &game.metadata,
        json!({
            "description": "from igdb",
            "releaseDate": "2011-04-19",
            "developers": ["Valve"],
            "publishers": ["Valve"],
            "genres": ["Puzzle"],
            "steamTags": { "tags": ["Co-op", "Puzzle"], "appId": 620 },
            "localPlayers": { "max": 2 },
            "sources": { "database": "steam-620", "igdb": "1" }
        }),
    );
    assert!(db.noted().is_empty());
}

#[tokio::test]
async fn gives_new_games_the_facts_at_once_before_their_run() {
    let h = setup().await;
    h.scan(SourceId::Steam, &[scan(json!({}))]);
    let db = FakeDatabase::with_portal();
    create(&h, &db, text_scraper(None).arc()).enqueue(&ids(&[PORTAL]), None);
    assert_eq!(h.game(PORTAL).metadata.developers, Some(ids(&["Valve"])));
    until_done(&h, PORTAL).await;
}

#[tokio::test]
async fn fills_new_games_once_their_shards_are_downloaded() {
    let h = setup().await;
    h.scan(
        SourceId::Steam,
        &[
            scan(json!({})),
            scan(json!({ "externalId": "400", "extra": { "steamAppId": 400 } })),
        ],
    );
    // The runs wait, so the download's fill comes first.
    let db = Arc::new(FakeDatabase {
        lookup_delay_ms: 100,
        ..Default::default()
    });
    db.later.lock().insert(
        "steam-400".to_string(),
        GameDbRow {
            key: "steam-400".to_string(),
            developers: ids(&["Later"]),
            ..row()
        },
    );
    create(&h, &db, text_scraper(None).arc()).enqueue(&ids(&[PORTAL, "steam:400"]), None);
    sleep_ms(30).await;
    assert_eq!(
        h.game("steam:400").metadata.developers,
        Some(ids(&["Later"]))
    );
    until_done(&h, PORTAL).await;
    until_done(&h, "steam:400").await;
}

#[tokio::test]
async fn lets_the_database_win_on_a_refresh_and_keeps_the_controls_badge() {
    let h = setup().await;
    h.scan(SourceId::Steam, &[scan(json!({}))]);
    h.overwrite(
        PORTAL,
        json!({
            "metadata": {
                "developers": ["Old"],
                "steamTags": { "tags": ["Old"], "controls": { "controller": "full", "vr": null } }
            },
            "status": "done"
        }),
    );
    let db = FakeDatabase::with_portal();
    create(&h, &db, text_scraper(None).arc()).enqueue(&ids(&[PORTAL]), force());
    until_done(&h, PORTAL).await;
    let game = h.game(PORTAL);
    assert_eq!(game.metadata.developers, Some(ids(&["Valve"])));
    assert_eq!(game.metadata.release_date.as_deref(), Some("2011-04-19"));
    assert_match(
        &game.metadata.steam_tags,
        json!({
            "tags": ["Co-op", "Puzzle"],
            "controls": { "controller": "full", "vr": null }
        }),
    );
}

#[tokio::test]
async fn keeps_the_workshop_and_vac_answers_the_steam_tags_pass_wrote_while_the_refresh_ran() {
    let h = setup().await;
    h.scan(SourceId::Steam, &[scan(json!({}))]);
    h.overwrite(
        PORTAL,
        json!({
            "metadata": { "steamTags": { "tags": ["Old"], "appId": 620 } },
            "status": "done"
        }),
    );
    let db = FakeDatabase::with_portal();
    // The Steam tags pass (kicked by the same Refresh) writes its answer after the database row was taken.
    let library = Arc::clone(&h.library);
    let scraper = text_scraper(None)
        .before_fetch(move |_| {
            let mut tags = library
                .get_game(PORTAL)
                .and_then(|game| game.metadata.steam_tags)
                .expect("steam tags");
            tags.workshop = Some(true);
            tags.vac = Some(false);
            library
                .apply_metadata(
                    PORTAL,
                    ApplyMetadataUpdate {
                        metadata: Some(GameMetadata {
                            steam_tags: Some(tags),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    ApplyMetadataOptions {
                        overwrite: Some(true),
                        ..Default::default()
                    },
                )
                .expect("applied");
            async {}.boxed()
        })
        .arc();
    create(&h, &db, scraper).enqueue(&ids(&[PORTAL]), force());
    until_done(&h, PORTAL).await;
    assert_match(
        &h.game(PORTAL).metadata.steam_tags,
        json!({ "tags": ["Co-op", "Puzzle"], "workshop": true, "vac": false }),
    );
}

#[tokio::test]
async fn offers_a_game_the_database_lacked_once_it_is_matched() {
    let h = setup().await;
    h.scan(SourceId::Steam, &[scan(json!({}))]);
    let db = Arc::new(FakeDatabase::default());
    create(&h, &db, text_scraper(None).arc()).enqueue(&ids(&[PORTAL]), None);
    until_done(&h, PORTAL).await;
    assert_eq!(h.game(PORTAL).metadata.developers, Some(ids(&["Someone"])));
    assert_eq!(db.noted(), [PORTAL]);
}

#[tokio::test]
async fn does_nothing_with_the_database_switched_off() {
    let h = setup().await;
    h.patch_settings(|s| {
        s.scrapers.game_database.enabled = false;
        s.scrapers.game_database.contribute = true;
    });
    h.scan(SourceId::Steam, &[scan(json!({}))]);
    let db = FakeDatabase::with_portal();
    create(&h, &db, text_scraper(None).arc()).enqueue(&ids(&[PORTAL]), None);
    until_done(&h, PORTAL).await;
    assert_eq!(db.lookups(), 0);
    assert!(db.noted().is_empty());
    assert_eq!(h.game(PORTAL).metadata.developers, Some(ids(&["Someone"])));
}

#[tokio::test]
async fn never_re_queues_a_done_game_for_the_database() {
    let h = setup().await;
    h.scan(SourceId::Steam, &[scan(json!({}))]);
    h.apply(PORTAL, json!({ "status": "done" }));
    let db = FakeDatabase::with_portal();
    create(&h, &db, text_scraper(None).arc()).enqueue(&ids(&[PORTAL]), None);
    sleep_ms(50).await;
    assert_eq!(db.lookups(), 0);
    assert_eq!(h.game(PORTAL).metadata.developers, None);
}

#[tokio::test]
async fn still_takes_the_first_scraper_title_on_a_refresh_the_database_answers() {
    let h = setup().await;
    h.scan(SourceId::Steam, &[scan(json!({ "title": "Portal Two" }))]);
    h.apply(PORTAL, json!({ "status": "done" }));
    let db = FakeDatabase::with_portal();
    create(&h, &db, text_scraper(Some("Portal 2")).arc()).enqueue(&ids(&[PORTAL]), force());
    until_done(&h, PORTAL).await;
    let game = h.game(PORTAL);
    assert_eq!(game.title, "Portal 2");
    assert_eq!(game.metadata.developers, Some(ids(&["Valve"])));
}

#[tokio::test]
async fn keeps_the_facts_of_the_database_but_not_a_find_when_every_scraper_failed() {
    let h = setup().await;
    h.scan(SourceId::Steam, &[scan(json!({}))]);
    let db = FakeDatabase::with_portal();
    create(&h, &db, down_scraper()).enqueue(&ids(&[PORTAL]), None);
    until_done(&h, PORTAL).await;
    let game = h.game(PORTAL);
    assert_eq!(game.metadata_status, GameMetadataStatus::Failed);
    assert_match(
        &game.metadata,
        json!({ "developers": ["Valve"], "releaseDate": "2011-04-19" }),
    );
    assert!(db.noted().is_empty());
}
