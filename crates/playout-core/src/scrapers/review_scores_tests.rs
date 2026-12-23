use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    Game, GameMetadata, GameMetadataReviewScore, GameMetadataStatus, GameUserData, RatingsProgress,
    RatingsProgressStage, Settings,
};
use regex::Regex;
use serde_json::{json, Value};

use super::gmr::{build_gmr_index, GmrIndex, GmrSource};
use super::http::{HttpError, HttpErrorInfo};
use super::review_scores::{
    best_of_linked, create_review_scores, gmr_due, igdb_score_of_other_game, igdb_score_record,
    links_by_app, parse_steam_items, pick_igdb_match, rating_due, rating_lookup_key, steam_app_for,
    steam_items_url, steam_links_query, steam_score_record, IgdbExternalLink, IgdbRatedGame,
    ReviewScoresApplyOptions, ReviewScoresDeps, ReviewScoresLibrary, ReviewScoresService,
    ReviewScoresSettings, SteamReviewSummary, RATING_REFRESH_MS,
};
use super::test_helpers::{gmr_data, GmrEntry};
use crate::logger::{create_logger, Logger};

/// 2026-11-01T00:00:00Z.
const NOW: i64 = 1_793_491_200_000;
const DAY: i64 = 24 * 60 * 60 * 1000;

fn iso(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn unix(year: i32) -> i64 {
    Utc.with_ymd_and_hms(year, 6, 1, 0, 0, 0)
        .unwrap()
        .timestamp()
}

fn merge(base: &mut Value, over: Value) {
    for (key, value) in over.as_object().unwrap() {
        base[key] = value.clone();
    }
}

fn make_game(id: &str, over: Value, metadata: Value) -> Game {
    let mut value = json!({
        "id": id,
        "title": id,
        "sortTitle": id,
        "source": "steam",
        "externalId": "100",
        "platformId": "steam",
        "metadataStatus": "done",
        "installed": false,
        "launch": { "kind": "uri", "uri": "about:blank" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "media": {},
        "metadata": metadata,
        "user": {}
    });
    merge(&mut value, over);
    serde_json::from_value(value).unwrap()
}

fn steam_game(id: &str, app: &str) -> Game {
    make_game(id, json!({ "externalId": app }), json!({}))
}

fn gog_with(id: &str, title: &str, metadata: Value) -> Game {
    make_game(
        id,
        json!({ "source": "gog", "externalId": id, "platformId": "gog", "title": title }),
        metadata,
    )
}

fn gog(id: &str, title: &str) -> Game {
    gog_with(id, title, json!({}))
}

fn record(value: Value) -> GameMetadataReviewScore {
    serde_json::from_value(value).unwrap()
}

/// `game.metadata = metadata`.
fn metadata(value: Value) -> GameMetadata {
    serde_json::from_value(value).unwrap()
}

fn json_of(record: &GameMetadataReviewScore) -> Value {
    serde_json::to_value(record).unwrap()
}

/// `expect(record).toMatchObject(wanted)`.
#[track_caller]
fn assert_matches(record: Option<GameMetadataReviewScore>, wanted: Value) {
    let actual = json_of(&record.expect("a review score record"));
    for (key, value) in wanted.as_object().unwrap() {
        assert_eq!(actual.get(key), Some(value), "{key} of {actual}");
    }
}

// --- fakes ---

#[derive(Default)]
struct FakeLibrary {
    games: Mutex<IndexMap<String, Game>>,
    applied: AtomicUsize,
}

impl FakeLibrary {
    fn game(&self, id: &str) -> Game {
        self.games.lock()[id].clone()
    }

    fn score(&self, id: &str) -> Option<GameMetadataReviewScore> {
        self.game(id).metadata.review_score
    }

    /// The record of a game that has one.
    fn rec(&self, id: &str) -> GameMetadataReviewScore {
        self.score(id).expect("a review score record")
    }

    fn edit(&self, id: &str, f: impl FnOnce(&mut Game)) {
        f(&mut self.games.lock()[id]);
    }

    /// How many `applyMetadata` calls since the last look (`mock.calls` and `mockClear`).
    fn take_applied(&self) -> usize {
        self.applied.swap(0, Ordering::SeqCst)
    }
}

impl ReviewScoresLibrary for FakeLibrary {
    fn games(&self) -> Vec<Game> {
        self.games.lock().values().cloned().collect()
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        self.games.lock().get(id).cloned()
    }

    fn apply_metadata(&self, id: &str, metadata: GameMetadata, _options: ReviewScoresApplyOptions) {
        self.applied.fetch_add(1, Ordering::SeqCst);
        self.edit(id, |game| {
            game.metadata.review_score = metadata.review_score
        });
    }
}

struct FakeSettings(Mutex<Settings>);

impl FakeSettings {
    fn igdb(&self, client_id: &str, client_secret: &str) {
        let mut settings = self.0.lock();
        settings.scrapers.igdb.client_id = client_id.to_string();
        settings.scrapers.igdb.client_secret = client_secret.to_string();
    }
}

impl ReviewScoresSettings for FakeSettings {
    fn get(&self) -> Settings {
        self.0.lock().clone()
    }
}

struct Setup {
    library: Arc<FakeLibrary>,
    settings: Arc<FakeSettings>,
    clock: Arc<AtomicI64>,
    sleeps: Arc<AtomicUsize>,
    log: Logger,
}

impl Setup {
    fn set_now(&self, now: i64) {
        self.clock.store(now, Ordering::SeqCst);
    }
}

fn setup(games: Vec<Game>) -> Setup {
    let settings = Arc::new(FakeSettings(Mutex::new(default_settings())));
    settings.igdb("fake-client-id", "fake-client-secret");
    Setup {
        library: Arc::new(FakeLibrary {
            games: Mutex::new(games.into_iter().map(|g| (g.id.clone(), g)).collect()),
            applied: AtomicUsize::new(0),
        }),
        settings,
        clock: Arc::new(AtomicI64::new(NOW)),
        sleeps: Arc::default(),
        log: Logger::silent(),
    }
}

fn labelled(percent: f64, count: i64, label: &str) -> SteamReviewSummary {
    SteamReviewSummary {
        percent,
        count,
        score: if count >= 10 { 8 } else { 0 },
        label: Some(label.to_string()),
    }
}

fn steam_summary(percent: f64, count: i64) -> SteamReviewSummary {
    labelled(percent, count, "Very Positive")
}

type SteamAnswer =
    Arc<dyn Fn(&[i64]) -> anyhow::Result<HashMap<i64, SteamReviewSummary>> + Send + Sync>;

/// Steam's GetItems as a mock: what was asked, and the answer.
#[derive(Clone)]
struct FakeSteam {
    calls: Arc<Mutex<Vec<Vec<i64>>>>,
    answer: SteamAnswer,
}

impl FakeSteam {
    fn with(
        answer: impl Fn(&[i64]) -> anyhow::Result<HashMap<i64, SteamReviewSummary>>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        FakeSteam {
            calls: Arc::default(),
            answer: Arc::new(answer),
        }
    }

    fn count(&self) -> usize {
        self.calls.lock().len()
    }
}

/// A fake Steam GetItems: summaries by app id.
fn fake_steam(summaries: impl IntoIterator<Item = (i64, SteamReviewSummary)>) -> FakeSteam {
    let summaries: HashMap<i64, SteamReviewSummary> = summaries.into_iter().collect();
    FakeSteam::with(move |ids| {
        Ok(ids
            .iter()
            .filter_map(|id| Some((*id, summaries.get(id)?.clone())))
            .collect())
    })
}

fn no_steam() -> FakeSteam {
    fake_steam([])
}

type IgdbAnswer = Arc<dyn Fn(&str, &str) -> anyhow::Result<Value> + Send + Sync>;

/// IGDB's query as a mock: the bodies asked, and the answer by endpoint and body.
#[derive(Clone)]
struct FakeIgdb {
    bodies: Arc<Mutex<Vec<String>>>,
    answer: IgdbAnswer,
}

impl FakeIgdb {
    fn with(answer: impl Fn(&str, &str) -> anyhow::Result<Value> + Send + Sync + 'static) -> Self {
        FakeIgdb {
            bodies: Arc::default(),
            answer: Arc::new(answer),
        }
    }

    fn count(&self) -> usize {
        self.bodies.lock().len()
    }

    fn clear(&self) {
        self.bodies.lock().clear();
    }

    /// The titles searched for, in order.
    fn searches(&self) -> Vec<Option<String>> {
        self.bodies.lock().iter().map(|b| search_of(b)).collect()
    }
}

static SEARCH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"search "([^"]*)""#).unwrap());

fn search_of(body: &str) -> Option<String> {
    Some(SEARCH.captures(body)?[1].to_string())
}

fn numbers(text: &str) -> Vec<i64> {
    static DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+").unwrap());
    DIGITS
        .find_iter(text)
        .map(|m| m.as_str().parse().unwrap())
        .collect()
}

fn igdb_answer(opts: &Value, endpoint: &str, body: &str) -> Value {
    static UIDS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""(\d+)""#).unwrap());
    static IDS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"where id = \(([^)]*)\)").unwrap());
    let picked = |field: &str, keep: &dyn Fn(&Value) -> bool| -> Value {
        opts[field]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| keep(row))
            .cloned()
            .collect()
    };
    if endpoint == "external_games" {
        let uids: Vec<String> = UIDS.captures_iter(body).map(|m| m[1].to_string()).collect();
        return picked("links", &|l| {
            uids.iter().any(|uid| l["uid"].as_str() == Some(uid))
        });
    }
    if let Some(title) = search_of(body) {
        return match &opts["search"][title.as_str()] {
            Value::Null => json!([]),
            rows => rows.clone(),
        };
    }
    let ids = IDS
        .captures(body)
        .map(|m| numbers(&m[1]))
        .unwrap_or_default();
    picked("games", &|g| {
        g["id"].as_i64().is_some_and(|id| ids.contains(&id))
    })
}

/// A fake IGDB: Steam `links`, `games` by id, and title searches (`search`).
fn fake_igdb(opts: Value) -> FakeIgdb {
    FakeIgdb::with(move |endpoint, body| Ok(igdb_answer(&opts, endpoint, body)))
}

fn no_igdb() -> FakeIgdb {
    fake_igdb(json!({}))
}

fn http_error(message: &str, status: u16, url: &str) -> anyhow::Error {
    anyhow::Error::new(HttpError::new(
        message,
        HttpErrorInfo {
            status,
            url: url.to_string(),
            ..Default::default()
        },
    ))
}

fn service_with(
    t: &Setup,
    steam: &FakeSteam,
    igdb: &FakeIgdb,
    extra: impl FnOnce(&mut ReviewScoresDeps),
) -> ReviewScoresService {
    let (steam, igdb) = (steam.clone(), igdb.clone());
    let (clock, sleeps) = (t.clock.clone(), t.sleeps.clone());
    let mut deps = ReviewScoresDeps {
        library: t.library.clone(),
        settings: t.settings.clone(),
        log: t.log.clone(),
        on_progress: None,
        steam_reviews: Some(Arc::new(move |ids| {
            steam.calls.lock().push(ids.clone());
            let out = (steam.answer)(&ids);
            async move { out }.boxed()
        })),
        query: Some(Arc::new(move |_settings, endpoint, body| {
            igdb.bodies.lock().push(body.clone());
            let out = (igdb.answer)(&endpoint, &body);
            async move { out }.boxed()
        })),
        is_configured: Some(Arc::new(|s| {
            !s.scrapers.igdb.client_id.is_empty() && !s.scrapers.igdb.client_secret.is_empty()
        })),
        login_rejected: Some(Arc::new(|_| false)),
        now: Some(Arc::new(move || clock.load(Ordering::SeqCst))),
        sleep: Some(Arc::new(move |_| {
            sleeps.fetch_add(1, Ordering::SeqCst);
            async {}.boxed()
        })),
        state_file: None,
        gmr: None,
    };
    extra(&mut deps);
    create_review_scores(deps)
}

fn service(t: &Setup, steam: &FakeSteam, igdb: &FakeIgdb) -> ReviewScoresService {
    service_with(t, steam, igdb, |_| {})
}

async fn kick(s: &ReviewScoresService) {
    s.kick();
    s.idle().await;
}

async fn refresh(s: &ReviewScoresService, ids: &[&str]) {
    let ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
    s.refresh_igdb(Some(&ids));
    s.idle().await;
}

async fn refresh_all(s: &ReviewScoresService) {
    s.refresh_igdb(None);
    s.idle().await;
}

type Reports = Arc<Mutex<Vec<RatingsProgress>>>;

fn reporting(reports: &Reports) -> impl FnOnce(&mut ReviewScoresDeps) {
    let reports = reports.clone();
    move |deps| deps.on_progress = Some(Arc::new(move |p| reports.lock().push(p)))
}

fn progress(done: i64, total: i64, stage: RatingsProgressStage) -> RatingsProgress {
    RatingsProgress {
        done,
        total,
        stage,
        paused: None,
        current: None,
    }
}

/// The info lines logged on this thread (the test's runtime runs on it too).
struct InfoLines {
    lines: Arc<Mutex<Vec<String>>>,
    _guard: tracing::subscriber::DefaultGuard,
}

struct Capture(Arc<Mutex<Vec<String>>>);
struct Message(String);

impl tracing::field::Visit for Message {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        }
    }
}

