// Port of src/main/scrapers/steam-tags.test.ts.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat};
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    Game, GameMetadata, GameMetadataSteamTags, Settings, SteamControls, SteamControlsController,
    SteamControlsVr,
};
use serde_json::{json, Value};

use super::http::{set_fetch_for_tests, FetchRequest, FetchResponse};
use super::steam_tags::*;
use crate::logger::{create_logger, Logger};

/// `Date.parse('2026-11-01T00:00:00Z')`.
const NOW: i64 = 1_793_491_200_000;

fn iso(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .expect("a time")
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn names() -> HashMap<i64, String> {
    [
        (1, "Roguelike"),
        (2, "Action"),
        (3, "Great Soundtrack"),
        (4, "Souls-like"),
    ]
    .into_iter()
    .map(|(id, name)| (id, name.to_string()))
    .collect()
}

fn make_game(id: &str, over: Value, metadata: Value) -> Game {
    let mut value = json!({
        "id": id,
        "title": id,
        "source": "steam",
        "externalId": "100",
        "platformId": "steam",
        "sortTitle": id,
        "installed": true,
        "launch": { "kind": "uri", "uri": "about:blank" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-10-01T00:00:00.000Z",
        "metadataStatus": "done",
        "metadata": metadata,
        "media": {},
        "user": {}
    });
    let fields = value.as_object_mut().expect("an object");
    for (key, over) in over.as_object().expect("overrides") {
        fields.insert(key.clone(), over.clone());
    }
    serde_json::from_value(value).expect("a valid game record")
}

fn plain(id: &str) -> Game {
    make_game(id, json!({}), json!({}))
}

fn tagged(id: &str, over: Value, steam_tags: Value) -> Game {
    make_game(id, over, json!({ "steamTags": steam_tags }))
}

fn gog(title: &str) -> Value {
    json!({ "source": "gog", "externalId": "x", "title": title })
}

/// `{ ...base, ...over }`.
fn with(base: &Value, over: Value) -> Value {
    let mut out = base.clone();
    for (key, value) in over.as_object().expect("an object") {
        out[key] = value.clone();
    }
    out
}

fn record_json(game: &Game) -> Value {
    serde_json::to_value(&game.metadata.steam_tags).expect("json")
}

/// `expect(actual).toMatchObject(expected)` for one level of fields.
#[track_caller]
fn assert_matches(actual: &Value, expected: Value) {
    for (key, value) in expected.as_object().expect("an object") {
        assert_eq!(actual.get(key), Some(value), "{key} of {actual}");
    }
}

#[derive(Default)]
struct FakeLibrary {
    by_id: Mutex<IndexMap<String, Game>>,
    applied: Mutex<Vec<SteamTagsApplyOptions>>,
}

impl FakeLibrary {
    fn game(&self, id: &str) -> Game {
        self.by_id.lock().get(id).cloned().expect("the game")
    }

    fn record(&self, id: &str) -> Value {
        record_json(&self.game(id))
    }
}

impl SteamTagsLibrary for FakeLibrary {
    fn games(&self) -> Vec<Game> {
        self.by_id.lock().values().cloned().collect()
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        self.by_id.lock().get(id).cloned()
    }

    fn apply_metadata(&self, id: &str, metadata: GameMetadata, options: SteamTagsApplyOptions) {
        self.applied.lock().push(options);
        let mut by_id = self.by_id.lock();
        let game = by_id.get_mut(id).expect("the game");
        // The Steam tags write nothing else.
        assert_eq!(
            metadata,
            GameMetadata {
                steam_tags: metadata.steam_tags.clone(),
                ..GameMetadata::default()
            }
        );
        game.metadata.steam_tags = metadata.steam_tags;
    }
}

struct FakeSettings(Mutex<Settings>);

impl FakeSettings {
    fn enable(&self, enabled: bool) {
        self.0.lock().scrapers.steam_tags.enabled = enabled;
    }
}

impl SteamTagsSettings for FakeSettings {
    fn get(&self) -> Settings {
        self.0.lock().clone()
    }
}

struct Setup {
    library: Arc<FakeLibrary>,
    settings: Arc<FakeSettings>,
    log: Logger,
    sleeps: Arc<Mutex<Vec<u64>>>,
    /// The app ids of every GetItems call.
    id_calls: Arc<Mutex<Vec<Vec<i64>>>>,
    /// The title of every Steam search.
    searches: Arc<Mutex<Vec<String>>>,
}

fn setup(games: Vec<Game>) -> Setup {
    let library = FakeLibrary::default();
    library
        .by_id
        .lock()
        .extend(games.into_iter().map(|game| (game.id.clone(), game)));
    Setup {
        library: Arc::new(library),
        settings: Arc::new(FakeSettings(Mutex::new(default_settings()))),
        log: Logger::silent(),
        sleeps: Arc::default(),
        id_calls: Arc::default(),
        searches: Arc::default(),
    }
}

impl Setup {
    /// `ids` answers each app of a GetItems call; `find` each title search.
    fn service(
        &self,
        ids: impl Fn(i64) -> anyhow::Result<SteamTagItem> + Send + Sync + 'static,
        find: impl Fn(&str) -> Option<i64> + Send + Sync + 'static,
    ) -> SteamTagsService {
        let sleeps = self.sleeps.clone();
        let id_calls = self.id_calls.clone();
        let searches = self.searches.clone();
        create_steam_tags(SteamTagsDeps {
            library: self.library.clone(),
            settings: self.settings.clone(),
            log: self.log.clone(),
            fetch_tag_names: Some(Arc::new(|| async { Ok(names()) }.boxed())),
            fetch_tag_ids: Some(Arc::new(move |app_ids: Vec<i64>| {
                id_calls.lock().push(app_ids.clone());
                let answer: anyhow::Result<HashMap<i64, SteamTagItem>> = app_ids
                    .into_iter()
                    .map(|id| ids(id).map(|item| (id, item)))
                    .collect();
                async move { answer }.boxed()
            })),
            find_app_id: Some(Arc::new(move |title: String| {
                let found = find(&title);
                searches.lock().push(title);
                async move { Ok(found) }.boxed()
            })),
            search_wait: Some(Arc::new(|| async {}.boxed())),
            now: Some(Arc::new(|| NOW)),
            sleep: Some(Arc::new(move |ms| {
                sleeps.lock().push(ms);
                async {}.boxed()
            })),
        })
    }

    /// checkWorkshop's fetchTagIds: every app answered with `workshop`.
    fn answering(&self, workshop: Option<bool>) -> SteamTagsService {
        self.service(move |_| Ok(workshop_item(workshop)), |_| None)
    }

    fn id_call_count(&self) -> usize {
        self.id_calls.lock().len()
    }

    fn apply_count(&self) -> usize {
        self.library.applied.lock().len()
    }
}

fn tag_item(tag_ids: &[i64]) -> SteamTagItem {
    SteamTagItem {
        tag_ids: tag_ids.to_vec(),
        vac: Some(false),
        ..SteamTagItem::default()
    }
}

fn workshop_item(workshop: Option<bool>) -> SteamTagItem {
    SteamTagItem {
        controls: Some(SteamControls::default()),
        workshop,
        ..tag_item(&[1])
    }
}

async fn run(service: &SteamTagsService) {
    service.kick();
    service.idle().await;
}

// --- knownSteamAppId ---

#[test]
fn uses_the_games_own_steam_app_then_a_scraped_one_then_a_size_lookups_match() {
    let known = |app_id, matched| Some(KnownSteamApp { app_id, matched });
    assert_eq!(known_steam_app_id(&plain("a")), known(100, false));
    let other = json!({ "source": "gog", "externalId": "x" });
    assert_eq!(
        known_steam_app_id(&make_game(
            "b",
            other.clone(),
            json!({ "sources": { "steam": "200" } })
        )),
        known(200, false)
    );
    assert_eq!(
        known_steam_app_id(&make_game(
            "c",
            other.clone(),
            json!({ "storage": { "steamAppId": 300, "checkedAt": iso(NOW) } })
        )),
        known(300, true)
    );
    assert_eq!(known_steam_app_id(&make_game("d", other, json!({}))), None);
}

// --- controlsOf ---

#[test]
fn reads_steams_controller_categories_and_vr_support() {
    let controls = |controller, vr| SteamControls {
        controller,
        vr,
        ..SteamControls::default()
    };
    assert_eq!(
        controls_of(
            &json!({ "categories": { "controller_categoryids": [28] }, "platforms": { "vr_support": {} } })
        ),
        controls(Some(SteamControlsController::Full), None)
    );
    assert_eq!(
        controls_of(&json!({ "categories": { "controller_categoryids": [18] } })),
        controls(Some(SteamControlsController::Partial), None)
    );
    assert_eq!(
        controls_of(&json!({
            "platforms": { "vr_support": { "vrhmd": true, "vrhmd_only": true, "valve_index": true } }
        })),
        controls(None, Some(SteamControlsVr::Only))
    );
    assert_eq!(
        controls_of(&json!({
            "categories": { "controller_categoryids": [28] },
            "platforms": { "vr_support": { "vrhmd": true } }
        })),
        controls(
            Some(SteamControlsController::Full),
            Some(SteamControlsVr::Supported)
        )
    );
    assert_eq!(controls_of(&json!({})), controls(None, None));
}

// --- vacOf ---

#[test]
fn reads_steams_valve_anti_cheat_feature_category() {
    assert!(vac_of(
        &json!({ "categories": { "feature_categoryids": [22, 29, 8, 15] } })
    ));
    assert!(!vac_of(
        &json!({ "categories": { "feature_categoryids": [22, 29, 30] } })
    ));
    assert!(!vac_of(
        &json!({ "categories": { "controller_categoryids": [28] } })
    ));
    assert!(!vac_of(&json!({})));
}

// --- steamTagsDue ---

#[test]
fn reads_new_games_refreshes_after_90_days_retries_misses_after_30_never_roms() {
    let due =
        |record: &Value, now: i64| steam_tags_due(&tagged("a", json!({}), record.clone()), now);
    assert!(steam_tags_due(&plain("a"), NOW));
    let fresh = json!({
        "tags": ["Roguelike"],
        "appId": 100,
        "updatedAt": iso(NOW - 1000),
        "controls": { "controller": null, "vr": null },
        "vac": false
    });
    assert!(!due(&fresh, NOW));
    assert!(due(&fresh, NOW + STEAM_TAGS_REFRESH_MS));
    let miss = json!({ "tags": [], "appId": 100, "missedAt": iso(NOW) });
    assert!(!due(&miss, NOW + 1000));
    assert!(due(&miss, NOW + STEAM_TAGS_MISS_RETRY_MS));
    assert!(!steam_tags_due(
        &make_game("r", json!({ "source": "rom" }), json!({})),
        NOW
    ));
    // Read before the controls were (0.1.127): read once more.
    let old = json!({ "tags": ["Roguelike"], "appId": 100, "updatedAt": iso(NOW - 1000) });
    assert!(due(&old, NOW));
    // Read before Valve Anti-Cheat was: read once more.
    let mut no_vac = fresh.clone();
    no_vac.as_object_mut().expect("an object").remove("vac");
    assert!(due(&no_vac, NOW));
}

#[test]
fn reads_again_when_the_game_is_matched_to_another_app_or_retitled() {
    let controls = json!({ "controller": null, "vr": null });
    let other_app = json!({
        "tags": ["Roguelike"], "appId": 999, "updatedAt": iso(NOW), "controls": controls, "vac": false
    });
    assert!(steam_tags_due(&tagged("a", json!({}), other_app), NOW));
    let searched = json!({
        "tags": ["Roguelike"],
        "appId": 5,
        "title": "Old Name",
        "updatedAt": iso(NOW),
        "controls": controls,
        "vac": false
    });
    assert!(steam_tags_due(
        &tagged("a", gog("New Name"), searched.clone()),
        NOW
    ));
    assert!(!steam_tags_due(
        &tagged("a", gog("Old Name"), searched),
        NOW
    ));
}

#[test]
fn reads_at_once_when_a_game_without_a_steam_app_gets_one_and_drops_a_match_that_is_gone() {
    let missed = json!({ "tags": [], "title": "Hades", "missedAt": iso(NOW) });
    assert!(!steam_tags_due(
        &tagged("a", gog("Hades"), missed.clone()),
        NOW + 1000
    ));
    let matched = make_game(
        "a",
        gog("Hades"),
        json!({ "steamTags": missed, "sources": { "steam": "1145360" } }),
    );
    assert!(steam_tags_due(&matched, NOW + 1000));
    // Tagged through a scraped Steam match that a later metadata pick replaced.
    let via_match = json!({ "tags": ["Roguelike"], "appId": 1145360, "updatedAt": iso(NOW) });
    assert!(steam_tags_due(
        &tagged("a", gog("Hades"), via_match),
        NOW + 1000
    ));
}

// --- sameRelease ---

#[test]
fn takes_a_re_release_by_its_original_year_not_a_newer_game_of_the_same_name() {
    assert!(!same_release(Some(2006), Some(2017)));
    assert!(same_release(Some(1997), Some(1997)));
    assert!(same_release(Some(2019), Some(2020)));
    assert!(same_release(None, Some(2017)));
}

// --- tagNamesOf ---

#[test]
fn keeps_order_skips_unknown_ids_and_duplicates() {
    assert_eq!(
        tag_names_of(&[3, 9, 1, 3], &names()),
        ["Great Soundtrack", "Roguelike"]
    );
}

// --- fetchSteamTagIds ---

/// `vi.unstubAllGlobals()`.
struct Unstub;

impl Drop for Unstub {
    fn drop(&mut self) {
        set_fetch_for_tests(None);
    }
}

#[tokio::test(start_paused = true)]
async fn orders_tags_by_weight_and_marks_apps_steam_does_not_show() {
    let _unstub = Unstub;
    let urls: Arc<Mutex<Vec<String>>> = Arc::default();
    let asked = urls.clone();
    set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
        asked.lock().push(request.url);
        let body = json!({
            "response": {
                "store_items": [
                    {
                        "id": 10,
                        "appid": 10,
                        "success": 1,
                        "tags": [
                            { "tagid": 2, "weight": 100 },
                            { "tagid": 1, "weight": 900 }
                        ],
                        "release": { "steam_release_date": 1446400800, "original_release_date": 875602800 }
                    },
                    { "id": 11, "appid": 0, "success": 15 }
                ]
            }
        });
        async move {
            Ok(FetchResponse {
                status: 200,
                body: body.to_string().into_bytes(),
                ..Default::default()
            })
        }
        .boxed()
    })));
    let out = fetch_steam_tag_ids(&[10, 11, 12]).await.expect("an answer");
    assert_eq!(
        out.get(&10),
        Some(&SteamTagItem {
            tag_ids: vec![1, 2],
            year: Some(1997),
            controls: Some(SteamControls::default()),
            vac: Some(false),
            workshop: Some(false),
        })
    );
    assert_eq!(out.get(&11), Some(&SteamTagItem::default()));
    assert!(!out.contains_key(&12));
    let url = url::Url::parse(&urls.lock()[0]).expect("a URL");
    let (_, input) = url
        .query_pairs()
        .find(|(key, _)| key == "input_json")
        .expect("input_json");
    let input: Value = serde_json::from_str(&input).expect("JSON");
    assert_eq!(
        input["ids"],
        json!([{ "appid": 10 }, { "appid": 11 }, { "appid": 12 }])
    );
    assert_eq!(
        input["data_request"],
        json!({ "include_tag_count": 20, "include_release": true, "include_platforms": true })
    );
}

