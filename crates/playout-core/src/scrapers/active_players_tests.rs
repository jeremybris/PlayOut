// Never the network: every test injects its own SteamCharts reader (the TS test also replaced the module's default).
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{Game, GameMetadata, GameMetadataCurrentPlayers};
use serde_json::{json, Value};

use super::active_players::{
    create_active_players, ActivePlayersApplyOptions, ActivePlayersDeps, ActivePlayersLibrary,
    ActivePlayersService, ActivePlayersUpdate, FetchChart, ACTIVE_PLAYERS_MAX_FAILURES,
    ACTIVE_PLAYERS_STALE_MS, ACTIVE_PLAYERS_TTL_MS, ACTIVE_PLAYERS_UNTRACKED_TTL_MS,
};
use super::steamcharts::{ChartAnswer, ChartPlayers};
use crate::logger::{create_logger, Logger};

const HOUR: i64 = 60 * 60 * 1000;

/// `Date.parse('2026-11-25T12:00:00.000Z')`.
fn now0() -> i64 {
    DateTime::parse_from_rfc3339("2026-11-25T12:00:00.000Z")
        .expect("a valid date")
        .timestamp_millis()
}

fn iso(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .expect("a valid time")
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn players(count: i64, updated_at: i64) -> GameMetadataCurrentPlayers {
    GameMetadataCurrentPlayers {
        count,
        updated_at: iso(updated_at),
    }
}

fn game_of(
    id: &str,
    source: &str,
    external_id: &str,
    extra: Value,
    metadata: GameMetadata,
) -> Game {
    let mut game: Game = serde_json::from_value(json!({
        "id": id,
        "source": source,
        "externalId": external_id,
        "platformId": "steam",
        "title": id,
        "sortTitle": id,
        "installed": true,
        "launch": { "kind": "uri", "uri": "about:blank" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-11-02T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {},
        "extra": extra
    }))
    .expect("a valid game record");
    game.metadata = metadata;
    game
}

fn steam_game(id: &str, app_id: i64, metadata: GameMetadata) -> Game {
    game_of(id, "steam", &app_id.to_string(), json!({}), metadata)
}

fn plain(id: &str, app_id: i64) -> Game {
    steam_game(id, app_id, GameMetadata::default())
}

struct ApplyCall {
    options: ActivePlayersApplyOptions,
}

#[derive(Default)]
struct FakeLibrary {
    by_id: Mutex<IndexMap<String, Game>>,
    calls: Mutex<Vec<ApplyCall>>,
}

impl FakeLibrary {
    fn game(&self, id: &str) -> Game {
        self.by_id.lock().get(id).cloned().expect("the game")
    }

    fn apply_calls(&self) -> usize {
        self.calls.lock().len()
    }
}

impl ActivePlayersLibrary for FakeLibrary {
    fn games(&self) -> Vec<Game> {
        self.by_id.lock().values().cloned().collect()
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        self.by_id.lock().get(id).cloned()
    }

    fn apply_metadata(
        &self,
        id: &str,
        update: ActivePlayersUpdate,
        options: ActivePlayersApplyOptions,
    ) {
        self.calls.lock().push(ApplyCall { options });
        let mut by_id = self.by_id.lock();
        let game = by_id.get_mut(id).expect("the game");
        // `game.metadata = { ...game.metadata, ...update.metadata }`: the fields the update has replace the game's.
        let mut merged = serde_json::to_value(&game.metadata).expect("metadata as JSON");
        let patch = serde_json::to_value(update.metadata.unwrap_or_default()).expect("patch");
        if let (Some(target), Some(patch)) = (merged.as_object_mut(), patch.as_object()) {
            for (key, value) in patch {
                target.insert(key.clone(), value.clone());
            }
        }
        game.metadata = serde_json::from_value(merged).expect("merged metadata");
    }
}

/// The test's clock (vitest's fake timers with `vi.setSystemTime`): it moves with the paused tokio clock.
struct Clock {
    base: AtomicI64,
    start: tokio::time::Instant,
}

impl Clock {
    fn new(at: i64) -> Arc<Self> {
        Arc::new(Clock {
            base: AtomicI64::new(at),
            start: tokio::time::Instant::now(),
        })
    }

    fn elapsed(&self) -> i64 {
        self.start.elapsed().as_millis() as i64
    }

    fn now(&self) -> i64 {
        self.base.load(Ordering::SeqCst) + self.elapsed()
    }

    fn set_system_time(&self, at: i64) {
        self.base.store(at - self.elapsed(), Ordering::SeqCst);
    }
}

type Answer = Option<ChartAnswer>;

struct Setup {
    service: ActivePlayersService,
    library: Arc<FakeLibrary>,
    on_changed: Arc<Mutex<Vec<Vec<String>>>>,
    fetch_calls: Arc<Mutex<Vec<i64>>>,
    clock: Arc<Clock>,
}

impl Setup {
    fn fetched(&self) -> Vec<i64> {
        self.fetch_calls.lock().clone()
    }

    fn fetched_sorted(&self) -> Vec<i64> {
        let mut calls = self.fetched();
        calls.sort_unstable();
        calls
    }

    fn fetch_count(&self) -> usize {
        self.fetch_calls.lock().len()
    }
}

fn setup_with(
    games: Vec<Game>,
    log: Logger,
    fetch_chart: impl Fn(i64) -> BoxFuture<'static, Answer> + Send + Sync + 'static,
) -> Setup {
    let library = Arc::new(FakeLibrary::default());
    {
        let mut by_id = library.by_id.lock();
        for game in games {
            by_id.insert(game.id.clone(), game);
        }
    }
    let on_changed: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let fetch_calls: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(Vec::new()));
    let clock = Clock::new(now0());
    let fetch: FetchChart = {
        let fetch_calls = fetch_calls.clone();
        Arc::new(move |app_id| {
            fetch_calls.lock().push(app_id);
            fetch_chart(app_id)
        })
    };
    let service = create_active_players(ActivePlayersDeps {
        library: library.clone(),
        on_changed: {
            let on_changed = on_changed.clone();
            Arc::new(move |ids| on_changed.lock().push(ids))
        },
        log,
        fetch_chart: Some(fetch),
        now: Some({
            let clock = clock.clone();
            Arc::new(move || clock.now())
        }),
        batch_interval_ms: Some(1000),
        max_failures: None,
    });
    Setup {
        service,
        library,
        on_changed,
        fetch_calls,
        clock,
    }
}

fn setup(games: Vec<Game>, fetch_chart: impl Fn(i64) -> Answer + Send + Sync + 'static) -> Setup {
    setup_with(games, Logger::silent(), move |app_id| {
        futures::future::ready(fetch_chart(app_id)).boxed()
    })
}

fn chart(current: i64, at: i64, peak: i64) -> Answer {
    Some(ChartAnswer::Players(ChartPlayers {
        current: Some(current),
        at: Some(iso(at)),
        peak,
    }))
}

fn untracked() -> Answer {
    Some(ChartAnswer::Untracked)
}

/// `vi.advanceTimersByTimeAsync(ms)`: move the paused clock on and let what came due run.
async fn advance(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

/// Counts the warnings logged on this thread while it lives (`log.warn` as a mock).
struct WarnCounter {
    warnings: Arc<AtomicUsize>,
}

impl tracing::Subscriber for WarnCounter {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == tracing::Level::WARN {
            self.warnings.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

// describe('createActivePlayers')

#[tokio::test(start_paused = true)]
async fn reads_each_steam_app_id_once_and_writes_the_count_its_time_and_the_peak_to_every_game_of_it(
) {
    let now = now0();
    let point_at = now - HOUR;
    let games = vec![
        plain("steam:730", 730),
        // Another store's copy of the same Steam game.
        game_of(
            "epic:cs",
            "epic",
            "cs",
            json!({ "steamAppId": "730" }),
            GameMetadata::default(),
        ),
        steam_game(
            "steam:620",
            620,
            GameMetadata {
                peak_players: Some(players(9000, now - 48 * HOUR)),
                ..Default::default()
            },
        ),
        game_of("rom:1", "rom", "x", json!({}), GameMetadata::default()),
    ];
    let s = setup(games, move |app_id| {
        if app_id == 730 {
            chart(500_000, point_at, 1_800_000)
        } else {
            chart(40, point_at, 6000)
        }
    });
    s.service.refresh().await;
    assert_eq!(s.fetched_sorted(), vec![620, 730]);
    assert_eq!(
        s.library.game("steam:730").metadata.current_players,
        Some(players(500_000, point_at))
    );
    assert_eq!(
        s.library
            .game("epic:cs")
            .metadata
            .current_players
            .map(|p| p.count),
        Some(500_000)
    );
    assert_eq!(
        s.library.game("steam:730").metadata.peak_players,
        Some(players(1_800_000, now))
    );
    // The stored peak is higher than SteamCharts' history: kept.
    assert_eq!(
        s.library
            .game("steam:620")
            .metadata
            .peak_players
            .map(|p| p.count),
        Some(9000)
    );
    assert_eq!(s.library.game("rom:1").metadata.current_players, None);
    // Written quietly: announced in batches.
    assert!(s.library.apply_calls() > 0);
    for call in s.library.calls.lock().iter() {
        assert_eq!(
            call.options,
            ActivePlayersApplyOptions {
                overwrite: Some(true),
                quiet: Some(true)
            }
        );
    }
}

#[tokio::test(start_paused = true)]
async fn skips_counts_younger_than_six_hours_and_asks_again_after() {
    let now = now0();
    let games = vec![
        steam_game(
            "steam:1",
            1,
            GameMetadata {
                current_players: Some(players(5, now - ACTIVE_PLAYERS_TTL_MS + HOUR)),
                ..Default::default()
            },
        ),
        steam_game(
            "steam:2",
            2,
            GameMetadata {
                current_players: Some(players(5, now - ACTIVE_PLAYERS_TTL_MS - 1)),
                ..Default::default()
            },
        ),
    ];
    let s = setup(games, move |_| chart(7, now, 7));
    s.service.refresh().await;
    assert_eq!(s.fetched(), vec![2]);
}

#[tokio::test(start_paused = true)]
async fn keeps_a_newer_count_from_steam_over_an_older_steamcharts_point() {
    let steam_at = now0() - 7 * HOUR;
    let games = vec![steam_game(
        "steam:1",
        1,
        GameMetadata {
            current_players: Some(players(99, steam_at)),
            ..Default::default()
        },
    )];
    let s = setup(games, move |_| chart(7, steam_at - HOUR, 120));
    s.service.refresh().await;
    assert_eq!(
        s.library.game("steam:1").metadata.current_players,
        Some(players(99, steam_at))
    );
    assert_eq!(
        s.library
            .game("steam:1")
            .metadata
            .peak_players
            .map(|p| p.count),
        Some(120)
    );
}

#[tokio::test(start_paused = true)]
async fn does_not_ask_about_untracked_games_again_within_the_day() {
    let now = now0();
    let games = vec![
        plain("steam:1", 1),
        steam_game(
            "steam:2",
            2,
            GameMetadata {
                peak_players: Some(players(0, now - HOUR)),
                ..Default::default()
            },
        ),
        steam_game(
            "steam:3",
            3,
            GameMetadata {
                peak_players: Some(players(0, now - 25 * HOUR)),
                ..Default::default()
            },
        ),
    ];
    let s = setup(games, |_| untracked());
    s.service.refresh().await;
    // steam:2 was marked within the day (here or by the game page's SteamCharts 404).
    assert_eq!(s.fetched_sorted(), vec![1, 3]);
    assert_eq!(
        s.library.game("steam:1").metadata.peak_players,
        Some(players(0, now))
    );
    assert_eq!(s.library.game("steam:1").metadata.current_players, None);
    s.service.refresh().await;
    assert_eq!(s.fetch_count(), 2);
    s.clock
        .set_system_time(now + ACTIVE_PLAYERS_UNTRACKED_TTL_MS + 1);
    s.service.refresh().await;
    assert_eq!(s.fetch_count(), 5);
}

#[tokio::test(start_paused = true)]
async fn remembers_an_untracked_game_with_a_recorded_peak_in_memory() {
    let games = vec![steam_game(
        "steam:1",
        1,
        GameMetadata {
            peak_players: Some(players(50, now0() - 48 * HOUR)),
            ..Default::default()
        },
    )];
    let s = setup(games, |_| untracked());
    s.service.refresh().await;
    assert_eq!(
        s.library
            .game("steam:1")
            .metadata
            .peak_players
            .map(|p| p.count),
        Some(50)
    );
    s.service.refresh().await;
    assert_eq!(s.fetch_count(), 1);
}

#[tokio::test(start_paused = true)]
async fn does_not_ask_about_an_app_id_again_within_six_hours_even_when_nothing_was_written() {
    // Steam's own count is newer than SteamCharts' point: nothing new for the players online now.
    let now = now0();
    let steam_at = now - 7 * HOUR;
    let games = vec![steam_game(
        "steam:1",
        1,
        GameMetadata {
            current_players: Some(players(99, steam_at)),
            ..Default::default()
        },
    )];
    let s = setup(games, move |_| chart(7, steam_at - HOUR, 120));
    s.service.refresh().await;
    s.service.refresh().await;
    assert_eq!(s.fetch_count(), 1);
    s.clock.set_system_time(now + ACTIVE_PLAYERS_TTL_MS + 1);
    s.service.refresh().await;
    assert_eq!(s.fetch_count(), 2);
}

#[tokio::test(start_paused = true)]
async fn does_not_write_a_stale_last_point_as_the_players_online_now_and_waits_a_day_to_ask_again()
{
    let now = now0();
    let point_at = now - ACTIVE_PLAYERS_STALE_MS - HOUR;
    let games = vec![plain("steam:1", 1)];
    let s = setup(games, move |_| chart(1234, point_at, 5000));
    s.service.refresh().await;
    assert_eq!(s.library.game("steam:1").metadata.current_players, None);
    assert_eq!(
        s.library
            .game("steam:1")
            .metadata
            .peak_players
            .map(|p| p.count),
        Some(5000)
    );
    s.clock.set_system_time(now + ACTIVE_PLAYERS_TTL_MS + 1);
    s.service.refresh().await;
    assert_eq!(s.fetch_count(), 1);
    s.clock
        .set_system_time(now + ACTIVE_PLAYERS_UNTRACKED_TTL_MS + 1);
    s.service.refresh().await;
    assert_eq!(s.fetch_count(), 2);
}

#[tokio::test(start_paused = true)]
async fn keeps_the_six_hour_refresh_of_a_tracked_game_whose_whole_history_is_0() {
    let now = now0();
    let games = vec![steam_game(
        "steam:1",
        1,
        GameMetadata {
            current_players: Some(players(0, now - 7 * HOUR)),
            peak_players: Some(players(0, now - HOUR)),
            ..Default::default()
        },
    )];
    let s = setup(games, move |_| chart(0, now - HOUR, 0));
    s.service.refresh().await;
    assert_eq!(s.fetch_count(), 1);
    assert_eq!(
        s.library.game("steam:1").metadata.current_players,
        Some(players(0, now - HOUR))
    );
}

#[tokio::test(start_paused = true)]
async fn runs_once_at_a_time() {
    let now = now0();
    let games = vec![plain("steam:1", 1), plain("steam:2", 2)];
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let s = setup_with(games, Logger::silent(), {
        let gate = gate.clone();
        move |_| {
            let gate = gate.clone();
            async move {
                let _permit = gate.acquire().await;
                chart(1, now, 1)
            }
            .boxed()
        }
    });
    let first = s.service.refresh();
    let second = s.service.refresh();
    assert!(second.ptr_eq(&first));
    // release()
    gate.add_permits(16);
    first.await;
    assert_eq!(s.fetch_count(), 2);
}

#[tokio::test(start_paused = true)]
async fn gives_up_after_repeated_failures_and_logs_once() {
    let warnings = Arc::new(AtomicUsize::new(0));
    let _guard = tracing::subscriber::set_default(WarnCounter {
        warnings: warnings.clone(),
    });
    let games: Vec<Game> = (1..=6).map(|i| plain(&format!("steam:{i}"), i)).collect();
    let s = setup_with(games, create_logger("active-players-test"), |_| {
        futures::future::ready(None).boxed()
    });
    s.service.refresh().await;
    assert_eq!(s.fetch_count(), ACTIVE_PLAYERS_MAX_FAILURES as usize);
    assert_eq!(warnings.load(Ordering::SeqCst), 1);
    assert_eq!(s.library.apply_calls(), 0);
    // A later request tries again.
    s.service.refresh().await;
    assert_eq!(s.fetch_count(), 2 * ACTIVE_PLAYERS_MAX_FAILURES as usize);
}

#[tokio::test(start_paused = true)]
async fn announces_the_written_games_in_batches_and_the_rest_when_the_run_ends() {
    let now = now0();
    let games: Vec<Game> = (1..=4).map(|i| plain(&format!("steam:{i}"), i)).collect();
    let s = setup_with(games, Logger::silent(), move |_| {
        async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            chart(3, now, 3)
        }
        .boxed()
    });
    let run = s.service.refresh();
    advance(600).await;
    assert!(s.on_changed.lock().is_empty());
    // The first write's batch goes out a second later, with every game written by then.
    advance(1000).await;
    assert_eq!(s.on_changed.lock().len(), 1);
    assert_eq!(s.on_changed.lock()[0].len(), 2);
    advance(5000).await;
    run.await;
    let mut announced: Vec<String> = s.on_changed.lock().iter().flatten().cloned().collect();
    announced.sort();
    assert_eq!(announced, vec!["steam:1", "steam:2", "steam:3", "steam:4"]);
    assert!(s.on_changed.lock().len() < 4);
}

#[tokio::test(start_paused = true)]
async fn stops_cleanly_when_disposed() {
    let now = now0();
    let games = vec![plain("steam:1", 1), plain("steam:2", 2)];
    let service_slot: Arc<Mutex<Option<ActivePlayersService>>> = Arc::new(Mutex::new(None));
    let s = setup(games, {
        let service_slot = service_slot.clone();
        move |_| {
            if let Some(service) = service_slot.lock().as_ref() {
                service.dispose();
            }
            chart(1, now, 1)
        }
    });
    *service_slot.lock() = Some(s.service.clone());
    s.service.refresh().await;
    assert_eq!(s.fetch_count(), 1);
    assert_eq!(s.library.apply_calls(), 0);
    s.service.refresh().await;
    assert_eq!(s.fetch_count(), 1);
}