impl tracing::Subscriber for Capture {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == tracing::Level::INFO {
            let mut message = Message(String::new());
            event.record(&mut message);
            self.0.lock().push(message.0);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn capture_info(t: &mut Setup) -> InfoLines {
    t.log = create_logger("review-scores");
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    InfoLines {
        _guard: tracing::subscriber::set_default(Capture(lines.clone())),
        lines,
    }
}

// --- Steam review summaries ---

#[test]
fn asks_get_items_for_the_review_summaries_of_up_to_100_apps() {
    let url = reqwest::Url::parse(&steam_items_url(&[620, 1_245_620])).unwrap();
    assert_eq!(
        format!("{}{}", url.origin().ascii_serialization(), url.path()),
        "https://api.steampowered.com/IStoreBrowseService/GetItems/v1/"
    );
    let (_, input) = url
        .query_pairs()
        .find(|(name, _)| name == "input_json")
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&input).unwrap(),
        json!({
            "ids": [{ "appid": 620 }, { "appid": 1_245_620 }],
            "context": { "language": "english", "country_code": "US" },
            "data_request": { "include_reviews": true }
        })
    );
}

#[test]
fn reads_the_store_pages_all_reviews_line_skipping_apps_without_reviews_or_not_on_the_store() {
    // Shape of a real answer (Portal 2, 2026-11-05), trimmed.
    let map = parse_steam_items(&json!({ "response": { "store_items": [
        {
            "id": 620,
            "appid": 620,
            "success": 1,
            "reviews": { "summary_filtered": {
                "review_count": 392746,
                "percent_positive": 98,
                "review_score": 9,
                "review_score_label": "Overwhelmingly Positive"
            } }
        },
        { "appid": 5, "success": 1, "reviews": { "summary_filtered": { "review_count": 0 } } },
        { "appid": 6, "success": 2 },
        { "appid": 7, "success": 1 }
    ] } }));
    assert_eq!(
        map.get(&620),
        Some(&SteamReviewSummary {
            percent: 98.0,
            count: 392_746,
            score: 9,
            label: Some("Overwhelmingly Positive".into()),
        })
    );
    assert_eq!(map.len(), 1);
}

#[test]
fn takes_the_english_summary_the_store_page_shows_first_else_all_languages() {
    // Monster Hunter Wilds, 2026-11-05: all languages 53% Mixed, English 71% Mostly Positive (the store page's).
    let map = parse_steam_items(&json!({ "response": { "store_items": [
        {
            "appid": 2246340,
            "success": 1,
            "reviews": {
                "summary_filtered": {
                    "review_count": 203985,
                    "percent_positive": 53,
                    "review_score": 5,
                    "review_score_label": "Mixed"
                },
                "summary_language_specific": {
                    "review_count": 86472,
                    "percent_positive": 71,
                    "review_score": 6,
                    "review_score_label": "Mostly Positive"
                }
            }
        },
        {
            "appid": 9,
            "success": 1,
            "reviews": {
                "summary_filtered": {
                    "review_count": 40,
                    "percent_positive": 80,
                    "review_score": 6,
                    "review_score_label": "Mostly Positive"
                },
                "summary_language_specific": { "review_count": 0 }
            }
        }
    ] } }));
    assert_eq!(
        map.get(&2_246_340),
        Some(&SteamReviewSummary {
            percent: 71.0,
            count: 86472,
            score: 6,
            label: Some("Mostly Positive".into()),
        })
    );
    assert_eq!(map[&9].percent, 80.0);
}

#[test]
fn records_a_steam_score_with_its_count_label_and_app() {
    assert_eq!(
        json_of(&steam_score_record(
            620,
            &steam_summary(97.6, 1000),
            "T",
            "k"
        )),
        json!({
            "source": "steam",
            "score": 98,
            "count": 1000,
            "label": "Very Positive",
            "steamAppId": 620,
            "via": "k",
            "updatedAt": "T"
        })
    );
}

// --- igdbScoreRecord ---

#[test]
fn keeps_the_igdb_rating_rounded_with_its_count_and_records_the_rest_as_misses() {
    let rated = IgdbRatedGame {
        id: 7,
        rating: Some(84.4),
        rating_count: Some(120),
        ..Default::default()
    };
    assert_eq!(
        json_of(&igdb_score_record(Some(&rated), "T", "k", None)),
        json!({ "source": "igdb", "score": 84, "count": 120, "igdbId": 7, "via": "k", "updatedAt": "T" })
    );
    let unrated = IgdbRatedGame {
        id: 7,
        ..Default::default()
    };
    assert_eq!(
        json_of(&igdb_score_record(Some(&unrated), "T", "k", Some(9))),
        json!({ "igdbId": 7, "steamAppId": 9, "via": "k", "missedAt": "T" })
    );
    assert_eq!(
        json_of(&igdb_score_record(None, "T", "k", None)),
        json!({ "via": "k", "missedAt": "T" })
    );
}