// --- createSteamTags ---

#[tokio::test]
async fn writes_steam_games_tags_in_batches_and_other_stores_games_by_title() {
    let mut games: Vec<Game> = (0..STEAM_TAGS_BATCH + 5)
        .map(|i| {
            make_game(
                &format!("s{i}"),
                json!({ "externalId": (1000 + i).to_string() }),
                json!({}),
            )
        })
        .collect();
    games.push(make_game("hades", gog("Hades"), json!({})));
    games.push(make_game(
        "lost",
        json!({ "source": "epic", "externalId": "e1", "title": "Nowhere" }),
        json!({}),
    ));
    let fx = setup(games);
    let service = fx.service(
        |_| Ok(tag_item(&[1, 3])),
        |title| (title == "Hades").then_some(1145360),
    );
    run(&service).await;
    assert_eq!(fx.id_call_count(), 3);
    assert_eq!(fx.id_calls.lock()[0].len(), STEAM_TAGS_BATCH);
    assert_eq!(
        fx.library.record("s0"),
        json!({
            "tags": ["Roguelike", "Great Soundtrack"],
            "appId": 1000,
            "updatedAt": iso(NOW),
            "controls": { "controller": null, "vr": null },
            "vac": false
        })
    );
    assert_matches(
        &fx.library.record("hades"),
        json!({ "appId": 1145360, "title": "Hades", "tags": ["Roguelike", "Great Soundtrack"] }),
    );
    assert_eq!(
        fx.library.record("lost"),
        json!({ "tags": [], "title": "Nowhere", "missedAt": iso(NOW) })
    );
    // Nothing is due any more.
    run(&service).await;
    assert_eq!(fx.id_call_count(), 3);
    assert_eq!(fx.searches.lock().len(), 2);
}