// --- steamAppFor and ratingDue ---

#[test]
fn uses_another_stores_games_steam_app_found_by_the_steam_tags_or_the_size_lookup() {
    let mut gog = gog("x", "g");
    assert_eq!(steam_app_for(&gog), None);
    gog.metadata = metadata(json!({ "steamTags": { "tags": [], "appId": 22380 } }));
    assert_eq!(steam_app_for(&gog), Some(22380));
    let epic = make_game(
        "e",
        json!({ "source": "epic", "externalId": "y", "platformId": "epic" }),
        json!({ "storage": { "how": "steam-match", "steamAppId": 400, "checkedAt": "T" } }),
    );
    assert_eq!(steam_app_for(&epic), Some(400));
}

#[test]
fn reads_new_games_refreshes_after_a_month_and_reads_a_game_again_once_igdb_is_set_up() {
    let mut game = steam_game("a", "620");
    assert!(rating_due(&game, NOW, true, None));
    game.metadata.review_score = Some(record(json!({
        "source": "steam",
        "score": 98,
        "via": rating_lookup_key(&game, true),
        "updatedAt": iso(NOW)
    })));
    assert!(!rating_due(&game, NOW + 1000, true, None));
    assert!(rating_due(&game, NOW + RATING_REFRESH_MS, true, None));
    let mut miss = gog("m", "m");
    miss.metadata.review_score = Some(record(json!({
        "via": rating_lookup_key(&miss, false),
        "missedAt": iso(NOW)
    })));
    assert!(!rating_due(&miss, NOW, false, None));
    assert!(rating_due(&miss, NOW, true, None));
}

#[test]
fn reads_a_miss_again_at_once_when_the_match_changes_an_igdb_score_only_when_the_match_names_another_game(
) {
    let matched = |game: &mut Game, id: &str| {
        game.metadata.sources = Some(IndexMap::from([("igdb".to_string(), id.to_string())]))
    };
    let missed = |game: &mut Game| {
        let miss = json!({ "via": rating_lookup_key(game, true), "missedAt": iso(NOW) });
        game.metadata.review_score = Some(record(miss));
    };
    let tagged = |game: &mut Game, app: i64| {
        game.metadata.steam_tags =
            metadata(json!({ "steamTags": { "tags": [], "appId": app } })).steam_tags
    };
    let mut gog = gog_with("x", "Old", json!({ "sources": { "igdb": "1" } }));
    gog.metadata.review_score = Some(record(json!({
        "source": "igdb",
        "score": 80,
        "via": rating_lookup_key(&gog, true),
        "updatedAt": iso(NOW)
    })));
    assert!(!rating_due(&gog, NOW, true, None));
    // Static: neither its age nor a Steam app found later reads an IGDB score again.
    assert!(!rating_due(&gog, NOW + 5 * RATING_REFRESH_MS, true, None));
    let mut with_tags = gog.clone();
    tagged(&mut with_tags, 9);
    assert!(!rating_due(&with_tags, NOW, true, None));
    // Another IGDB match (the user's Fix match): the score is of the old game, so it is read again.
    matched(&mut gog, "2");
    assert!(rating_due(&gog, NOW, true, None));
    assert!(!rating_due(&gog, NOW, false, None));
    missed(&mut gog);
    matched(&mut gog, "3");
    assert!(rating_due(&gog, NOW, true, None));
    tagged(&mut gog, 5);
    missed(&mut gog);
    assert!(!rating_due(&gog, NOW, true, None));
    gog.user = GameUserData {
        title_override: Some("New".into()),
        ..Default::default()
    };
    assert!(!rating_due(&gog, NOW, true, None));
    let pending = make_game("p", json!({ "metadataStatus": "pending" }), json!({}));
    assert!(rating_due(&pending, NOW, true, None));
}

// --- IGDB matching ---

fn typed(id: i64, name: &str, year: i32, game_type: i64) -> IgdbRatedGame {
    IgdbRatedGame {
        id,
        name: Some(name.to_string()),
        first_release_date: Some(unix(year)),
        game_type: Some(game_type),
        ..Default::default()
    }
}

fn picked(title: &str, year: Option<i64>, games: &[IgdbRatedGame]) -> Option<i64> {
    pick_igdb_match(title, year, games).map(|game| game.id)
}

#[test]
fn takes_the_game_of_that_name_and_year_not_a_remake_or_a_sequel() {
    let results = [
        typed(2, "Dead Space", 2023, 8),
        typed(1, "Dead Space", 2008, 0),
        typed(3, "Dead Space 2", 2011, 0),
    ];
    assert_eq!(picked("Dead Space", Some(2008), &results), Some(1));
    assert_eq!(picked("Dead Space", Some(2023), &results), Some(2));
    let other = [typed(9, "Hollow Knight", 2017, 0)];
    assert_eq!(picked("Celeste", Some(2018), &other), None);
}

#[test]
fn takes_the_name_without_its_subtitle_a_short_rom_title_only_for_a_main_game_within_a_year() {
    let mercs = [typed(5, "Mercenaries: Playground of Destruction", 2005, 0)];
    assert_eq!(picked("Mercenaries", Some(2005), &mercs), Some(5));
    // Regions release a year apart.
    assert_eq!(picked("Mercenaries", Some(2006), &mercs), Some(5));
    // No year to go by, or one two years off: not convincing.
    assert_eq!(picked("Mercenaries", None, &mercs), None);
    assert_eq!(picked("Mercenaries", Some(2007), &mercs), None);
    // A DLC or a bundle named "<title>: <subtitle>" is never the game of that title.
    let dlc = [typed(
        8,
        "Borderlands 2: Captain Scarlett and Her Pirate's Booty",
        2012,
        1,
    )];
    assert_eq!(picked("Borderlands 2", Some(2012), &dlc), None);
    let pack = [typed(9, "Mercenaries: Pack", 2005, 3)];
    assert_eq!(picked("Mercenaries", Some(2005), &pack), None);
    let doom = [typed(6, "Doom: The Dark Ages", 2025, 0)];
    assert_eq!(picked("Doom", Some(1993), &doom), None);
    let halo = [typed(7, "Halo - Combat Evolved", 2001, 0)];
    assert_eq!(picked("Halo", Some(2001), &halo), Some(7));
}

#[test]
fn asks_external_games_one_row_per_steam_link_and_picks_the_main_game_with_a_rating() {
    assert_eq!(
        steam_links_query(&[620, 440]),
        r#"fields uid,game; where uid = ("620","440") & external_game_source = 1; limit 500;"#
    );
    let link = |uid: &str, game: i64| IgdbExternalLink {
        uid: Some(uid.to_string()),
        game: Some(game),
    };
    assert_eq!(
        links_by_app(&[link("620", 72), link("620", 99), link("x", 1)]).get(&620),
        Some(&vec![72, 99])
    );
    let rated = |id: i64, game_type: i64, rating: Option<f64>, count: Option<i64>| IgdbRatedGame {
        id,
        game_type: Some(game_type),
        rating,
        rating_count: count,
        ..Default::default()
    };
    let bundle = rated(1, 3, Some(90.0), Some(900));
    let edition = rated(2, 0, None, None);
    let main = rated(3, 0, Some(88.0), Some(500));
    assert_eq!(
        best_of_linked(&[bundle, edition, main]).map(|g| g.id),
        Some(3)
    );
    assert_eq!(best_of_linked(&[]), None);
}

// --- createReviewScores ---

#[tokio::test]
async fn scores_games_from_steam_first_and_from_igdb_the_ones_steam_has_no_score_for() {
    let t = setup(vec![
        steam_game("portal", "620"),
        steam_game("tiny", "700"),
        make_game(
            "epic-hades",
            json!({ "source": "epic", "externalId": "e1", "platformId": "epic", "title": "Hades" }),
            json!({ "steamTags": { "tags": [], "appId": 1145360 } }),
        ),
        gog_with(
            "gog-only",
            "Exclusive",
            json!({ "releaseDate": "2020-01-01" }),
        ),
    ]);
    let steam = fake_steam([
        (620, labelled(98.0, 392_746, "Overwhelmingly Positive")),
        (700, labelled(100.0, 3, "3 user reviews")),
        (
            1_145_360,
            labelled(98.0, 280_000, "Overwhelmingly Positive"),
        ),
    ]);
    let igdb = fake_igdb(json!({
        "links": [{ "uid": "700", "game": 70 }],
        "games": [{ "id": 70, "rating": 72, "rating_count": 40, "game_type": 0 }],
        "search": { "Exclusive": [{
            "id": 5,
            "name": "Exclusive",
            "rating": 81.2,
            "rating_count": 15,
            "first_release_date": unix(2020),
            "game_type": 0
        }] }
    }));
    let s = service(&t, &steam, &igdb);
    kick(&s).await;
    assert_eq!(steam.count(), 1);
    assert_matches(
        t.library.score("portal"),
        json!({ "source": "steam", "score": 98, "count": 392746 }),
    );
    assert_matches(
        t.library.score("epic-hades"),
        json!({ "source": "steam", "score": 98, "steamAppId": 1145360 }),
    );
    // Three Steam reviews make no Steam score: IGDB's rating instead.
    assert_matches(
        t.library.score("tiny"),
        json!({ "source": "igdb", "score": 72, "igdbId": 70, "steamAppId": 700 }),
    );
    assert_matches(
        t.library.score("gog-only"),
        json!({ "source": "igdb", "score": 81, "igdbId": 5 }),
    );
    let calls = steam.count() + igdb.count();
    kick(&s).await;
    assert_eq!(steam.count() + igdb.count(), calls);
}

#[tokio::test]
async fn asks_steam_100_apps_at_a_time() {
    let t = setup(
        (0..250)
            .map(|i| steam_game(&format!("s{i}"), &(1000 + i).to_string()))
            .collect(),
    );
    let steam = fake_steam((0..250).map(|i| (1000 + i, steam_summary(90.0, 50))));
    let s = service(&t, &steam, &no_igdb());
    kick(&s).await;
    let sizes: Vec<usize> = steam.calls.lock().iter().map(Vec::len).collect();
    assert_eq!(sizes, [100, 100, 50]);
    assert!((0..250).all(|i| t.library.rec(&format!("s{i}")).score == Some(90.0)));
}

#[tokio::test]
async fn still_scores_from_steam_without_igdb_and_reads_the_rest_once_igdb_is_set_up() {
    let mut t = setup(vec![steam_game("portal", "620"), gog("gog", "Exclusive")]);
    let info = capture_info(&mut t);
    t.settings.igdb("fake-client-id", "");
    let steam = fake_steam([(620, steam_summary(98.0, 1000))]);
    let igdb = fake_igdb(json!({ "search": {
        "Exclusive": [{ "id": 5, "name": "Exclusive", "rating": 80, "rating_count": 9 }]
    } }));
    let s = service(&t, &steam, &igdb);
    kick(&s).await;
    assert_eq!(t.library.rec("portal").score, Some(98.0));
    assert_matches(t.library.score("gog"), json!({ "missedAt": iso(NOW) }));
    assert_eq!(igdb.count(), 0);
    let off = info
        .lines
        .lock()
        .iter()
        .filter(|line| line.contains("are off"))
        .count();
    assert_eq!(off, 1);
    t.settings.igdb("fake-client-id", "fake-client-secret");
    kick(&s).await;
    assert_matches(
        t.library.score("gog"),
        json!({ "source": "igdb", "score": 80 }),
    );
    // A Steam score does not depend on IGDB: Portal is not read again.
    assert_eq!(steam.count(), 1);
}

#[tokio::test]
async fn reads_installed_games_first_in_the_igdb_searches_and_reports_its_progress() {
    let mut beta = gog("b", "Beta");
    beta.installed = true;
    let mut t = setup(vec![gog("a", "Alpha"), beta]);
    let info = capture_info(&mut t);
    let igdb = fake_igdb(json!({ "search": {
        "Alpha": [{ "id": 1, "name": "Alpha", "rating": 70, "rating_count": 5 }],
        "Beta": [{ "id": 2, "name": "Beta", "rating": 75, "rating_count": 5 }]
    } }));
    let reports = Reports::default();
    let s = service_with(&t, &no_steam(), &igdb, reporting(&reports));
    kick(&s).await;
    assert_eq!(
        igdb.searches(),
        [Some("Beta".to_string()), Some("Alpha".to_string())]
    );
    let reports = reports.lock();
    assert_eq!(reports[0], progress(0, 2, RatingsProgressStage::Steam));
    assert!(reports.contains(&progress(0, 2, RatingsProgressStage::Igdb)));
    assert_eq!(
        reports.last(),
        Some(&progress(0, 0, RatingsProgressStage::Steam))
    );
    assert_eq!(
        info.lines.lock().last().map(String::as_str),
        Some("review scores: 2 of 2 game(s) have one now (0 from Steam, 2 from IGDB)")
    );
}

#[tokio::test]
async fn drops_an_answer_when_the_game_is_matched_to_igdb_while_its_title_search_is_in_flight() {
    let t = setup(vec![make_game(
        "prey",
        json!({ "source": "epic", "externalId": "e1", "platformId": "epic", "title": "Prey" }),
        json!({}),
    )]);
    let opts = json!({
        "games": [{ "id": 2017, "rating": 84, "rating_count": 300, "game_type": 0 }],
        "search": { "Prey": [
            { "id": 2006, "name": "Prey", "rating": 70, "rating_count": 50, "game_type": 0 }
        ] }
    });
    let library = t.library.clone();
    let igdb = FakeIgdb::with(move |endpoint, body| {
        let out = igdb_answer(&opts, endpoint, body);
        if search_of(body).is_some() {
            library.edit("prey", |game| {
                game.metadata.sources = metadata(json!({ "sources": { "igdb": "2017" } })).sources
            });
        }
        Ok(out)
    });
    let s = service(&t, &no_steam(), &igdb);
    kick(&s).await;
    assert_eq!(t.library.score("prey"), None);
    kick(&s).await;
    assert_matches(
        t.library.score("prey"),
        json!({ "score": 84, "igdbId": 2017 }),
    );
}

#[tokio::test]
async fn stops_igdb_for_refused_credentials_keeping_the_steam_scores() {
    let t = setup(vec![steam_game("portal", "620"), gog("gog", "X")]);
    let igdb = FakeIgdb::with(|_, _| {
        Err(http_error(
            "IGDB: invalid client id or secret",
            400,
            "https://id.twitch.tv/oauth2/token",
        ))
    });
    let s = service(&t, &fake_steam([(620, steam_summary(90.0, 100))]), &igdb);
    kick(&s).await;
    assert_eq!(t.library.rec("portal").score, Some(90.0));
    assert_eq!(t.library.score("gog"), None);
    kick(&s).await;
    assert_eq!(igdb.count(), 1);
    // Refused: the game is recorded as having no score until the credentials change.
    assert_matches(t.library.score("gog"), json!({ "missedAt": iso(NOW) }));
}