#[tokio::test]
async fn refuses_a_title_match_from_another_year_and_uses_the_librarys_own_steam_copy() {
    let fx = setup(vec![
        make_game("prey", gog("Prey"), json!({ "releaseDate": "2006-07-11" })),
        make_game(
            "doom",
            json!({ "source": "epic", "externalId": "e", "title": "DOOM Eternal" }),
            json!({ "releaseDate": "2020-03-20" }),
        ),
        make_game(
            "steam-doom",
            json!({ "externalId": "782330", "title": "DOOM Eternal™" }),
            json!({}),
        ),
    ]);
    let service = fx.service(
        |id| {
            Ok(SteamTagItem {
                year: Some(if id == 480490 { 2017 } else { 2020 }),
                ..tag_item(&[2])
            })
        },
        |title| (title == "Prey").then_some(480490),
    );
    run(&service).await;
    assert_eq!(
        fx.library.record("prey"),
        json!({ "tags": [], "title": "Prey", "missedAt": iso(NOW) })
    );
    assert_matches(
        &fx.library.record("doom"),
        json!({ "appId": 782330, "tags": ["Action"] }),
    );
    // Only Prey was searched: DOOM Eternal came from the library's Steam copy.
    assert_eq!(*fx.searches.lock(), ["Prey"]);
}