#[tokio::test]
async fn asks_igdb_nothing_while_the_login_is_rejected_and_fills_only_the_games_without_a_score_once_it_works(
) {
    let mut edited = gog("edited", "Edited");
    edited.user =
        serde_json::from_value(json!({ "metadataEdits": { "reviewScore": { "score": 55 } } }))
            .unwrap();
    let t = setup(vec![
        gog_with(
            "scored",
            "Scored",
            json!({ "reviewScore": {
                "source": "igdb",
                "score": 70,
                "igdbId": 7,
                "via": "title:Scored",
                "updatedAt": iso(NOW - 1000)
            } }),
        ),
        edited,
        make_game(
            "missing",
            json!({
                "source": "rom",
                "externalId": "Mercenaries.iso",
                "platformId": "xbox",
                "title": "Mercenaries: Playground of Destruction"
            }),
            json!({}),
        ),
    ]);
    let rejected = Arc::new(AtomicBool::new(true));
    let igdb = fake_igdb(json!({ "search": {
        "Mercenaries: Playground of Destruction": [
            { "id": 9, "name": "Mercenaries: Playground of Destruction", "rating": 78, "rating_count": 40 }
        ],
        "Edited": [{ "id": 10, "name": "Edited", "rating": 90, "rating_count": 5 }]
    } }));
    let is_rejected = rejected.clone();
    let s = service_with(&t, &no_steam(), &igdb, |deps| {
        deps.login_rejected = Some(Arc::new(move |_| is_rejected.load(Ordering::SeqCst)))
    });
    kick(&s).await;
    assert_eq!(igdb.count(), 0);
    assert_matches(t.library.score("missing"), json!({ "missedAt": iso(NOW) }));
    // Working credentials saved (the app lifts the refusal and kicks the service): only the game without a score.
    rejected.store(false, Ordering::SeqCst);
    t.settings.igdb("fake-client-id", "new-secret");
    kick(&s).await;
    assert_matches(
        t.library.score("missing"),
        json!({ "source": "igdb", "score": 78, "igdbId": 9 }),
    );
    assert_eq!(t.library.rec("scored").score, Some(70.0));
    // The user's own score is what the game shows: never looked up, never written under it.
    assert_eq!(t.library.score("edited"), None);
    let searched = igdb.bodies.lock();
    assert_eq!(searched.len(), 1);
    assert!(searched[0].contains(r#"search "Mercenaries: Playground of Destruction""#));
    // Xbox's IGDB platform (11) narrows the search.
    assert!(searched[0].contains("where platforms = (11);"));
}

#[tokio::test]
async fn leaves_a_kept_igdb_score_alone_on_every_pass_while_the_login_is_refused_and_reads_it_again_once_igdb_works(
) {
    let mut portal = steam_game("portal", "620");
    portal.metadata.review_score = Some(record(json!({
        "source": "igdb",
        "score": 70,
        "steamAppId": 620,
        "via": rating_lookup_key(&portal, true),
        "updatedAt": iso(NOW - RATING_REFRESH_MS * 2)
    })));
    let t = setup(vec![portal]);
    let steam = fake_steam([(620, steam_summary(90.0, 3))]);
    let igdb = no_igdb();
    let s = service_with(&t, &steam, &igdb, |deps| {
        deps.login_rejected = Some(Arc::new(|_| true))
    });
    for _ in 0..3 {
        kick(&s).await;
    }
    // Not due while refused (not even by its age): Steam is not asked again and again, and the score stays.
    assert_eq!(steam.count(), 0);
    assert_eq!(igdb.count(), 0);
    assert_matches(
        t.library.score("portal"),
        json!({ "source": "igdb", "score": 70 }),
    );
    let due = |igdb_on: bool| rating_due(&t.library.game("portal"), NOW, igdb_on, None);
    assert!(!due(false));
    // An IGDB score is static: once IGDB can be asked, the old score is still not read again by its age.
    assert!(!due(true));
    // A Refresh asked meanwhile waits for IGDB, then reads it.
    refresh(&s, &["portal"]).await;
    assert_eq!(steam.count(), 0);
    assert!(!due(false));
    assert!(due(true));
}

#[tokio::test]
async fn refresh_missing_looks_up_again_the_games_without_a_score_and_only_those() {
    let miss = |id: &str, title: &str, at: i64| {
        gog_with(
            id,
            title,
            json!({ "reviewScore": { "via": format!("title:{title}"), "missedAt": iso(at) } }),
        )
    };
    let mut edited = miss("e", "Edited", NOW - 1000);
    edited.user = serde_json::from_value(
        json!({ "metadataEdits": { "reviewScore": { "source": "igdb", "score": 50 } } }),
    )
    .unwrap();
    let t = setup(vec![
        miss("m", "Mercenaries", NOW - DAY),
        edited,
        gog_with(
            "s",
            "Scored",
            json!({ "reviewScore": {
                "source": "igdb",
                "score": 77,
                "igdbId": 3,
                "via": "title:Scored",
                "updatedAt": iso(NOW - 1000)
            } }),
        ),
    ]);
    let igdb = fake_igdb(json!({ "search": {
        "Mercenaries": [{ "id": 9, "name": "Mercenaries", "rating": 74, "rating_count": 20 }],
        "Edited": [{ "id": 10, "name": "Edited", "rating": 60, "rating_count": 20 }],
        "Scored": [{ "id": 3, "name": "Scored", "rating": 90, "rating_count": 20 }]
    } }));
    let s = service(&t, &no_steam(), &igdb);
    // A miss a day old waits a month on its own.
    kick(&s).await;
    assert_eq!(igdb.count(), 0);

    s.refresh_missing();
    s.idle().await;
    assert_eq!(igdb.searches(), [Some("Mercenaries".to_string())]);
    assert_matches(
        t.library.score("m"),
        json!({ "source": "igdb", "score": 74 }),
    );
    assert_eq!(t.library.rec("m").refresh_at, None);
    assert_eq!(t.library.rec("s").score, Some(77.0));
    assert_eq!(t.library.rec("e").score, None);

    // Done: a second pass reads nothing.
    igdb.clear();
    kick(&s).await;
    assert_eq!(igdb.count(), 0);
}

#[tokio::test]
async fn refresh_missing_while_igdb_is_not_set_up_the_miss_is_written_again_not_looked_up_in_a_loop(
) {
    let mut missed = gog("m", "Gone");
    missed.metadata.review_score = Some(record(json!({
        "via": rating_lookup_key(&missed, false),
        "missedAt": iso(NOW - 1000)
    })));
    let t = setup(vec![missed]);
    t.settings.igdb("", "");
    let s = service(&t, &no_steam(), &no_igdb());
    s.refresh_missing();
    s.idle().await;
    assert_eq!(t.library.rec("m").refresh_at, None);
    assert_eq!(t.library.rec("m").score, None);
    t.library.take_applied();
    kick(&s).await;
    assert_eq!(t.library.take_applied(), 0);
}

#[tokio::test]
async fn reads_an_igdb_score_again_only_on_refresh_the_one_game_or_every_game_for_refresh_all() {
    let scored = |id: &str, title: &str, score: i64| {
        gog_with(
            id,
            title,
            json!({ "reviewScore": {
                "source": "igdb",
                "score": score,
                "igdbId": score,
                "via": format!("title:{title}"),
                "updatedAt": iso(NOW - 3 * RATING_REFRESH_MS)
            } }),
        )
    };
    let mut portal = steam_game("portal", "620");
    portal.metadata.review_score = Some(record(json!({
        "source": "steam",
        "score": 90,
        "via": rating_lookup_key(&portal, true),
        "updatedAt": iso(NOW - RATING_REFRESH_MS)
    })));
    let t = setup(vec![
        scored("a", "Alpha", 60),
        scored("b", "Beta", 61),
        portal,
    ]);
    let igdb = FakeIgdb::with(|_, body| {
        let ids = numbers(body);
        Ok([60, 61]
            .into_iter()
            .filter(|id| ids.contains(id))
            .map(|id| json!({ "id": id, "rating": id + 20, "rating_count": 9 }))
            .collect())
    });
    let steam = fake_steam([(620, steam_summary(95.0, 300))]);
    let s = service(&t, &steam, &igdb);
    kick(&s).await;
    // Months old, not read again: only the month-old Steam score is.
    assert_eq!(igdb.count(), 0);
    assert_eq!(steam.count(), 1);
    assert_eq!(t.library.rec("portal").score, Some(95.0));
    assert_eq!(t.library.rec("a").score, Some(60.0));

    // The game's own Refresh: that game only, once its refresh's scrape is over.
    t.library
        .edit("a", |g| g.metadata_status = GameMetadataStatus::Pending);
    refresh(&s, &["a"]).await;
    assert_eq!(igdb.count(), 0);
    t.library
        .edit("a", |g| g.metadata_status = GameMetadataStatus::Done);
    kick(&s).await;
    assert_matches(
        t.library.score("a"),
        json!({ "source": "igdb", "score": 80 }),
    );
    assert_eq!(t.library.rec("a").refresh_at, None);
    assert_eq!(t.library.rec("b").score, Some(61.0));
    igdb.clear();
    kick(&s).await;
    assert_eq!(igdb.count(), 0);

    // Refresh all metadata: every IGDB score.
    let later = NOW + 60_000;
    t.set_now(later);
    let s2 = service(&t, &steam, &igdb);
    refresh_all(&s2).await;
    assert_matches(
        t.library.score("b"),
        json!({ "source": "igdb", "score": 81 }),
    );
    assert_eq!(t.library.rec("a").updated_at, Some(iso(later)));
    igdb.clear();
    kick(&s2).await;
    assert_eq!(igdb.count(), 0);
}

#[tokio::test]
async fn keeps_an_igdb_score_when_its_refresh_finds_none_and_keeps_the_refresh_while_igdb_cannot_be_reached(
) {
    let t = setup(vec![gog_with(
        "g",
        "Gone",
        json!({ "reviewScore": {
            "source": "igdb",
            "score": 77,
            "count": 12,
            "via": "title:Gone",
            "updatedAt": iso(NOW - 1000)
        } }),
    )]);
    let down = Arc::new(AtomicBool::new(true));
    let is_down = down.clone();
    let igdb = FakeIgdb::with(move |_, _| {
        if is_down.load(Ordering::SeqCst) {
            return Err(http_error("HTTP 503", 503, "https://api.igdb.com/v4"));
        }
        Ok(json!([]))
    });
    let s = service(&t, &no_steam(), &igdb);
    refresh(&s, &["g"]).await;
    // IGDB not answering: nothing written, the refresh still asked.
    assert_matches(
        t.library.score("g"),
        json!({ "source": "igdb", "score": 77, "refreshAt": iso(NOW) }),
    );
    assert!(rating_due(&t.library.game("g"), NOW, true, None));
    down.store(false, Ordering::SeqCst);
    kick(&s).await;
    // IGDB answers without the game: the old score stays and the refresh is done.
    assert_matches(
        t.library.score("g"),
        json!({ "source": "igdb", "score": 77, "count": 12 }),
    );
    assert_eq!(t.library.rec("g").refresh_at, None);
    assert_eq!(t.library.rec("g").missed_at, None);
    assert!(!rating_due(&t.library.game("g"), NOW, true, None));
}

#[tokio::test]
async fn reads_an_igdb_score_again_when_the_game_is_matched_to_another_igdb_game_and_drops_it_when_that_one_has_none(
) {
    let mut game = gog_with("g", "Wrong", json!({ "sources": { "igdb": "1" } }));
    game.metadata.review_score = Some(record(json!({
        "source": "igdb",
        "score": 90,
        "igdbId": 1,
        "via": rating_lookup_key(&game, true),
        "updatedAt": iso(NOW - 1000)
    })));
    let t = setup(vec![game]);
    let igdb = fake_igdb(json!({ "games": [{ "id": 2, "game_type": 0 }] }));
    let s = service(&t, &no_steam(), &igdb);
    kick(&s).await;
    // Static while the match stays.
    assert_eq!(igdb.count(), 0);
    // The user picks the right game (Fix match): IGDB has no rating for it, so the wrong game's 90 goes.
    t.library.edit("g", |g| {
        g.metadata.sources = metadata(json!({ "sources": { "igdb": "2" } })).sources
    });
    assert!(igdb_score_of_other_game(
        &t.library.game("g"),
        &t.library.rec("g")
    ));
    kick(&s).await;
    assert_eq!(t.library.rec("g").score, None);
    assert_matches(
        t.library.score("g"),
        json!({ "igdbId": 2, "missedAt": iso(NOW) }),
    );
    // A score read with the new match is the game's own again.
    let rated = gog_with("r", "Right", json!({ "sources": { "igdb": "3" } }));
    let own = record(json!({
        "source": "igdb",
        "score": 70,
        "igdbId": 1,
        "via": rating_lookup_key(&rated, true)
    }));
    assert!(!igdb_score_of_other_game(&rated, &own));
    // Found by its title (no match then), later matched to that same IGDB game: still its own.
    let titled = gog_with("t", "T", json!({ "sources": { "igdb": "8" } }));
    let mut by_title =
        record(json!({ "source": "igdb", "score": 60, "igdbId": 8, "via": "title:T" }));
    assert!(!igdb_score_of_other_game(&titled, &by_title));
    by_title.igdb_id = Some(9);
    assert!(igdb_score_of_other_game(&titled, &by_title));
}

#[tokio::test]
async fn keeps_refresh_all_in_its_state_file_across_runs() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("review-scores.json");
    let t = setup(vec![gog_with(
        "g",
        "Kept",
        json!({ "reviewScore": {
            "source": "igdb",
            "score": 50,
            "via": "title:Kept",
            "updatedAt": iso(NOW - 1000)
        } }),
    )]);
    // IGDB off: the refresh waits for it.
    let first = service_with(&t, &no_steam(), &no_igdb(), |deps| {
        deps.state_file = Some(file.clone());
        deps.login_rejected = Some(Arc::new(|_| true));
    });
    refresh_all(&first).await;
    let saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(saved, json!({ "igdbRefreshAllAt": iso(NOW) }));
    assert_eq!(t.library.rec("g").score, Some(50.0));
    let igdb = fake_igdb(json!({ "search": {
        "Kept": [{ "id": 4, "name": "Kept", "rating": 52 }]
    } }));
    let next = service_with(&t, &no_steam(), &igdb, |deps| {
        deps.state_file = Some(file.clone())
    });
    kick(&next).await;
    assert_matches(
        t.library.score("g"),
        json!({ "source": "igdb", "score": 52 }),
    );
}

#[tokio::test]
async fn lifts_its_own_refusal_when_told_the_same_credentials_work_again_igdb_accepted() {
    let t = setup(vec![gog("gog", "X")]);
    let refuse = Arc::new(AtomicBool::new(true));
    let refusing = refuse.clone();
    let igdb = FakeIgdb::with(move |_, _| {
        if refusing.load(Ordering::SeqCst) {
            return Err(http_error(
                "IGDB: invalid client id or secret",
                403,
                "https://id.twitch.tv/oauth2/token",
            ));
        }
        Ok(json!([{ "id": 3, "name": "X", "rating": 66, "rating_count": 3 }]))
    });
    let s = service(&t, &no_steam(), &igdb);
    kick(&s).await;
    kick(&s).await;
    assert_eq!(igdb.count(), 1);
    assert_matches(t.library.score("gog"), json!({ "missedAt": iso(NOW) }));
    refuse.store(false, Ordering::SeqCst);
    s.igdb_accepted();
    s.idle().await;
    assert_matches(
        t.library.score("gog"),
        json!({ "source": "igdb", "score": 66 }),
    );
}

#[tokio::test]
async fn goes_on_with_igdb_when_steam_refuses_the_request_leaving_the_steam_games_for_next_time() {
    let t = setup(vec![steam_game("portal", "620"), gog("gog", "Exclusive")]);
    let steam =
        FakeSteam::with(|_| Err(http_error("HTTP 400", 400, "https://api.steampowered.com/")));
    let igdb = fake_igdb(json!({ "search": {
        "Exclusive": [{ "id": 5, "name": "Exclusive", "rating": 80, "rating_count": 9 }]
    } }));
    let s = service(&t, &steam, &igdb);
    kick(&s).await;
    assert_eq!(steam.count(), 1);
    assert_eq!(t.sleeps.load(Ordering::SeqCst), 0);
    assert_matches(
        t.library.score("gog"),
        json!({ "source": "igdb", "score": 80 }),
    );
    assert_eq!(t.library.score("portal"), None);
    assert!(rating_due(&t.library.game("portal"), NOW, true, None));
}

#[tokio::test]
async fn counts_its_progress_forward_only_from_steam_into_igdb() {
    let t = setup(vec![
        steam_game("a", "1"),
        steam_game("b", "2"),
        steam_game("c", "3"),
        gog("d", "Delta"),
    ]);
    let reports = Reports::default();
    let s = service_with(
        &t,
        &fake_steam([(1, steam_summary(90.0, 100)), (2, steam_summary(100.0, 2))]),
        &fake_igdb(json!({ "search": {
            "Delta": [{ "id": 4, "name": "Delta", "rating": 70, "rating_count": 3 }]
        } })),
        reporting(&reports),
    );
    kick(&s).await;
    let dones: Vec<i64> = reports
        .lock()
        .iter()
        .filter(|r| r.total > 0)
        .map(|r| r.done)
        .collect();
    assert!(!dones.is_empty());
    assert!(dones.is_sorted(), "{dones:?}");
}

#[tokio::test]
async fn pauses_while_steam_does_not_answer_and_gives_up_after_two_pauses_writing_nothing() {
    let t = setup(vec![steam_game("a", "620")]);
    let steam =
        FakeSteam::with(|_| Err(http_error("HTTP 503", 503, "https://api.steampowered.com/")));
    let reports = Reports::default();
    let s = service_with(&t, &steam, &no_igdb(), reporting(&reports));
    kick(&s).await;
    assert_eq!(steam.count(), 9);
    assert_eq!(t.sleeps.load(Ordering::SeqCst), 2);
    assert_eq!(t.library.take_applied(), 0);
    let reports = reports.lock();
    assert!(reports.iter().any(|r| r.paused == Some(true)));
    assert_eq!(reports.last().map(|r| r.total), Some(0));
}

#[tokio::test]
async fn records_a_title_igdb_cannot_search_for_as_not_found_and_carries_on() {
    let t = setup(vec![gog("odd", "Odd"), gog("fine", "Hades")]);
    let igdb = FakeIgdb::with(|_, body| {
        if body.contains(r#"search "Odd""#) {
            return Err(http_error(
                "IGDB: unexpected response (HTTP 400)",
                400,
                "https://api.igdb.com/v4/games",
            ));
        }
        Ok(json!([{ "id": 1, "name": "Hades", "rating": 90, "rating_count": 5, "game_type": 0 }]))
    });
    let s = service(&t, &no_steam(), &igdb);
    kick(&s).await;
    assert_eq!(
        json_of(&t.library.rec("odd")),
        json!({ "via": "title:Odd", "missedAt": iso(NOW) })
    );
    assert_matches(
        t.library.score("fine"),
        json!({ "source": "igdb", "score": 90, "igdbId": 1 }),
    );
}

// --- Game Mag Ratings for ROM games ---

const SMW: &str = "Super Mario World";

struct FakeGmr {
    index: Option<Arc<GmrIndex>>,
    gets: AtomicUsize,
}

#[async_trait]
impl GmrSource for FakeGmr {
    async fn get(&self) -> Option<Arc<GmrIndex>> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.index.clone()
    }
    fn trim(&self) {}
    fn dispose(&self) {}
}

impl FakeGmr {
    fn count(&self) -> usize {
        self.gets.load(Ordering::SeqCst)
    }
}

fn gmr_ok() -> Arc<FakeGmr> {
    // Super Mario World: 8 magazine reviews, avg 95.125, median 97.5 -> Final Score 96.3125 -> 96.
    let entry = |name: &str, d: i64, y: i64, reviews: &[f64]| GmrEntry {
        name: name.to_string(),
        plat: "SNES".to_string(),
        d: Some(d),
        y: Some(y),
        reviews: reviews.to_vec(),
        meta: None,
        alt: None,
    };
    let data = gmr_data(&[
        entry(
            SMW,
            7629,
            1990,
            &[99.0, 99.0, 98.0, 98.0, 97.0, 83.0, 91.0, 96.0],
        ),
        entry("Chrono Trigger", 9200, 1995, &[90.0, 92.0, 94.0]),
    ]);
    Arc::new(FakeGmr {
        index: Some(Arc::new(build_gmr_index(&data).unwrap())),
        gets: AtomicUsize::new(0),
    })
}

fn gmr_down() -> Arc<FakeGmr> {
    Arc::new(FakeGmr {
        index: None,
        gets: AtomicUsize::new(0),
    })
}

fn gmr_service(t: &Setup, igdb: &FakeIgdb, gmr: &Arc<FakeGmr>) -> ReviewScoresService {
    service_with(t, &no_steam(), igdb, |deps| deps.gmr = Some(gmr.clone()))
}