#[tokio::test]
async fn reads_a_title_match_again_at_refresh_time_without_searching_again() {
    let fx = setup(vec![tagged(
        "hades",
        gog("Hades"),
        json!({
            "tags": ["Roguelike"],
            "appId": 1145360,
            "title": "Hades",
            "updatedAt": iso(NOW - STEAM_TAGS_REFRESH_MS)
        }),
    )]);
    let service = fx.service(|_| Ok(tag_item(&[4, 1])), |_| Some(1));
    run(&service).await;
    assert!(fx.searches.lock().is_empty());
    assert_matches(
        &fx.library.record("hades"),
        json!({ "appId": 1145360, "tags": ["Souls-like", "Roguelike"] }),
    );
}

#[tokio::test]
async fn does_nothing_while_switched_off() {
    let fx = setup(vec![plain("a")]);
    fx.settings.enable(false);
    let service = fx.service(|_| Ok(tag_item(&[])), |_| None);
    run(&service).await;
    assert_eq!(fx.id_call_count(), 0);
}

#[tokio::test]
async fn pauses_when_steam_stops_answering_and_gives_up_after_two_pauses_writing_nothing() {
    let fx = setup(vec![plain("a")]);
    let service = fx.service(|_| anyhow::bail!("offline"), |_| None);
    run(&service).await;
    assert_eq!(fx.id_call_count(), 6);
    assert_eq!(fx.sleeps.lock().len(), 2);
    assert_eq!(fx.apply_count(), 0);
}