fn rom_with(id: &str, title: &str, over: Value, metadata: Value) -> Game {
    let mut value = json!({
        "source": "rom",
        "platformId": "snes",
        "externalId": format!("snes/{title}.sfc"),
        "title": title
    });
    merge(&mut value, over);
    make_game(id, value, metadata)
}

fn rom(id: &str, title: &str) -> Game {
    rom_with(id, title, json!({}), json!({}))
}

/// A ROM game with a review score record.
fn rom_scored(id: &str, title: &str, record: Value) -> Game {
    rom_with(id, title, json!({}), json!({ "reviewScore": record }))
}

fn igdb_record(title: &str, score: i64, over: Value) -> Value {
    let mut value = json!({
        "source": "igdb",
        "score": score,
        "igdbId": score,
        "via": format!("title:{title}"),
        "updatedAt": iso(NOW - 3 * RATING_REFRESH_MS)
    });
    merge(&mut value, over);
    value
}

fn gmr_record(via: &str, score: i64, count: i64, at: &str) -> Value {
    json!({
        "source": "gmr",
        "score": score,
        "count": count,
        "via": via,
        "gmrAt": at,
        "updatedAt": at
    })
}

fn two_months_ago() -> String {
    iso(NOW - 2 * RATING_REFRESH_MS)
}

/// IGDB's answer to a search for Super Mario World.
fn igdb_smw() -> FakeIgdb {
    fake_igdb(json!({ "search": {
        SMW: [{ "id": 3, "name": SMW, "rating": 88, "rating_count": 9 }]
    } }))
}

#[tokio::test]
async fn scores_a_new_rom_game_from_game_mag_ratings_without_asking_igdb() {
    let t = setup(vec![rom("smw", SMW)]);
    let igdb = no_igdb();
    let gmr = gmr_ok();
    let s = gmr_service(&t, &igdb, &gmr);
    kick(&s).await;
    assert_eq!(
        json_of(&t.library.rec("smw")),
        json!({
            "source": "gmr",
            "score": 96,
            "count": 8,
            "gmrUvlId": 1000,
            "via": "title:Super Mario World",
            "gmrAt": iso(NOW),
            "updatedAt": iso(NOW)
        })
    );
    assert_eq!(igdb.count(), 0);
    assert_eq!(gmr.count(), 1);
}

#[tokio::test]
async fn takes_igdb_for_a_rom_game_game_mag_ratings_does_not_have_marked_as_asked_nothing_on_the_next_pass(
) {
    let t = setup(vec![rom("hit", "Obscure Hit"), rom("miss", "Obscure Miss")]);
    let igdb = fake_igdb(json!({ "search": {
        "Obscure Hit": [{ "id": 5, "name": "Obscure Hit", "rating": 70, "rating_count": 4 }]
    } }));
    let s = gmr_service(&t, &igdb, &gmr_ok());
    kick(&s).await;
    assert_matches(
        t.library.score("hit"),
        json!({ "source": "igdb", "score": 70, "gmrAt": iso(NOW) }),
    );
    assert_matches(
        t.library.score("miss"),
        json!({ "missedAt": iso(NOW), "gmrAt": iso(NOW) }),
    );
    assert_eq!(t.library.rec("miss").score, None);
    igdb.clear();
    t.library.take_applied();
    kick(&s).await;
    assert_eq!(igdb.count(), 0);
    assert_eq!(t.library.take_applied(), 0);
}

#[tokio::test]
async fn looks_a_rom_game_scored_by_igdb_before_up_once_game_mag_ratings_replaces_the_score_else_it_stays(
) {
    let t = setup(vec![
        rom_scored("found", SMW, igdb_record(SMW, 80, json!({}))),
        rom_scored(
            "kept",
            "Obscure Hit",
            igdb_record("Obscure Hit", 70, json!({})),
        ),
    ]);
    let igdb = no_igdb();
    let s = gmr_service(&t, &igdb, &gmr_ok());
    kick(&s).await;
    assert_matches(
        t.library.score("found"),
        json!({ "source": "gmr", "score": 96, "gmrAt": iso(NOW) }),
    );
    assert_matches(
        t.library.score("kept"),
        json!({
            "source": "igdb",
            "score": 70,
            "updatedAt": iso(NOW - 3 * RATING_REFRESH_MS),
            "gmrAt": iso(NOW),
            "gmrOnce": true
        }),
    );
    assert_eq!(igdb.count(), 0);
    t.library.take_applied();
    kick(&s).await;
    assert_eq!(t.library.take_applied(), 0);
}

#[tokio::test]
async fn keeps_a_game_mag_ratings_score_static_refresh_and_refresh_all_read_it_again() {
    let t = setup(vec![rom_scored(
        "smw",
        SMW,
        gmr_record("title:Super Mario World", 50, 1, &two_months_ago()),
    )]);
    let gmr = gmr_ok();
    let s = gmr_service(&t, &no_igdb(), &gmr);
    kick(&s).await;
    assert_eq!(t.library.rec("smw").score, Some(50.0));
    assert_eq!(gmr.count(), 0);
    refresh(&s, &["smw"]).await;
    assert_matches(
        t.library.score("smw"),
        json!({ "source": "gmr", "score": 96, "gmrAt": iso(NOW) }),
    );
    assert_eq!(t.library.rec("smw").refresh_at, None);
    t.library.edit("smw", |g| {
        g.metadata.review_score.as_mut().unwrap().score = Some(40.0)
    });
    t.set_now(NOW + 60_000);
    refresh_all(&s).await;
    assert_matches(
        t.library.score("smw"),
        json!({ "source": "gmr", "score": 96, "gmrAt": iso(NOW + 60_000) }),
    );
}

#[tokio::test]
async fn drops_a_game_mag_ratings_score_its_refresh_no_longer_finds_a_new_title_igdb_else_a_miss() {
    let scored = |id: &str, title: &str| {
        let via = format!("title:{title}");
        rom_scored(id, title, gmr_record(&via, 80, 3, &two_months_ago()))
    };
    let t = setup(vec![
        scored("lost", "Lost Game"),
        scored("moved", "Moved Game"),
    ]);
    let igdb = fake_igdb(json!({ "search": {
        "Moved Game": [{ "id": 8, "name": "Moved Game", "rating": 75, "rating_count": 3 }]
    } }));
    let s = gmr_service(&t, &igdb, &gmr_ok());
    refresh(&s, &["lost", "moved"]).await;
    // Another game's score is worse than none.
    assert_matches(
        t.library.score("lost"),
        json!({ "missedAt": iso(NOW), "gmrAt": iso(NOW) }),
    );
    let lost = t.library.rec("lost");
    assert_eq!(
        (lost.score, lost.source, lost.refresh_at),
        (None, None, None)
    );
    assert_matches(
        t.library.score("moved"),
        json!({ "source": "igdb", "score": 75, "gmrAt": iso(NOW) }),
    );
}

#[tokio::test]
async fn drops_a_game_mag_ratings_score_after_the_users_new_title_no_longer_matches_also_with_igdb_off(
) {
    // Matched by its old title; the user then set the real one, which GMR does not have.
    let via = "title:Super Mario World|no-igdb";
    let t = setup(vec![rom_with(
        "fixed",
        SMW,
        json!({ "user": { "titleOverride": "Contra Force" } }),
        json!({ "reviewScore": gmr_record(via, 96, 8, &two_months_ago()) }),
    )]);
    t.settings.igdb("", "");
    let igdb = no_igdb();
    let s = gmr_service(&t, &igdb, &gmr_ok());
    refresh(&s, &["fixed"]).await;
    assert_eq!(t.library.rec("fixed").score, None);
    assert_eq!(t.library.rec("fixed").source, None);
    assert_matches(
        t.library.score("fixed"),
        json!({ "missedAt": iso(NOW), "gmrAt": iso(NOW) }),
    );
    assert_eq!(igdb.count(), 0);
}

#[tokio::test]
async fn never_lets_igdb_replace_a_game_mag_ratings_score_on_a_refresh_while_the_data_cannot_be_read(
) {
    let old = two_months_ago();
    let t = setup(vec![rom_scored(
        "smw",
        SMW,
        gmr_record("title:Super Mario World", 95, 8, &old),
    )]);
    let igdb = igdb_smw();
    let down = gmr_service(&t, &igdb, &gmr_down());
    refresh(&down, &["smw"]).await;
    assert_eq!(igdb.count(), 0);
    // The Refresh still waits for Game Mag Ratings.
    assert_matches(
        t.library.score("smw"),
        json!({ "source": "gmr", "score": 95, "gmrAt": old, "refreshAt": iso(NOW) }),
    );
    let up = gmr_service(&t, &igdb, &gmr_ok());
    kick(&up).await;
    assert_matches(
        t.library.score("smw"),
        json!({ "source": "gmr", "score": 96, "gmrAt": iso(NOW) }),
    );
    assert_eq!(igdb.count(), 0);
}

#[tokio::test]
async fn asks_game_mag_ratings_again_after_a_refresh_igdb_answered_while_its_data_could_not_be_read(
) {
    // An IGDB score whose GMR lookup missed back then (GMR has the game now).
    let t = setup(vec![rom_scored(
        "smw",
        SMW,
        igdb_record(SMW, 80, json!({ "gmrAt": two_months_ago() })),
    )]);
    let igdb = igdb_smw();
    let down = gmr_service(&t, &igdb, &gmr_down());
    refresh(&down, &["smw"]).await;
    assert_matches(
        t.library.score("smw"),
        json!({ "source": "igdb", "score": 88 }),
    );
    // Not marked as asked: GMR comes next time.
    assert_eq!(t.library.rec("smw").gmr_at, None);
    let up = gmr_service(&t, &igdb, &gmr_ok());
    kick(&up).await;
    assert_matches(
        t.library.score("smw"),
        json!({ "source": "gmr", "score": 96, "gmrAt": iso(NOW) }),
    );
}

#[tokio::test]
async fn asks_game_mag_ratings_again_after_a_month_about_a_new_game_igdb_scored_not_about_the_old_ones_one_lookup(
) {
    let at = iso(NOW - 10 * DAY);
    let t = setup(vec![
        // A new ROM game: GMR missed, IGDB scored it. Its row is in GMR's data now.
        rom_scored("fresh", SMW, igdb_record(SMW, 80, json!({ "gmrAt": at }))),
        // An IGDB score from before GMR was used, whose one lookup missed.
        rom_scored(
            "once",
            "Chrono Trigger",
            igdb_record(
                "Chrono Trigger",
                85,
                json!({ "gmrAt": at, "gmrOnce": true }),
            ),
        ),
    ]);
    let gmr = gmr_ok();
    let igdb = no_igdb();
    let s = gmr_service(&t, &igdb, &gmr);
    kick(&s).await;
    assert_eq!(gmr.count(), 0);
    let later = NOW + 21 * DAY;
    t.set_now(later);
    kick(&s).await;
    assert_eq!(gmr.count(), 1);
    assert_matches(
        t.library.score("fresh"),
        json!({ "source": "gmr", "score": 96, "gmrAt": iso(later) }),
    );
    assert_matches(
        t.library.score("once"),
        json!({ "source": "igdb", "score": 85, "gmrAt": at }),
    );
    assert_eq!(igdb.count(), 0);
}

#[tokio::test]
async fn asks_game_mag_ratings_again_about_a_miss_after_a_month_not_before() {
    let at = iso(NOW - 10 * DAY);
    let t = setup(vec![rom_scored(
        "miss",
        "Obscure Miss",
        json!({ "via": "title:Obscure Miss", "missedAt": at, "gmrAt": at }),
    )]);
    let gmr = gmr_ok();
    let s = gmr_service(&t, &no_igdb(), &gmr);
    kick(&s).await;
    assert_eq!(gmr.count(), 0);
    let later = NOW + 21 * DAY;
    t.set_now(later);
    kick(&s).await;
    assert_eq!(gmr.count(), 1);
    assert_matches(
        t.library.score("miss"),
        json!({ "missedAt": iso(later), "gmrAt": iso(later) }),
    );
}

#[tokio::test]
async fn leaves_nothing_marked_when_the_data_cannot_be_read_game_mag_ratings_one_lookup_comes_later(
) {
    let waiting = igdb_record("Chrono Trigger", 85, json!({}));
    let t = setup(vec![
        rom("smw", SMW),
        rom_scored("waiting", "Chrono Trigger", waiting.clone()),
    ]);
    let igdb = igdb_smw();
    let reports = Reports::default();
    let on_report = reporting(&reports);
    let down = service_with(&t, &no_steam(), &igdb, |deps| {
        deps.gmr = Some(gmr_down());
        on_report(deps);
    });
    kick(&down).await;
    assert_matches(
        t.library.score("smw"),
        json!({ "source": "igdb", "score": 88 }),
    );
    assert_eq!(t.library.rec("smw").gmr_at, None);
    // Due only for Game Mag Ratings: neither written nor sent to IGDB.
    assert_eq!(json_of(&t.library.rec("waiting")), waiting);
    assert_eq!(igdb.count(), 1);
    {
        let reports = reports.lock();
        assert_eq!(
            (reports[0].stage, reports[0].total),
            (RatingsProgressStage::Gmr, 2)
        );
        assert!(reports.iter().any(|p| p.total == 1));
    }

    let up = gmr_service(&t, &igdb, &gmr_ok());
    kick(&up).await;
    assert_matches(
        t.library.score("smw"),
        json!({ "source": "gmr", "score": 96, "gmrAt": iso(NOW) }),
    );
    assert_matches(
        t.library.score("waiting"),
        json!({ "source": "gmr", "score": 92 }),
    );
    assert_eq!(igdb.count(), 1);
}

#[tokio::test]
async fn never_looks_up_a_users_own_score_nor_a_new_rom_game_before_its_release_year_is_known() {
    let t = setup(vec![
        rom_with(
            "edited",
            SMW,
            json!({ "user": { "metadataEdits": { "reviewScore": { "score": 55 } } } }),
            json!({}),
        ),
        rom_with(
            "pending",
            "Chrono Trigger",
            json!({ "metadataStatus": "pending" }),
            json!({}),
        ),
    ]);
    let igdb = no_igdb();
    let gmr = gmr_ok();
    let s = gmr_service(&t, &igdb, &gmr);
    kick(&s).await;
    assert_eq!(gmr.count(), 0);
    assert_eq!(igdb.count(), 0);
    assert_eq!(t.library.score("edited"), None);
    assert_eq!(t.library.score("pending"), None);
    t.library.edit("pending", |g| {
        g.metadata.release_date = Some("1995-03-11".to_string())
    });
    kick(&s).await;
    assert_matches(
        t.library.score("pending"),
        json!({ "source": "gmr", "score": 92 }),
    );
    assert_eq!(t.library.score("edited"), None);
}

#[tokio::test]
async fn works_while_igdb_is_not_set_up() {
    let old = two_months_ago();
    let t = setup(vec![
        rom("smw", SMW),
        rom("miss", "Obscure Miss"),
        rom_scored(
            "asked",
            "Lost Game",
            json!({
                "source": "gmr",
                "score": 70,
                "via": "title:Lost Game|no-igdb",
                "gmrAt": old,
                "updatedAt": old,
                "refreshAt": iso(NOW - 1000)
            }),
        ),
    ]);
    t.settings.igdb("", "");
    let igdb = no_igdb();
    let s = gmr_service(&t, &igdb, &gmr_ok());
    kick(&s).await;
    assert_matches(
        t.library.score("smw"),
        json!({ "source": "gmr", "score": 96 }),
    );
    let miss = json!({ "missedAt": iso(NOW), "gmrAt": iso(NOW) });
    assert_matches(t.library.score("miss"), miss.clone());
    // Lost Game is not in GMR's data: its old score is no longer the game's (a miss, IGDB not asked).
    assert_matches(t.library.score("asked"), miss);
    assert_eq!(t.library.rec("asked").score, None);
    assert_eq!(igdb.count(), 0);
    t.library.take_applied();
    kick(&s).await;
    assert_eq!(t.library.take_applied(), 0);
}

#[tokio::test]
async fn leaves_steam_games_to_steam_without_reading_the_data() {
    let t = setup(vec![steam_game("portal", "620")]);
    let gmr = gmr_ok();
    let steam = fake_steam([(620, steam_summary(95.0, 300))]);
    let s = service_with(&t, &steam, &no_igdb(), |deps| deps.gmr = Some(gmr.clone()));
    kick(&s).await;
    assert_matches(
        t.library.score("portal"),
        json!({ "source": "steam", "score": 95 }),
    );
    assert_eq!(t.library.rec("portal").gmr_at, None);
    assert_eq!(gmr.count(), 0);
}

#[test]
fn reads_the_due_state_gmr_due() {
    let mut smw = rom_scored("smw", SMW, igdb_record(SMW, 80, json!({})));
    assert!(gmr_due(&smw, NOW, None));
    smw.metadata.review_score.as_mut().unwrap().gmr_at = Some(iso(NOW - 1000));
    assert!(!gmr_due(&smw, NOW, None));
    assert!(gmr_due(&smw, NOW, NOW));
    let pc = rom_with(
        "pc",
        "Portal",
        json!({ "platformId": "windows" }),
        json!({}),
    );
    assert!(!gmr_due(&pc, NOW, None));
}