/// Not in the TS: the library's changes may be told from a thread outside any runtime, and the pass still runs.
#[tokio::test]
async fn runs_a_pass_kicked_from_a_thread_outside_the_runtime() {
    let fx = setup(vec![plain("a")]);
    let service = fx.service(|_| Ok(tag_item(&[1])), |_| None);
    let kicked = service.clone();
    std::thread::spawn(move || kicked.kick())
        .join()
        .expect("the kick");
    // Not idle(), which would drive the pass itself: the runtime runs it.
    for _ in 0..1000 {
        if fx.apply_count() > 0 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_matches(
        &fx.library.record("a"),
        json!({ "appId": 100, "tags": ["Roguelike"] }),
    );
}

// --- Steam Workshop flag (the game page Workshop link) ---

#[test]
fn reads_steams_workshop_feature_category() {
    let of = |ids: Value| workshop_of(&json!({ "categories": { "feature_categoryids": ids } }));
    assert!(of(json!([2, 30, 22])));
    assert!(!of(json!([2, 8])));
    assert!(!of(json!("x")));
    assert!(!workshop_of(&json!({})));
}

#[test]
fn marks_only_a_read_steam_app_without_the_flag_as_unread() {
    let read = json!({ "tags": ["Action"], "appId": 100, "updatedAt": iso(NOW) });
    let unread = |record: Value| workshop_unread(&tagged("a", json!({}), record));
    assert!(unread(read.clone()));
    assert!(!unread(with(&read, json!({ "workshop": false }))));
    assert!(!unread(json!({ "tags": [], "missedAt": iso(NOW) })));
    assert!(!workshop_unread(&plain("d")));
}

#[tokio::test]
async fn writes_the_flag_with_the_tags() {
    let fx = setup(vec![make_game(
        "w",
        json!({ "externalId": "4000" }),
        json!({}),
    )]);
    let service = fx.service(
        |_| {
            Ok(SteamTagItem {
                workshop: Some(true),
                ..tag_item(&[1])
            })
        },
        |_| None,
    );
    run(&service).await;
    assert_matches(
        &fx.library.record("w"),
        json!({ "appId": 4000, "workshop": true }),
    );
}

/// A record the tags pass has nothing to do with: read just now, without the Workshop flag.
fn read_record(app_id: i64) -> Value {
    json!({
        "tags": ["Action"],
        "appId": app_id,
        "updatedAt": iso(NOW),
        "controls": { "controller": null, "vr": null },
        "vac": false
    })
}

fn read_game(id: &str, app_id: i64) -> Game {
    tagged(
        id,
        json!({ "externalId": app_id.to_string() }),
        read_record(app_id),
    )
}

#[tokio::test]
async fn reads_a_game_again_for_the_flag_only_when_the_user_refreshes_it_never_in_the_background() {
    let fx = setup(vec![read_game("old", 4100), read_game("other", 4200)]);
    let service = fx.service(
        |_| {
            Ok(SteamTagItem {
                workshop: Some(false),
                ..tag_item(&[2])
            })
        },
        |_| None,
    );
    run(&service).await;
    assert_eq!(fx.id_call_count(), 0);
    service.refreshed(&["old".to_string(), "missing".to_string()]);
    service.idle().await;
    assert_eq!(*fx.id_calls.lock(), [vec![4100]]);
    assert_matches(
        &fx.library.record("old"),
        json!({ "workshop": false, "tags": ["Action"] }),
    );
    assert_eq!(fx.library.record("other").get("workshop"), None);
    // Read now: a second refresh asks nothing.
    service.refreshed(&["old".to_string()]);
    service.idle().await;
    assert_eq!(fx.id_call_count(), 1);
}

// --- the game page's Workshop check (checkWorkshop) ---

#[tokio::test]
async fn asks_steam_for_that_one_app_and_keeps_the_answer_in_the_steam_tags_record() {
    let fx = setup(vec![read_game("g", 4300)]);
    let service = fx.answering(Some(true));
    assert_eq!(service.check_workshop("g").await, Some(true));
    assert_eq!(*fx.id_calls.lock(), [vec![4300]]);
    assert_eq!(
        fx.library.record("g"),
        with(&read_record(4300), json!({ "workshop": true }))
    );
    // Not quiet: the page hears 'library:changed' and shows the square.
    assert_eq!(
        fx.library.applied.lock()[0],
        SteamTagsApplyOptions {
            overwrite: Some(true),
            quiet: None
        }
    );
    // Known now: asking again is answered without Steam.
    assert_eq!(service.check_workshop("g").await, Some(true));
    assert_eq!(fx.id_call_count(), 1);
}

#[tokio::test]
async fn asks_nothing_when_the_answer_is_known_already_or_for_a_game_with_no_steam_links() {
    let fx = setup(vec![
        tagged(
            "k",
            json!({ "externalId": "4301" }),
            with(&read_record(4300), json!({ "workshop": false })),
        ),
        make_game(
            "o",
            json!({ "source": "gog", "externalId": "x" }),
            json!({ "sources": { "steam": "4302" } }),
        ),
    ]);
    let service = fx.answering(Some(true));
    assert_eq!(service.check_workshop("k").await, Some(false));
    assert_eq!(service.check_workshop("o").await, None);
    assert_eq!(service.check_workshop("missing").await, None);
    assert_eq!(fx.id_call_count(), 0);
}

/// Every log line's level written on this thread.
struct Levels(Arc<Mutex<Vec<tracing::Level>>>);

impl tracing::Subscriber for Levels {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        self.0.lock().push(*event.metadata().level());
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn asks_once_per_game_per_run_even_when_steam_does_not_answer_and_stays_hidden_quietly() {
    let mut fx = setup(vec![read_game("f", 4400), read_game("u", 4401)]);
    fx.log = create_logger("steam-tags-test");
    let levels: Arc<Mutex<Vec<tracing::Level>>> = Arc::default();
    let _capture = tracing::subscriber::set_default(Levels(levels.clone()));
    let service = fx.service(
        |id| {
            if id == 4400 {
                anyhow::bail!("offline");
            }
            // An app Steam does not show: no Workshop answer.
            Ok(SteamTagItem::default())
        },
        |_| None,
    );
    assert_eq!(service.check_workshop("f").await, None);
    assert_eq!(service.check_workshop("u").await, None);
    assert_eq!(service.check_workshop("f").await, None);
    assert_eq!(service.check_workshop("u").await, None);
    assert_eq!(fx.id_call_count(), 2);
    assert_eq!(fx.apply_count(), 0);
    let levels = levels.lock();
    assert!(!levels.contains(&tracing::Level::ERROR));
    assert!(levels.contains(&tracing::Level::DEBUG));
    assert_eq!(fx.library.record("f").get("workshop"), None);
}

#[tokio::test]
async fn asks_nothing_while_the_steam_tags_are_off() {
    let fx = setup(vec![tagged(
        "g",
        json!({ "externalId": "4500" }),
        read_record(4300),
    )]);
    fx.settings.enable(false);
    let service = fx.answering(Some(true));
    assert_eq!(service.check_workshop("g").await, None);
    assert_eq!(fx.id_call_count(), 0);
    // Turned on again: the page's next open asks.
    fx.settings.enable(true);
    assert_eq!(service.check_workshop("g").await, Some(true));
}

#[tokio::test]
async fn stores_a_game_with_no_tags_record_so_its_tags_are_still_read_then_the_passs_answer_replaces_it(
) {
    let fx = setup(vec![make_game(
        "n",
        json!({ "externalId": "4600" }),
        json!({}),
    )]);
    let service = fx.answering(Some(true));
    assert_eq!(service.check_workshop("n").await, Some(true));
    assert_eq!(
        fx.library.record("n"),
        json!({ "tags": [], "workshop": true })
    );
    assert!(steam_tags_due(&fx.library.game("n"), NOW));
    run(&service).await;
    assert_matches(
        &fx.library.record("n"),
        json!({ "appId": 4600, "tags": ["Roguelike"], "updatedAt": iso(NOW), "workshop": true }),
    );
    assert!(!steam_tags_due(&fx.library.game("n"), NOW));
}

#[tokio::test]
async fn keeps_an_answer_the_tags_pass_wrote_while_the_check_was_on_its_way() {
    let fx = setup(vec![read_game("r", 4700)]);
    let library = fx.library.clone();
    let service = fx.service(
        move |_| {
            let mut by_id = library.by_id.lock();
            let game = by_id.get_mut("r").expect("the game");
            game.metadata.steam_tags = Some(GameMetadataSteamTags {
                workshop: Some(false),
                ..game.metadata.steam_tags.clone().unwrap_or_default()
            });
            Ok(workshop_item(Some(true)))
        },
        |_| None,
    );
    service.check_workshop("r").await;
    assert_eq!(fx.library.record("r").get("workshop"), Some(&json!(false)));
    assert_eq!(fx.apply_count(), 0);
}

struct FakeRemote {
    games: Vec<Game>,
    changed: Mutex<usize>,
}

#[async_trait]
impl SteamTagsRemote for FakeRemote {
    async fn game(&self, game_id: &str) -> Option<Game> {
        self.games.iter().find(|game| game.id == game_id).cloned()
    }

    fn changed(&self) {
        *self.changed.lock() += 1;
    }
}

#[tokio::test]
async fn keeps_a_paired_hosts_games_answer_in_memory_and_shows_the_remote_library_again() {
    const HOST_GAME: &str = "remote:h1:steam:4800";
    const TOLD: &str = "remote:h1:steam:4801";
    let fx = setup(vec![]);
    let service = fx.answering(Some(true));
    let remote = Arc::new(FakeRemote {
        games: vec![
            make_game(HOST_GAME, json!({ "externalId": "4800" }), json!({})),
            tagged(
                TOLD,
                json!({ "externalId": "4801" }),
                json!({ "tags": [], "workshop": false }),
            ),
        ],
        changed: Mutex::new(0),
    });
    service.use_remote(remote.clone());
    assert_eq!(service.check_workshop(HOST_GAME).await, Some(true));
    assert_eq!(service.remote_workshop(HOST_GAME), Some(true));
    assert_eq!(*remote.changed.lock(), 1);
    // The host's next offer still has no answer: this PC's own is kept, and nothing is asked again.
    assert_eq!(service.check_workshop(HOST_GAME).await, Some(true));
    // The host's own answer is not asked about.
    assert_eq!(service.check_workshop(TOLD).await, Some(false));
    assert_eq!(fx.id_call_count(), 1);
    assert_eq!(fx.apply_count(), 0);
}

// --- steamTagsDue with only the Workshop answer ---

#[test]
fn counts_a_record_holding_only_the_workshop_answer_as_unread_and_a_read_one_as_read() {
    let only = tagged("a", json!({}), json!({ "tags": [], "workshop": false }));
    assert!(steam_tags_due(&only, NOW));
    let other = tagged("b", gog("b"), json!({ "tags": [], "workshop": true }));
    assert!(steam_tags_due(&other, NOW));
    let read = tagged(
        "c",
        json!({}),
        with(&read_record(100), json!({ "workshop": true })),
    );
    assert!(!steam_tags_due(&read, NOW));
}
