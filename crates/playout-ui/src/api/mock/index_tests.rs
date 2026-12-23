//! PORT-NOTE: the original stubbed `localStorage` and silenced `console.info` around every test; there is nothing to
//! stub here (each `ui_test` window is its own, with its own storage). Its clock is always the paused one
//! (`vi.useFakeTimers()`). `run(ms, call)` is "start the call, let `ms` pass, await it".

use std::cell::Cell;
use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::DateTime;
use parking_lot::Mutex;
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};

use playout_shared::api::{
    on_event, AddManualGameInput, ApiMethod, ApiResult, ChooseFileOptions, CustomMediaKind,
    FileFilter, LaunchGameOptions, PlayOutApi, RunningGame, API_METHODS,
};
use playout_shared::defaults::default_settings;
use playout_shared::metadata_edit::{ControllerSupport, ControlsEdit, MetadataEdit, VrSupport};
use playout_shared::types::{
    AccountStatus, EmulatorSetupItemState, EmulatorSetupProgress, EmulatorSetupProgressStage, Game,
    GameDetails, GameMedia, GameMetadataStatus, GameUserPatch, HltbProgress, HltbProgressSource,
    ImportOwnedResultSource, InstallProgress, InstallQueueEntry, InstallQueueEntryState,
    InstallResult, InstallState, LaunchErrorKind, LaunchOptionSource, LaunchResult, LaunchSpec,
    MediaKind, MetadataCandidate, PlayOutEvent, PlayOutEventName, PowerMode, ScanProgressPhase,
    ScraperId, SettingsPatch, SourceId, SteamDlcResult, StoreSourceId, TrackingSpec,
};

use super::data::ROMS_ROOT;
use super::overlay_tests::{mock, record, Api};
use super::streaming::{
    MOCK_HOST_ID, MOCK_HOST_ROM_ID, MOCK_STREAMING_PIN, ROM_DOWNLOAD_MS, STREAM_MS,
};
use super::test_types::{ScanProgress, SessionEndedPayload};
use super::{
    local_storage_get, local_storage_set, owned_games, read_mock_flags, MockFlags,
    EMULATOR_MISSING_GAME_ID, HLTB_MOCK_STEP_MS, INSTALLING_SCREEN_PERCENT, INSTALL_MS,
    LARGE_LIBRARY_COUNT, MOCK_BASE_DATE, MOCK_DISPLAY_NAMES, MOCK_SETTINGS_KEY, ROM_SEED_PERCENT,
    UBISOFT_REASON,
};
use crate::rt;
use crate::testing::{advance, ui_test};

/// `const seen = []; api.on(event, (p) => seen.push(pick))`.
macro_rules! listen {
    ($api:expr, $event:ident, |$payload:ident| $pick:expr) => {
        record($api, PlayOutEventName::$event, |event| match event {
            PlayOutEvent::$event($payload) => Some($pick),
            _ => None,
        })
    };
}

/// Same scheme as the core's util/ids.rs make_game_id for ROM games.
fn rom_id(system_id: &str, relative_path: &str) -> String {
    let hash = Sha1::digest(relative_path.replace('\\', "/").as_bytes());
    let hash = URL_SAFE_NO_PAD.encode(hash);
    format!("rom:{system_id}:{}", &hash[..16])
}

const DAY: i64 = 86_400_000;

// ---------------------------------------------------------------------------
// expect(..)
// ---------------------------------------------------------------------------

/// Where `actual` is not what `expected` says: every field `expected` names, the ones it does not name are free.
fn mismatch(actual: &Value, expected: &Value, path: &str) -> Option<String> {
    let differs = || Some(format!("{path}: expected {expected}, got {actual}"));
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => {
            expected.iter().find_map(|(key, value)| {
                let path = format!("{path}.{key}");
                match actual.get(key) {
                    Some(actual) => mismatch(actual, value, &path),
                    None => Some(format!("{path}: expected {value}, but it is absent")),
                }
            })
        }
        (Value::Array(actual), Value::Array(expected)) if actual.len() == expected.len() => actual
            .iter()
            .zip(expected)
            .enumerate()
            .find_map(|(i, (a, e))| mismatch(a, e, &format!("{path}[{i}]"))),
        (Value::Number(a), Value::Number(e)) if a.as_f64() == e.as_f64() => None,
        _ if actual == expected => None,
        _ => differs(),
    }
}

/// `expect(actual).toMatchObject(expected)`, on the wire shape.
#[track_caller]
fn assert_match(actual: &(impl Serialize + ?Sized), expected: Value) {
    let actual = serde_json::to_value(actual).unwrap();
    if let Some(why) = mismatch(&actual, &expected, "value") {
        panic!("{why}\nin {actual:#}");
    }
}

/// `expect(text).toMatch(/pattern/)`.
#[track_caller]
fn assert_text(text: &str, pattern: &str) {
    assert!(
        Regex::new(pattern).unwrap().is_match(text),
        "{text:?} does not match /{pattern}/"
    );
}

/// `await expect(call).rejects.toThrow(/pattern/)`.
#[track_caller]
fn assert_rejects<T>(result: ApiResult<T>, pattern: &str) {
    match result {
        Ok(_) => panic!("expected an error matching /{pattern}/"),
        Err(err) => assert_text(err.message(), pattern),
    }
}

// ---------------------------------------------------------------------------
// Calls
// ---------------------------------------------------------------------------

/// Start `call`, let `ms` milliseconds pass, and give its result.
async fn run<T>(ms: u64, call: impl Future<Output = ApiResult<T>>) -> ApiResult<T> {
    futures::join!(call, advance(ms)).0
}

async fn games(api: &Api) -> Vec<Game> {
    api.get_library().await.unwrap().games
}

async fn game(api: &Api, id: &str) -> Game {
    api.get_game(id).await.unwrap().expect("the game")
}

async fn remote_games(api: &Api) -> Vec<Game> {
    api.get_remote_library().await.unwrap().games
}

/// The owned games that are not installed, in the library's order.
async fn owned_not_installed(api: &Api) -> Vec<Game> {
    let mut list = games(api).await;
    list.retain(|g| g.owned == Some(true) && !g.installed);
    list
}

/// The paired host's ROM game.
async fn remote_rom(api: &Api) -> Game {
    let list = remote_games(api).await;
    list.into_iter()
        .find(|g| g.source == SourceId::Rom)
        .unwrap()
}

async fn install(api: &Api, id: &str) -> InstallResult {
    api.install_game(id).await.unwrap()
}

const INSTALL_OK: InstallResult = InstallResult {
    ok: true,
    error: None,
    queued: None,
};

fn queued(place: i64) -> InstallResult {
    InstallResult {
        queued: Some(place),
        ..INSTALL_OK
    }
}

async fn queue(api: &Api) -> Vec<InstallQueueEntry> {
    api.get_install_queue().await.unwrap()
}

async fn queue_ids(api: &Api) -> Vec<String> {
    queue(api).await.into_iter().map(|e| e.game_id).collect()
}

/// `queue.map((e) => [e.gameId, e.state])`.
async fn queue_states(api: &Api) -> Vec<(String, InstallQueueEntryState)> {
    let entries = queue(api).await;
    entries.into_iter().map(|e| (e.game_id, e.state)).collect()
}

/// `queue.map((e) => gameId:state[:paused])`.
async fn queue_view(api: &Api) -> Vec<String> {
    let entries = queue(api).await;
    entries
        .iter()
        .map(|e| {
            let paused = if e.paused == Some(true) {
                ":paused"
            } else {
                ""
            };
            format!("{}:{}{paused}", e.game_id, e.state)
        })
        .collect()
}

async fn install_ids(api: &Api) -> Vec<String> {
    let installs = api.get_installs().await.unwrap();
    installs.into_iter().map(|p| p.game_id).collect()
}

/// A settings patch as the renderer writes it.
fn patch(value: Value) -> SettingsPatch {
    serde_json::from_value(value).unwrap()
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|text| text.to_string()).collect()
}

fn ms(iso: &str) -> i64 {
    DateTime::parse_from_rfc3339(iso)
        .unwrap()
        .timestamp_millis()
}

// ---------------------------------------------------------------------------
// mock api
// ---------------------------------------------------------------------------

#[test]
fn saves_shows_and_clears_metadata_edits_like_main() {
    ui_test(async {
        let api = mock("");
        let first = games(&api).await.remove(0);
        let before = api.get_metadata_layers(&first.id).await.unwrap();
        assert_eq!(before.local, MetadataEdit::default());
        let edit = MetadataEdit {
            genres: Some(strings(&["Edited"])),
            title: Some("Edited title".into()),
            ..Default::default()
        };
        let shown = api
            .set_metadata_edit(&first.id, edit.clone(), None)
            .await
            .unwrap();
        assert_eq!(shown.metadata.genres, Some(strings(&["Edited"])));
        assert_eq!(shown.user.title_override.as_deref(), Some("Edited title"));
        assert_eq!(
            game(&api, &first.id).await.metadata.genres,
            Some(strings(&["Edited"]))
        );
        assert_eq!(
            api.get_metadata_layers(&first.id).await.unwrap().local,
            edit
        );
        let cleared = api.clear_metadata_edit(&first.id, None).await.unwrap();
        assert_eq!(cleared.user.title_override, None);
        assert_eq!(cleared.metadata.genres, before.scraped.genres);
    });
}

#[test]
fn saves_a_lightgun_controls_edit_and_reads_it_back_as_its_layer() {
    ui_test(async {
        let api = mock("");
        let first = games(&api).await.remove(0);
        let controls = ControlsEdit {
            controller: ControllerSupport::None,
            vr: VrSupport::None,
            touch: None,
            keyboard: Some(true),
            lightgun: Some(true),
        };
        let edit = MetadataEdit {
            controls: Some(controls.clone()),
            ..Default::default()
        };
        let shown = api.set_metadata_edit(&first.id, edit, None).await.unwrap();
        assert_eq!(
            serde_json::to_value(shown.metadata.steam_tags.unwrap().controls).unwrap(),
            json!({
                "controller": null,
                "vr": null,
                "keyboard": "full",
                "lightgun": "supported",
            })
        );
        let layers = api.get_metadata_layers(&first.id).await.unwrap();
        assert_eq!(layers.local.controls, Some(controls));
    });
}

#[test]
fn returns_the_shown_copy_local_edits_laid_over_from_every_method_that_returns_a_game() {
    ui_test(async {
        let api = mock("");
        // A game of the user's own.
        let input = || AddManualGameInput {
            exe_path: r"C:\Games\Mine\Mine.exe".into(),
            ..Default::default()
        };
        let id = api.add_manual_game(input()).await.unwrap().id;
        let edit = MetadataEdit {
            genres: Some(strings(&["Edited"])),
            description: Some("Mine".into()),
            ..Default::default()
        };
        api.set_metadata_edit(&id, edit, None).await.unwrap();
        // The description is not in the screens' games (as the core sends them): get_game_details has it, edit laid
        // over.
        #[track_caller]
        fn assert_shown(game: Game) {
            assert_eq!(game.metadata.genres, Some(strings(&["Edited"])));
            assert_eq!(game.metadata.description, None);
        }
        assert_eq!(
            api.get_game_details(&id).await.unwrap(),
            Some(GameDetails {
                description: Some("Mine".into()),
                ..Default::default()
            })
        );
        let cover = CustomMediaKind::Cover;
        let art = Some(r"C:\art\cover.png");
        assert_shown(api.set_custom_media(&id, cover, art).await.unwrap());
        assert_shown(api.set_custom_media(&id, cover, None).await.unwrap());
        assert_shown(api.refresh_install_size(&id).await.unwrap().unwrap());
        assert_shown(api.refresh_live_players(&id).await.unwrap().unwrap());
        let candidate = MetadataCandidate {
            scraper: ScraperId::Igdb,
            external_id: "1".into(),
            title: "Match".into(),
            by_id: None,
            alt_titles: None,
            release_date: None,
            platform: None,
            platform_ids: None,
            cover: None,
        };
        assert_shown(api.apply_metadata(&id, candidate).await.unwrap());
        assert_shown(api.add_manual_game(input()).await.unwrap());
    });
}

#[test]
fn refresh_active_players_resolves_without_changing_the_library() {
    ui_test(async {
        let api = mock("");
        let counts = || async {
            let list = games(&api).await;
            list.into_iter()
                .map(|g| (g.id, g.metadata.current_players))
                .collect::<Vec<_>>()
        };
        let before = counts().await;
        assert_eq!(api.refresh_active_players().await, Ok(()));
        assert_eq!(counts().await, before);
    });
}

const HLTB_CLOSING: HltbProgress = HltbProgress {
    done: 0,
    total: 0,
    current: None,
    source: Some(HltbProgressSource::Sort),
};

#[test]
fn refresh_hltb_times_looks_up_the_games_without_times_one_run_at_a_time_with_progress() {
    ui_test(async {
        let api = mock("");
        // `!hltb?.main && !hltb?.solo`: zero hours count as none.
        let has = |hours: Option<f64>| hours.is_some_and(|hours| hours != 0.0);
        let mut untimed = games(&api).await;
        untimed.retain(|g| {
            let hltb = g.metadata.hltb.as_ref();
            !has(hltb.and_then(|h| h.main)) && !has(hltb.and_then(|h| h.solo))
        });
        assert!(!untimed.is_empty());
        let progress = listen!(&api, HltbProgress, |p| p.clone());
        let changed = listen!(&api, LibraryChanged, |p| p
            .game_ids
            .clone()
            .unwrap_or_default());
        // The second call joins the run of the first (TS: the same promise): no game is reported twice.
        let (first, second, ()) = futures::join!(
            api.refresh_hltb_times(),
            api.refresh_hltb_times(),
            advance(HLTB_MOCK_STEP_MS * (untimed.len() as u64 + 2))
        );
        first.unwrap();
        second.unwrap();
        assert_eq!(progress.lock().len(), untimed.len() + 1);
        let started = progress.lock()[0].clone();
        assert_eq!((started.done, started.total), (0, untimed.len() as i64));
        assert_eq!(progress.lock().last(), Some(&HLTB_CLOSING));
        let after = games(&api).await;
        // Every game was looked up: it has times now, or a recorded miss.
        for g in &untimed {
            let found = after.iter().find(|a| a.id == g.id);
            let hltb = found.and_then(|a| a.metadata.hltb.as_ref()).unwrap();
            assert!(hltb.main.is_some() || hltb.missed_at.is_some(), "{}", g.id);
        }
        assert!(changed.lock().iter().flatten().count() > 0);
        // Nothing left: a second run does nothing.
        let count = progress.lock().len();
        api.refresh_hltb_times().await.unwrap();
        assert_eq!(progress.lock().len(), count);
    });
}

#[test]
fn stop_hltb_times_stops_the_hltb_sort_lookups_after_the_game_in_progress() {
    ui_test(async {
        let api = mock("");
        let progress = listen!(&api, HltbProgress, |p| p.clone());
        let (ran, ()) = futures::join!(api.refresh_hltb_times(), async {
            advance(0).await;
            api.stop_hltb_times().await.unwrap();
            advance(HLTB_MOCK_STEP_MS * 3).await;
        });
        ran.unwrap();
        // One game looked at, then the closing report.
        let progress = progress.lock();
        assert_eq!(progress.len(), 2);
        assert_eq!(progress[0].done, 0);
        assert_eq!(progress[0].source, Some(HltbProgressSource::Sort));
        assert_eq!(progress[1], HLTB_CLOSING);
    });
}

#[test]
fn screen_library_large_generates_a_large_library_of_distinct_sortable_games() {
    ui_test(async {
        assert_eq!(
            read_mock_flags(Some("?mock=1&screen=library-large")),
            MockFlags {
                large: true,
                first_start: Some(false),
                peer_party: Some(false),
                ..Default::default()
            }
        );
        let api = mock("?screen=library-large");
        let library = api.get_library().await.unwrap();
        let games = library.games;
        assert_eq!(games.len(), LARGE_LIBRARY_COUNT);
        let ids: HashSet<&str> = games.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(ids.len(), LARGE_LIBRARY_COUNT);
        assert!(games.iter().any(|g| !g.installed));
        assert!(games.iter().any(|g| g.last_played.is_some()));
        assert!(games.iter().any(|g| g.last_played.is_none()));
        assert!(library.platforms.len() > 1);
        assert_eq!(games.iter().filter(|g| g.title == "Hades 2").count(), 1);
    });
}

#[test]
fn get_library_returns_the_sample_library_with_the_expected_counts() {
    ui_test(async {
        let api = mock("");
        let library = api.get_library().await.unwrap();
        let (games, platforms) = (library.games, library.platforms);

        // 39 installed samples plus the owned, not installed games of the signed-in Steam (3) and GOG (2) accounts.
        assert_eq!(games.len(), 44);
        for (source, count) in [
            (SourceId::Steam, 16),
            (SourceId::Epic, 3),
            (SourceId::Gog, 6),
            (SourceId::Ea, 2),
            (SourceId::Battlenet, 2),
            (SourceId::Ubisoft, 1),
            (SourceId::Xbox, 2),
            (SourceId::Manual, 1),
            (SourceId::Rom, 11),
        ] {
            let found = games.iter().filter(|g| g.source == source).count();
            assert_eq!(found, count, "{source}");
        }

        let ids: HashSet<&str> = games.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(ids.len(), 44);
        assert_eq!(games.iter().filter(|g| g.hidden).count(), 1);
        assert_eq!(games.iter().filter(|g| !g.installed).count(), 6);
        assert_eq!(games.iter().filter(|g| g.favorite).count(), 4);
        let is_owned = |g: &&Game| g.owned == Some(true);
        let owned: Vec<&Game> = games.iter().filter(is_owned).collect();
        assert_eq!(owned.len(), 5);
        for g in &owned {
            assert!(!g.installed);
            assert_eq!(g.install_dir, None);
            assert_eq!(g.tracking, TrackingSpec::None);
            assert!(matches!(g.launch, LaunchSpec::Uri { .. }));
            let cover = g.media.cover.as_deref().unwrap();
            assert!(cover.contains("library_600x900_2x.jpg"));
        }
        let owned_steam = owned.iter().find(|g| g.source == SourceId::Steam).unwrap();
        let LaunchSpec::Uri { uri } = &owned_steam.launch else {
            panic!("not a uri: {:?}", owned_steam.launch);
        };
        assert_text(uri, r"^steam://install/\d+$");

        // 7 stores + PC + 9 systems, sorted by sortOrder
        assert_eq!(platforms.len(), 17);
        let ids: Vec<&str> = platforms.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "steam",
                "epic",
                "gog",
                "ea",
                "battlenet",
                "ubisoft",
                "xbox-pc",
                "pc",
                "arcade",
                "dreamcast",
                "gba",
                "genesis",
                "n64",
                "psx",
                "snes",
                "switch",
                "xbox360"
            ]
        );
        let platform = |id: &str| platforms.iter().find(|p| p.id == id).unwrap();
        assert_match(
            platform("snes"),
            json!({
                "kind": "system",
                "icon": "nintendo",
                "manufacturer": "Nintendo",
                "sortOrder": 249,
            }),
        );
        assert_eq!(platform("psx").icon, "playstation");
        assert_eq!(platform("dreamcast").icon, "sega");

        for g in games
            .iter()
            .filter(|g| g.source == SourceId::Steam && g.installed)
        {
            let art = |file: &str| {
                Some(format!(
                    "https://cdn.cloudflare.steamstatic.com/steam/apps/{}/{file}",
                    g.external_id
                ))
            };
            assert_eq!(g.media.cover, art("library_600x900_2x.jpg"));
            assert_eq!(g.media.hero, art("library_hero.jpg"));
            assert_eq!(g.media.logo, art("logo.png"));
            assert_eq!(g.media.screenshots.as_ref().unwrap().len(), 2);
            assert!(g.metadata.current_players.as_ref().unwrap().count > 0);
            assert!(g.metadata.hltb.as_ref().unwrap().main.unwrap() > 0.0);
            assert_eq!(
                g.launch,
                LaunchSpec::Uri {
                    uri: format!("steam://rungameid/{}", g.external_id)
                }
            );
        }

        for g in games.iter().filter(|g| g.source == SourceId::Rom) {
            assert_eq!(g.id, rom_id(&g.platform_id, &g.external_id));
            assert_eq!(
                g.rom_path,
                Some(format!("{ROMS_ROOT}\\{}", g.external_id.replace('/', "\\")))
            );
            assert!(matches!(g.launch, LaunchSpec::Emulator { .. }));
        }
        let missing = games.iter().find(|g| g.id == EMULATOR_MISSING_GAME_ID);
        assert_eq!(missing.unwrap().media, GameMedia::default());

        let base = ms(MOCK_BASE_DATE);
        // The installed samples were all played within the last month; the owned-only records carry the store's own
        // (older) last-played time.
        let (played_owned, played): (Vec<&Game>, Vec<&Game>) = games
            .iter()
            .filter(|g| g.last_played.is_some())
            .partition(|g| g.owned == Some(true));
        assert_eq!(played.len(), 35);
        assert_eq!(played_owned.len(), 2);
        for g in played {
            let age = base - ms(g.last_played.as_deref().unwrap());
            assert!((0..=30 * DAY).contains(&age), "{}: {age}", g.id);
            assert_eq!(g.sort_title, g.sort_title.to_lowercase());
        }
        let witcher = games
            .iter()
            .find(|g| g.title == "The Witcher 3: Wild Hunt")
            .unwrap();
        assert_eq!(witcher.sort_title, "witcher 3 wild hunt");

        let sessions = api.get_sessions("steam:1145360").await.unwrap();
        assert!(!sessions.is_empty());
        assert!(sessions
            .iter()
            .all(|s| s.game_id == "steam:1145360" && s.minutes > 0));
    });
}

#[test]
fn get_library_returns_copies_so_callers_cannot_corrupt_the_mock_state() {
    ui_test(async {
        let api = mock("");
        let mut first = api.get_library().await.unwrap();
        first.games[0].title = "changed".into();
        let second = api.get_library().await.unwrap();
        assert_ne!(second.games[0].title, "changed");
    });
}

#[test]
fn launch_game_runs_a_six_second_session_and_emits_the_session_events() {
    ui_test(async {
        let api = mock("");
        let id = "steam:1145360";
        let events: Arc<Mutex<Vec<String>>> = Arc::default();
        // Dropping the unsubscribe function keeps the subscription.
        let _ = api.on(Arc::new({
            let events = Arc::clone(&events);
            move |event: &PlayOutEvent| {
                let line = match event {
                    PlayOutEvent::SessionStarted(p) => format!("started:{}", p.game_id),
                    PlayOutEvent::LibraryChanged(p) => format!("changed:{}", p.reason),
                    PlayOutEvent::SessionEnded(p) => format!("ended:{}", p.game_id),
                    _ => return,
                };
                events.lock().push(line);
            }
        }));
        let ended: Arc<Mutex<Vec<SessionEndedPayload>>> =
            listen!(&api, SessionEnded, |p| p.clone());

        let before = game(&api, id).await;
        let result = api.launch_game(id, None).await.unwrap();
        assert!(result.ok);
        let started_at = result.started_at.expect("a start time");
        assert!(!started_at.is_empty());
        assert_eq!(
            api.get_running_game().await.unwrap(),
            Some(RunningGame {
                game_id: id.into(),
                started_at: started_at.clone(),
            })
        );
        assert_eq!(*events.lock(), ["started:steam:1145360", "changed:session"]);

        let second = api.launch_game("steam:620", None).await.unwrap();
        assert!(!second.ok);
        assert_eq!(second.error.unwrap().kind, LaunchErrorKind::Failed);

        advance(5_900).await;
        assert!(ended.lock().is_empty());
        advance(200).await;
        let payload = ended.lock().last().cloned().expect("the session ended");
        assert_eq!(payload.game_id, id);
        assert_eq!(payload.started_at, started_at);
        assert!((0..=1).contains(&payload.minutes));
        assert_eq!(api.get_running_game().await.unwrap(), None);

        let after = game(&api, id).await;
        assert_eq!(after.play_count, before.play_count + 1);
        assert_eq!(
            after.playtime_minutes,
            before.playtime_minutes + payload.minutes
        );
        assert_eq!(after.last_played.as_ref(), Some(&started_at));
        let sessions = api.get_sessions(id).await.unwrap();
        let last = sessions.last().unwrap();
        assert_eq!(last.started_at, started_at);
        assert_eq!(last.minutes, payload.minutes);
    });
}

#[test]
fn refuses_to_launch_an_uninstalled_game_with_a_launch_error() {
    ui_test(async {
        let api = mock("");
        let errors = listen!(&api, LaunchError, |p| format!(
            "{}:{}",
            p.game_id, p.error.kind
        ));
        let result = api.launch_game("ubisoft:5541", None).await.unwrap();
        assert!(!result.ok);
        assert_eq!(result.error.unwrap().kind, LaunchErrorKind::FileMissing);
        assert_eq!(*errors.lock(), ["ubisoft:5541:file-missing"]);
    });
}

#[test]
fn reports_a_missing_emulator_for_the_switch_rom_until_its_path_is_set() {
    ui_test(async {
        let api = mock("");
        let errors = listen!(&api, LaunchError, |p| p.error.kind);

        let missing = api
            .launch_game(EMULATOR_MISSING_GAME_ID, None)
            .await
            .unwrap();
        assert!(!missing.ok);
        let error = missing.error.unwrap();
        assert_eq!(error.kind, LaunchErrorKind::EmulatorMissing);
        assert_eq!(error.emulator_id.as_deref(), Some("RYUJINX"));
        assert_eq!(*errors.lock(), [LaunchErrorKind::EmulatorMissing]);

        let emulators = api.get_emulators().await.unwrap();
        let without_path: Vec<&str> = emulators
            .iter()
            .filter(|e| e.path.is_none())
            .map(|e| e.id.as_str())
            .collect();
        assert_eq!(without_path, ["DUCKSTATION", "RYUJINX"]);
        assert!(emulators.iter().all(|e| !e.searched_paths.is_empty()));
        let retroarch = emulators.iter().find(|e| e.id == "RETROARCH").unwrap();
        assert_eq!(
            retroarch.cores_dir.as_deref(),
            Some(r"C:\RetroArch-Win64\cores")
        );

        let exe = r"C:\Emulators\Ryujinx\Ryujinx.exe";
        let updated = api.set_emulator_path("RYUJINX", Some(exe)).await.unwrap();
        assert_match(
            updated.iter().find(|e| e.id == "RYUJINX").unwrap(),
            json!({ "path": exe, "foundBy": "override" }),
        );
        let settings = api.get_settings().await.unwrap();
        assert_eq!(settings.emulators.overrides["RYUJINX"], exe);
        let ok = api
            .launch_game(EMULATOR_MISSING_GAME_ID, None)
            .await
            .unwrap();
        assert!(ok.ok);

        let systems = api.get_systems().await.unwrap();
        let mut ids: Vec<&str> = systems.iter().map(|s| s.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            [
                "arcade",
                "dreamcast",
                "gba",
                "genesis",
                "n64",
                "psx",
                "snes",
                "switch",
                "xbox360"
            ]
        );
        let system = |id: &str| systems.iter().find(|s| s.id == id).unwrap();
        assert_eq!(system("switch").available_emulators, ["ryujinx"]);
        assert_eq!(
            system("psx").available_emulators,
            ["retroarch-swanstation", "retroarch-beetle-psx-hw"]
        );
        assert_eq!(system("snes").game_count, 1);
    });
}

#[test]
fn scan_sources_emits_progress_per_source_and_adds_one_game_to_the_first_scanned_source() {
    ui_test(async {
        let api = mock("");
        let progress: Arc<Mutex<Vec<ScanProgress>>> = listen!(&api, ScanProgress, |p| p.clone());
        let changes = listen!(&api, LibraryChanged, |p| p.reason.as_str());

        let ids = [SourceId::Gog, SourceId::Ubisoft];
        let result = run(3_000, api.scan_sources(Some(&ids))).await.unwrap();

        let phases = |source: SourceId| -> Vec<ScanProgressPhase> {
            let progress = progress.lock();
            let of_source = progress.iter().filter(|p| p.source_id == source);
            of_source.map(|p| p.phase).collect()
        };
        let gog = phases(SourceId::Gog);
        assert_eq!(gog.first(), Some(&ScanProgressPhase::Detecting));
        assert!(gog.contains(&ScanProgressPhase::Scanning));
        assert_eq!(gog.last(), Some(&ScanProgressPhase::Done));
        assert_eq!(
            phases(SourceId::Ubisoft),
            [ScanProgressPhase::Detecting, ScanProgressPhase::Done]
        );
        let message = progress
            .lock()
            .iter()
            .find(|p| p.source_id == SourceId::Ubisoft && p.phase == ScanProgressPhase::Done)
            .and_then(|p| p.message.clone())
            .unwrap();
        assert_text(&message, "not installed");

        assert_eq!(result.added, 1);
        assert_eq!(result.updated, 4);
        let source = |id: SourceId| result.sources.iter().find(|s| s.id == id).unwrap();
        assert_match(
            source(SourceId::Gog),
            json!({ "name": "GOG", "gameCount": 5, "client": { "installed": true } }),
        );
        assert_match(
            source(SourceId::Ubisoft),
            json!({ "gameCount": 0, "client": { "installed": false } }),
        );
        assert!(changes.lock().contains(&"scan"));

        let library = games(&api).await;
        let cuphead = library.iter().find(|g| g.title == "Cuphead").unwrap();
        assert_eq!(cuphead.source, SourceId::Gog);
        assert_eq!(library.len(), 45);

        // The scrape runs in the background after the scan.
        advance(1_000).await;
        let scraped = game(&api, &cuphead.id).await;
        assert_eq!(scraped.metadata_status, GameMetadataStatus::Done);
        assert!(scraped.media.cover.unwrap().contains("/268910/"));
        assert!(changes.lock().contains(&"metadata"));

        // A second scan finds nothing new.
        let again = run(3_000, api.scan_sources(Some(&[SourceId::Gog]))).await;
        assert_eq!(again.unwrap().added, 0);
    });
}

#[test]
fn screen_empty_gives_an_empty_library_no_detected_store_clients_and_no_signed_in_accounts() {
    ui_test(async {
        let api = mock("?screen=empty&mock=1");
        let library = api.get_library().await.unwrap();
        assert_eq!(library.games, []);
        assert_eq!(library.platforms, []);
        let sources = api.get_sources().await.unwrap();
        assert_eq!(sources.len(), 9);
        let installed: Vec<SourceId> = sources
            .iter()
            .filter(|s| s.client.installed)
            .map(|s| s.id)
            .collect();
        assert_eq!(installed, [SourceId::Manual, SourceId::Rom]);
        assert!(sources.iter().all(|s| s.game_count == 0));
        // The first-run screen has the ROM folder too (the core's startup sets it), so Add Games' ROM card is never
        // stuck on 'Loading…' and its scan finds no ROM rather than 'No ROM folder selected'.
        let settings = api.get_settings().await.unwrap();
        assert_eq!(settings.library.roms_root.as_deref(), Some(ROMS_ROOT));
        assert_eq!(api.import_esde().await.unwrap().games_updated, 0);
        let accounts = api.get_accounts().await.unwrap();
        assert!(accounts.iter().all(|a| !a.signed_in));
    });
}

fn account(list: &[AccountStatus], source: StoreSourceId) -> &AccountStatus {
    list.iter().find(|a| a.source == source).unwrap()
}

#[test]
fn lists_one_account_per_store_steam_and_gog_signed_in_ubisoft_unsupported() {
    ui_test(async {
        let api = mock("");
        let accounts = api.get_accounts().await.unwrap();
        let sources: Vec<&str> = accounts.iter().map(|a| a.source.as_str()).collect();
        assert_eq!(
            sources,
            ["steam", "epic", "gog", "ea", "battlenet", "ubisoft", "xbox"]
        );
        assert_match(
            account(&accounts, StoreSourceId::Steam),
            json!({
                "supported": true,
                "signedIn": true,
                "displayName": MOCK_DISPLAY_NAMES[&StoreSourceId::Steam],
                "lastImportCount": 15,
                "importing": false,
            }),
        );
        assert!(account(&accounts, StoreSourceId::Gog).signed_in);
        assert_match(
            account(&accounts, StoreSourceId::Epic),
            json!({ "supported": true, "signedIn": false }),
        );
        assert_match(
            account(&accounts, StoreSourceId::Ubisoft),
            json!({ "supported": false, "signedIn": false, "reason": UBISOFT_REASON }),
        );
        assert_rejects(api.sign_in(StoreSourceId::Ubisoft).await, "Ubisoft");
    });
}

#[test]
fn sign_in_flips_the_account_after_the_dialog_and_imports_its_owned_games_sign_out_drops_them() {
    ui_test(async {
        let api = mock("");
        let epic = StoreSourceId::Epic;
        let account_events = listen!(&api, AccountsChanged, |list| list.clone());
        let changes = listen!(&api, LibraryChanged, |p| p.reason.as_str());
        let epic_games = || async {
            let mut list = games(&api).await;
            list.retain(|g| g.source == SourceId::Epic);
            list
        };

        let status = run(300, api.sign_in(epic)).await.unwrap();
        assert_match(
            &status,
            json!({
                "source": "epic",
                "signedIn": true,
                "displayName": MOCK_DISPLAY_NAMES[&epic],
            }),
        );
        // The import runs in the background: importing true first, then the games arrive.
        let latest = account_events.lock().last().cloned().unwrap();
        assert!(account(&latest, epic).importing);
        assert_eq!(epic_games().await.len(), 3);
        advance(1_500).await;
        let accounts = api.get_accounts().await.unwrap();
        let imported = account(&accounts, epic);
        assert_match(
            imported,
            json!({ "signedIn": true, "importing": false, "lastImportCount": 3 }),
        );
        assert!(imported.last_import_at.is_some());
        let mut titles: Vec<String> = epic_games()
            .await
            .into_iter()
            .filter(|g| g.owned == Some(true))
            .map(|g| g.title)
            .collect();
        assert_eq!(titles.len(), 3);
        titles.sort();
        let mut expected: Vec<String> = owned_games(epic).into_iter().map(|g| g.title).collect();
        expected.sort();
        assert_eq!(titles, expected);
        assert!(changes.lock().contains(&"import"));

        // A manual import of a signed-in store reports its counts; a signed-out one is skipped.
        let sources = [epic, StoreSourceId::Xbox];
        let result = run(1_500, api.import_owned(Some(&sources))).await.unwrap();
        assert_eq!(
            result.sources,
            [ImportOwnedResultSource {
                id: epic,
                imported: 3,
                added: 0,
                removed: 0,
                error: None,
            }]
        );

        let signed_out = api.sign_out(epic).await.unwrap();
        assert_eq!(signed_out.source, epic);
        assert!(!signed_out.signed_in);
        assert_eq!(signed_out.display_name, None);
        // The three installed Epic samples stay; the owned-only records are gone.
        let after = epic_games().await;
        assert_eq!(after.len(), 3);
        assert!(after.iter().all(|g| g.owned != Some(true)));
    });
}

#[test]
fn install_game_tracks_a_fake_download_to_done_and_marks_the_game_installed() {
    ui_test(async {
        let api = mock("");
        let owned = owned_not_installed(&api)
            .await
            .into_iter()
            .find(|g| g.source == SourceId::Steam)
            .unwrap();
        let progress: Arc<Mutex<Vec<InstallProgress>>> =
            listen!(&api, InstallProgress, |p| p.clone());
        let changes = listen!(&api, LibraryChanged, |p| p.reason.as_str());

        assert!(!install(&api, "steam:1145360").await.ok);
        assert_eq!(install(&api, &owned.id).await, INSTALL_OK);
        let first = progress.lock()[0].clone();
        assert_eq!(first.game_id, owned.id);
        assert_eq!(first.source, StoreSourceId::Steam);
        assert_eq!(first.state, InstallState::Starting);
        assert!(first.bytes_total.unwrap() > 0);
        assert_eq!(api.get_installs().await.unwrap().len(), 1);

        advance(INSTALL_MS / 2).await;
        let midway = progress.lock().last().cloned().unwrap();
        assert_eq!(midway.state, InstallState::Downloading);
        let percent = midway.percent.unwrap();
        assert!(percent > 30.0 && percent < 70.0, "{percent}");
        assert!(midway.bytes_done.unwrap() < midway.bytes_total.unwrap());
        assert_eq!(midway.message.as_deref(), Some("Installing through Steam…"));

        advance(INSTALL_MS).await;
        let last = progress.lock().last().cloned().unwrap();
        assert_eq!(last.state, InstallState::Done);
        assert_eq!(last.percent, Some(100.0));
        assert!(progress
            .lock()
            .iter()
            .any(|p| p.state == InstallState::Installing));
        assert_eq!(api.get_installs().await.unwrap(), []);
        let installed = game(&api, &owned.id).await;
        assert!(installed.installed);
        assert_eq!(installed.owned, Some(true));
        assert!(installed.install_dir.unwrap().contains("steamapps"));
        assert_eq!(
            installed.launch,
            LaunchSpec::Uri {
                uri: format!("steam://rungameid/{}", owned.external_id)
            }
        );
        assert!(changes.lock().contains(&"scan"));
        let again = install(&api, &owned.id).await;
        assert!(!again.ok);
        assert_text(&again.error.unwrap(), "already installed");
    });
}

#[test]
fn cancel_install_tracking_ends_the_watch_silently_and_screen_detail_installing_seeds_one_at_42_percent(
) {
    ui_test(async {
        let api = mock("?screen=detail-installing");
        assert!(read_mock_flags(Some("?screen=detail-installing")).installing);
        let seeded = api.get_installs().await.unwrap().remove(0);
        assert_eq!(seeded.source, StoreSourceId::Steam);
        assert_eq!(seeded.state, InstallState::Downloading);
        assert_eq!(seeded.percent, Some(INSTALLING_SCREEN_PERCENT));
        let events = listen!(&api, InstallProgress, |p| p.clone());
        // Held for the capture: no movement in the first seconds.
        advance(2_000).await;
        assert_eq!(*events.lock(), []);
        api.cancel_install_tracking(&seeded.game_id).await.unwrap();
        assert_eq!(api.get_installs().await.unwrap(), []);
        advance(INSTALL_MS * 2).await;
        assert_eq!(*events.lock(), []);
        assert!(!game(&api, &seeded.game_id).await.installed);
    });
}

use InstallQueueEntryState::{Active, Waiting};

#[test]
fn queues_a_second_install_while_one_runs_and_starts_it_when_the_first_finishes() {
    ui_test(async {
        let api = mock("");
        let owned = owned_not_installed(&api).await;
        let [first, second, third] = [0, 1, 2].map(|i: usize| owned[i].id.clone());
        let queues = listen!(&api, InstallsQueue, |q| q.clone());

        assert_eq!(install(&api, &first).await, INSTALL_OK);
        assert_eq!(install(&api, &second).await, queued(1));
        assert_eq!(install(&api, &third).await, queued(2));
        // Asking again keeps its place; only the active game downloads.
        assert_eq!(install(&api, &third).await, queued(2));
        assert_eq!(install_ids(&api).await, [first.clone()]);
        assert_eq!(
            queue_states(&api).await,
            [
                (first.clone(), Active),
                (second.clone(), Waiting),
                (third.clone(), Waiting)
            ]
        );

        api.move_in_install_queue(&third, -1).await.unwrap();
        api.move_in_install_queue(&third, -1).await.unwrap(); // never ahead of the active one
        assert_eq!(
            queue_ids(&api).await,
            [first.clone(), third.clone(), second.clone()]
        );

        advance(INSTALL_MS * 3 / 2).await;
        assert!(game(&api, &first).await.installed);
        assert_eq!(
            queue_states(&api).await,
            [(third.clone(), Active), (second.clone(), Waiting)]
        );
        assert_eq!(install_ids(&api).await, [third.clone()]);

        // Removing the active one starts the next; removing a waiting one just drops it.
        api.remove_from_install_queue(&third).await.unwrap();
        assert_eq!(queue_states(&api).await, [(second.clone(), Active)]);
        api.remove_from_install_queue(&second).await.unwrap();
        assert_eq!(queue(&api).await, []);
        assert_eq!(api.get_installs().await.unwrap(), []);
        assert_eq!(queues.lock().last(), Some(&Vec::new()));
    });
}

#[test]
fn pauses_and_resumes_queued_store_installs_like_main_a_waiting_one_is_skipped_the_active_one_stays_active(
) {
    ui_test(async {
        let api = mock("");
        let owned = owned_not_installed(&api).await;
        let [first, second, third] = [0, 1, 2].map(|i: usize| owned[i].id.clone());
        for id in [&first, &second, &third] {
            install(&api, id).await;
        }

        // The active store install cannot be paused: it stays active (the queue is held), marked paused.
        api.pause_install(Some(&first)).await.unwrap();
        api.pause_install(Some(&second)).await.unwrap();
        assert_eq!(
            queue_view(&api).await,
            [
                format!("{first}:active:paused"),
                format!("{second}:waiting:paused"),
                format!("{third}:waiting")
            ]
        );
        // A paused waiting game keeps its place and can still move.
        api.move_in_install_queue(&third, -1).await.unwrap();
        assert_eq!(
            queue_ids(&api).await,
            [first.clone(), third.clone(), second.clone()]
        );

        // When the store finishes, the next game not paused starts; the paused one keeps waiting.
        advance(INSTALL_MS * 3 / 2).await;
        assert_eq!(
            queue_view(&api).await,
            [
                format!("{third}:active"),
                format!("{second}:waiting:paused")
            ]
        );

        // Pause all, then resume all: flags only (nothing else could start); removing a paused one works as before.
        api.pause_install(None).await.unwrap();
        assert_eq!(
            queue_view(&api).await,
            [
                format!("{third}:active:paused"),
                format!("{second}:waiting:paused")
            ]
        );
        api.resume_install(None).await.unwrap();
        assert_eq!(
            queue_view(&api).await,
            [format!("{third}:active"), format!("{second}:waiting")]
        );
        api.pause_install(Some(&second)).await.unwrap();
        api.remove_from_install_queue(&second).await.unwrap();
        assert_eq!(queue_view(&api).await, [format!("{third}:active")]);
    });
}

#[test]
fn a_resumed_game_starts_at_once_when_nothing_downloads() {
    ui_test(async {
        let api = mock("");
        let owned = owned_not_installed(&api).await;
        let [first, second] = [0, 1].map(|i: usize| owned[i].id.clone());
        install(&api, &first).await;
        install(&api, &second).await;
        api.pause_install(Some(&second)).await.unwrap();
        api.remove_from_install_queue(&first).await.unwrap();
        // Nothing active: the paused game is not started.
        let states = || async {
            let entries = queue(&api).await;
            entries
                .into_iter()
                .map(|e| (e.game_id, e.state, e.paused))
                .collect::<Vec<_>>()
        };
        assert_eq!(states().await, [(second.clone(), Waiting, Some(true))]);
        assert_eq!(api.get_installs().await.unwrap(), []);
        api.resume_install(Some(&second)).await.unwrap();
        assert_eq!(states().await, [(second.clone(), Active, None)]);
        assert_eq!(install_ids(&api).await, [second]);
    });
}

#[test]
fn queue_1_seeds_an_install_with_two_games_waiting_behind_it() {
    ui_test(async {
        let api = mock("?queue=1");
        let states: Vec<_> = queue(&api).await.iter().map(|e| e.state).collect();
        assert_eq!(states, [Active, Waiting, Waiting]);
        assert_eq!(api.get_installs().await.unwrap().len(), 1);
    });
}

#[test]
fn paused_1_with_queue_1_seeds_the_active_install_paused_in_the_queue() {
    ui_test(async {
        let api = mock("?queue=1&paused=1");
        let entries: Vec<_> = queue(&api)
            .await
            .iter()
            .map(|e| (e.state, e.paused == Some(true)))
            .collect();
        assert_eq!(
            entries,
            [(Active, true), (Waiting, false), (Waiting, false)]
        );
    });
}

#[test]
fn rom_1_with_queue_1_downloads_the_host_rom_first_the_store_games_waiting_behind_it() {
    ui_test(async {
        assert_eq!(read_mock_flags(Some("?rom=1")).rom, Some(true));
        assert_eq!(read_mock_flags(Some("")).rom, None);
        let api = mock("?queue=1&rom=1");
        let downloads = listen!(&api, StreamingDownload, |p| p.clone());
        let entries: Vec<_> = queue(&api)
            .await
            .iter()
            .map(|e| (e.game_id == MOCK_HOST_ROM_ID, e.kind.as_str(), e.state))
            .collect();
        assert_eq!(
            entries,
            [
                (true, "host-rom", Active),
                (false, "store", Waiting),
                (false, "store", Waiting),
                (false, "store", Waiting)
            ]
        );
        assert_eq!(api.get_installs().await.unwrap(), []);
        assert!(remote_games(&api)
            .await
            .iter()
            .any(|g| g.id == MOCK_HOST_ROM_ID));
        advance(0).await;
        assert_match(
            &downloads.lock()[0],
            json!({
                "gameId": MOCK_HOST_ROM_ID,
                "state": "downloading",
                "percent": ROM_SEED_PERCENT,
            }),
        );
    });
}

#[test]
fn rom_1_with_paused_1_pauses_the_host_rom_part_way_and_starts_the_next_game() {
    ui_test(async {
        let api = mock("?queue=1&rom=1&paused=1");
        let downloads = listen!(&api, StreamingDownload, |p| (
            p.state.as_str(),
            p.bytes_done
        ));
        advance(0).await;
        let (state, bytes_done) = *downloads.lock().last().unwrap();
        assert_eq!(state, "paused");
        assert!(bytes_done > 0);
        let entries = queue(&api).await;
        assert_match(&entries[0], json!({ "kind": "store", "state": "active" }));
        let rom = entries.iter().find(|e| e.game_id == MOCK_HOST_ROM_ID);
        assert_match(rom.unwrap(), json!({ "state": "waiting", "paused": true }));
        // Nothing more arrives for the paused download.
        let count = downloads.lock().len();
        advance(ROM_DOWNLOAD_MS).await;
        assert_eq!(downloads.lock().len(), count);
        assert_eq!(downloads.lock().last().unwrap().0, "paused");
    });
}

#[test]
fn mock_slow_delays_every_call_by_800_ms() {
    ui_test(async {
        let api = mock("?mock=slow");
        let resolved = Cell::new(false);
        let started = tokio::time::Instant::now();
        let (info, ()) = futures::join!(
            async {
                let info = api.get_app_info().await.unwrap();
                resolved.set(true);
                info
            },
            async {
                advance(799).await;
                assert!(!resolved.get());
                advance(1).await;
            }
        );
        // Nothing but that last millisecond passed until the answer.
        assert_eq!(started.elapsed().as_millis(), 800);
        assert_eq!(info.version, "0.1.0-mock");
        assert!(resolved.get());
    });
}

#[test]
fn persists_settings_in_local_storage_and_merges_them_over_the_defaults() {
    ui_test(async {
        let api = mock("");
        let defaults = default_settings();
        let initial = api.get_settings().await.unwrap();
        // As the core: the ROM folder is the Default Emulation folder's roms folder, which holds the seeded ROM games.
        assert_eq!(initial.library.roms_root.as_deref(), Some(ROMS_ROOT));
        assert_eq!(
            ROMS_ROOT,
            r"C:\Users\Player\AppData\Roaming\PlayOut\Emulation\roms"
        );
        assert_eq!(initial.ui.recent_count, defaults.ui.recent_count);

        let updated = api
            .update_settings(patch(json!({
                "ui": { "recentCount": 6 },
                "library": { "sources": { "steam": { "enabled": false } } },
            })))
            .await
            .unwrap();
        assert_eq!(updated.ui.recent_count, 6);
        assert!(updated.ui.animations);
        assert!(!updated.library.sources[&SourceId::Steam].enabled);
        assert!(updated.library.sources[&SourceId::Gog].enabled);

        let stored = local_storage_get(MOCK_SETTINGS_KEY).unwrap();
        let stored: Value = serde_json::from_str(&stored).unwrap();
        assert_eq!(stored["ui"]["recentCount"], json!(6));

        let reloaded = mock("").get_settings().await.unwrap();
        assert_eq!(reloaded.ui.recent_count, 6);
        assert!(!reloaded.library.sources[&SourceId::Steam].enabled);
        assert_eq!(
            reloaded.scrapers.art_priority,
            defaults.scrapers.art_priority
        );

        // As the core: the ROM folder follows the Emulation folder (its roms folder).
        api.update_settings(patch(
            json!({ "library": { "emulationDir": "E:\\Emulation" } }),
        ))
        .await
        .unwrap();
        let settings = api.get_settings().await.unwrap();
        assert_eq!(
            settings.library.roms_root.as_deref(),
            Some(r"E:\Emulation\roms")
        );
    });
}

#[test]
fn metadata_helpers_search_apply_achievements_and_custom_media() {
    ui_test(async {
        let api = mock("");
        let candidates = api.search_metadata("steam:620", "portal 2").await.unwrap();
        assert_eq!(candidates.len(), 4);
        let scrapers: Vec<&str> = candidates.iter().map(|c| c.scraper.as_str()).collect();
        assert_eq!(
            scrapers,
            ["steamgriddb", "igdb", "screenscraper", "thegamesdb"]
        );
        assert_eq!(candidates[0].title, "Portal 2");

        let cover = CustomMediaKind::Cover;
        let picture = r"C:\Users\Player\Pictures\portal.png";
        let custom_cover = |game: &Game| {
            let custom = game.user.custom_media.as_ref();
            custom.and_then(|media| media.get(&MediaKind::Cover).cloned())
        };
        let custom = api
            .set_custom_media("steam:620", cover, Some(picture))
            .await
            .unwrap();
        assert_eq!(
            custom.media.cover.as_deref(),
            Some("file:///C:/Users/Player/Pictures/portal.png")
        );
        assert_eq!(custom_cover(&custom).as_deref(), Some(picture));
        let restored = api.set_custom_media("steam:620", cover, None).await;
        let restored = restored.unwrap();
        assert_eq!(
            restored.media.cover.as_deref(),
            Some("https://cdn.cloudflare.steamstatic.com/steam/apps/620/library_600x900_2x.jpg")
        );
        assert_eq!(custom_cover(&restored), None);

        // Same semantics as the core: the chosen match replaces the previous source ids and art it does not supply
        // (the thegamesdb candidate has no cover) is dropped; custom art would survive.
        let applied = api
            .apply_metadata("steam:620", candidates[3].clone())
            .await
            .unwrap();
        assert_eq!(applied.title, "Portal 2: Definitive Edition");
        assert_eq!(applied.sort_title, "portal 2 definitive edition");
        assert_eq!(
            serde_json::to_value(&applied.metadata.sources).unwrap(),
            json!({ "thegamesdb": candidates[3].external_id })
        );
        assert_eq!(applied.media.cover, None);
        assert_eq!(applied.media.hero, None);

        let achievements = api.get_achievements("steam:1145360").await.unwrap();
        let achievements = achievements.unwrap();
        assert_eq!(achievements.list.len(), 12);
        assert_eq!((achievements.total, achievements.unlocked), (49, 31));
        assert_eq!(achievements.list.iter().filter(|a| a.unlocked).count(), 8);
        let none = api
            .get_achievements("manual:c:/games/balatro/balatro.exe")
            .await;
        assert_eq!(none.unwrap(), None);

        let progress = listen!(&api, MetadataProgress, |p| format!(
            "{}:{}",
            p.status, p.remaining
        ));
        let ids = strings(&["epic:AlanWake2", "steam:620"]);
        api.refresh_metadata(Some(&ids), None).await.unwrap();
        advance(2_000).await;
        assert_eq!(
            *progress.lock(),
            ["pending:2", "failed:1", "pending:1", "done:0"]
        );
        assert_eq!(
            game(&api, "epic:AlanWake2").await.metadata_status,
            GameMetadataStatus::Failed
        );

        let options = ChooseFileOptions {
            title: Some("Choose an image".into()),
            filters: Some(vec![FileFilter {
                name: "Images".into(),
                extensions: strings(&["png", "jpg"]),
            }]),
            default_path: None,
        };
        let chosen = run(300, api.choose_file(Some(options))).await.unwrap();
        assert_eq!(
            chosen.as_deref(),
            Some(r"C:\Users\Player\Pictures\custom-cover.png")
        );
    });
}

#[test]
fn adds_manual_games_and_scans_folders() {
    ui_test(async {
        let api = mock("");
        let exe = r"C:\Games\Super Game\super-game.exe";
        let added = api
            .add_manual_game(AddManualGameInput {
                exe_path: exe.into(),
                args: Some(r#"--windowed "extra arg""#.into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_match(
            &added,
            json!({
                "source": "manual",
                "platformId": "pc",
                "title": "Super Game",
                // Auto-scrape is on by default: the real metadata service marks a new game pending as soon as it is
                // queued.
                "metadataStatus": "pending",
            }),
        );
        assert_eq!(
            added.launch,
            LaunchSpec::Exec {
                file: exe.into(),
                args: strings(&["--windowed", "extra arg"]),
                cwd: Some(r"C:\Games\Super Game".into()),
            }
        );
        advance(1_000).await;
        assert_eq!(
            game(&api, &added.id).await.metadata_status,
            GameMetadataStatus::Failed
        );

        let found = run(1_000, api.add_games_from_folder(r"C:\Games"))
            .await
            .unwrap();
        let titles: Vec<&str> = found.iter().map(|g| g.title.as_str()).collect();
        assert_eq!(titles, ["Noita", "Dwarf Fortress"]);
        advance(2_000).await;
        let noita = game(&api, &found[0].id).await;
        assert!(noita.media.cover.unwrap().contains("/881100/"));
        assert_eq!(games(&api).await.len(), 47);

        api.remove_game(&added.id).await.unwrap();
        assert_eq!(api.get_game(&added.id).await.unwrap(), None);
    });
}

#[test]
fn system_status_drains_the_battery_over_uptime_and_reflects_the_controls() {
    ui_test(async {
        rt::set_system_time(ms("2026-10-29T10:00:00.000Z"));
        let api = mock("");
        let statuses: Arc<Mutex<Vec<f64>>> = Arc::default();
        let off = on_event(api.as_ref(), PlayOutEventName::SystemStatus, {
            let statuses = Arc::clone(&statuses);
            move |event| {
                if let PlayOutEvent::SystemStatus(s) = event {
                    let percent = s.battery.as_ref().map_or(-1.0, |b| b.percent);
                    statuses.lock().push(percent);
                }
            }
        });

        assert_match(
            &api.get_system_status().await.unwrap(),
            json!({
                "battery": { "present": true, "percent": 85, "charging": false },
                "network": { "connected": true, "kind": "wifi", "ssid": "Home", "signal": 80 },
                "bluetooth": { "available": true, "on": true },
                "volume": { "level": 60, "muted": false },
                "brightness": 70,
                "powerMode": "balanced",
            }),
        );

        advance(2 * 60_000).await;
        let battery = api.get_system_status().await.unwrap().battery;
        assert_eq!(battery.unwrap().percent, 83.0);
        assert_eq!(statuses.lock().len(), 8);

        api.set_volume(25.0).await.unwrap();
        api.set_brightness(40.0).await.unwrap();
        api.set_power_mode(PowerMode::Performance).await.unwrap();
        api.set_muted(true).await.unwrap();
        assert_match(
            &api.get_system_status().await.unwrap(),
            json!({
                "volume": { "level": 25, "muted": true },
                "brightness": 40,
                "powerMode": "performance",
            }),
        );
        off();

        let perf = api.get_perf_sample().await.unwrap();
        assert!(perf.cpu_percent.unwrap() >= 0.0);
        assert_eq!(perf.memory_total_mb, Some(16310.0));
        assert!(api.is_fullscreen().await.unwrap());
        api.set_fullscreen(false).await.unwrap();
        assert!(!api.is_fullscreen().await.unwrap());
    });
}

/// `describe('streaming')`.
mod streaming {
    use super::*;

    /// Saved mock settings from before hosting was on by default: the host switched off.
    fn save_host_off() {
        let mut settings = default_settings();
        settings.streaming.host_enabled = false;
        let json = serde_json::to_string(&settings).unwrap();
        local_storage_set(MOCK_SETTINGS_KEY, &json);
    }

    async fn remote_favorite(api: &Api, id: &str) -> Option<bool> {
        let list = remote_games(api).await;
        list.iter().find(|g| g.id == id).map(|g| g.favorite)
    }

    fn by_title<'a>(list: &'a [Game], title: &str) -> &'a Game {
        list.iter().find(|g| g.title == title).unwrap()
    }

    #[test]
    fn set_remote_favorite_makes_a_host_only_game_a_favourite_on_its_host_as_mains_favourites_sync()
    {
        ui_test(async {
            let api = mock("");
            let card = remote_games(&api).await.remove(0);
            assert!(!card.favorite);
            run(500, api.set_remote_favorite(&card.id, true))
                .await
                .unwrap();
            assert_eq!(remote_favorite(&api, &card.id).await, Some(true));
            // The sync off here: host favourites are not shown, and none can be set.
            api.update_settings(patch(json!({ "streaming": { "syncFavorites": false } })))
                .await
                .unwrap();
            assert_eq!(remote_favorite(&api, &card.id).await, Some(false));
            assert_rejects(
                api.set_remote_favorite(&card.id, false).await,
                "Sync favourites",
            );
        });
    }

    #[test]
    fn a_host_only_game_shows_its_hosts_achievement_counts_and_gets_the_hosts_list() {
        ui_test(async {
            let api = mock("");
            let cards = remote_games(&api).await;
            let counted = cards
                .iter()
                .find(|g| g.metadata.achievements.is_some())
                .unwrap();
            assert!(counted.id.starts_with("remote:"));
            let info = api.get_achievements(&counted.id).await.unwrap().unwrap();
            let counts = counted.metadata.achievements.as_ref().unwrap();
            assert_eq!((info.total, info.unlocked), (counts.total, counts.unlocked));
            assert!(!info.list.is_empty());
            // A host-only game without counts, or one that is not shown: none.
            let plain = cards
                .iter()
                .find(|g| g.metadata.achievements.is_none())
                .unwrap();
            assert_eq!(api.get_achievements(&plain.id).await.unwrap(), None);
            let nobody = api.get_achievements("remote:nobody:steam:1").await;
            assert_eq!(nobody.unwrap(), None);
        });
    }

    #[test]
    fn a_refresh_adds_the_hosts_play_sessions_of_games_both_pcs_have_once_as_mains_play_time_sync()
    {
        ui_test(async {
            let api = mock("");
            let shared = api.get_remote_library().await.unwrap().also_on_host;
            let id = shared.keys().next().expect("a game both PCs have").clone();
            let start = game(&api, &id).await;
            let before = start.playtime_minutes;
            // A session of a store whose account total this copy reads (Steam, Epic, Xbox) adds no minutes: counted
            // there.
            let account_total = matches!(
                start.source,
                SourceId::Steam | SourceId::Epic | SourceId::Xbox
            );
            let minutes = if account_total { 0 } else { 45 };
            run(500, api.refresh_remote_library()).await.unwrap();
            let after = game(&api, &id).await;
            assert_eq!(after.playtime_minutes, before + minutes);
            assert_eq!(after.play_count, start.play_count + 1);
            let sessions = api.get_sessions(&id).await.unwrap();
            assert!(sessions.iter().any(|s| s.from.is_some()));
            // Again: counted once.
            run(500, api.refresh_remote_library()).await.unwrap();
            let again = game(&api, &id).await;
            assert_eq!(again.playtime_minutes, before + minutes);
            assert_eq!(again.play_count, start.play_count + 1);
            // The sync off: nothing taken.
            api.update_settings(patch(json!({ "streaming": { "syncPlaytime": false } })))
                .await
                .unwrap();
            let other = mock("");
            let base = game(&other, &id).await.playtime_minutes;
            run(500, other.refresh_remote_library()).await.unwrap();
            assert_eq!(game(&other, &id).await.playtime_minutes, base);
        });
    }

    #[test]
    fn update_game_stamps_the_users_favourite_change_favorite_at() {
        ui_test(async {
            let api = mock("");
            let first = games(&api).await.remove(0);
            let change = GameUserPatch {
                favorite: Some(!first.favorite),
                ..Default::default()
            };
            let saved = api.update_game(&first.id, change).await.unwrap();
            assert!(saved.favorite_at.is_some_and(|at| !at.is_empty()));
        });
    }

    #[test]
    fn first_start_hosts_offers_nothing_unless_firststart_1() {
        ui_test(async {
            let first_start = |search: &str| read_mock_flags(Some(search)).first_start;
            assert_eq!(first_start("?firststart=1"), Some(true));
            assert_eq!(first_start(""), Some(false));
            let api = mock("");
            assert_eq!(api.first_start_hosts().await.unwrap(), []);
        });
    }

    #[test]
    fn first_start_hosts_with_firststart_1_offers_the_unpaired_network_hosts() {
        ui_test(async {
            let api = mock("?firststart=1");
            let hosts = run(2_000, api.first_start_hosts()).await.unwrap();
            let names: Vec<_> = hosts.iter().map(|h| (h.name.as_str(), h.paired)).collect();
            assert_eq!(names, [("Office PC", false)]);
            // The same hosts as the network search, without the paired ones.
            let mut found = run(2_000, api.find_streaming_hosts()).await.unwrap();
            found.retain(|h| !h.paired);
            assert_eq!(found, hosts);
        });
    }

    #[test]
    fn reports_a_paired_host_a_paired_client_and_the_host_only_games_with_the_duplicate_kept_apart()
    {
        ui_test(async {
            let api = mock("");
            let status = api.get_streaming_status().await.unwrap();
            // Hosting is on for a new install (no saved settings).
            assert_match(
                &status.host,
                json!({ "enabled": true, "state": "ready", "pairing": null }),
            );
            let clients: Vec<&str> = status
                .host
                .clients
                .iter()
                .map(|c| c.name.as_str())
                .collect();
            assert_eq!(clients, ["Bedroom Laptop"]);
            assert_match(
                &status.client.hosts,
                json!([{ "id": MOCK_HOST_ID, "name": "Living Room PC", "online": true }]),
            );
            let remote = api.get_remote_library().await.unwrap();
            let mut titles: Vec<&str> = remote.games.iter().map(|g| g.title.as_str()).collect();
            titles.sort_unstable();
            assert_eq!(titles, ["Hades II", "Mega Man X", "Sonic the Hedgehog"]);
            // The host-only Sonic has recompilations, matched with this PC's catalog (Filters > Recompilations).
            let sonic = by_title(&remote.games, "Sonic the Hedgehog");
            assert_eq!(
                sonic.metadata.recomp.as_ref().unwrap().title_key,
                "genesis:sonic the hedgehog"
            );
            let rom = by_title(&remote.games, "Mega Man X");
            assert_eq!(rom.metadata.recomp, None);
            for g in &remote.games {
                assert!(g.id.starts_with(&format!("remote:{MOCK_HOST_ID}:")));
                assert_match(
                    g,
                    json!({ "installed": false, "remote": { "hostName": "Living Room PC" } }),
                );
            }
            let info = rom.remote.as_ref().unwrap();
            assert!(info.downloadable && info.streamable);
            assert!(info.size_bytes.unwrap() > 0);
            assert_match(
                &remote.also_on_host["steam:1145360"],
                json!([{ "hostId": MOCK_HOST_ID, "hostGameId": "steam:1145360" }]),
            );
        });
    }

    #[test]
    fn screen_settings_streaming_turns_the_host_on_and_shows_a_pin_screen_empty_has_nothing_paired()
    {
        ui_test(async {
            assert!(read_mock_flags(Some("?screen=settings-streaming")).streaming);
            let api = mock("?screen=settings-streaming");
            assert!(api.get_settings().await.unwrap().streaming.host_enabled);
            let host = api.get_streaming_status().await.unwrap().host;
            assert_match(
                &host,
                json!({
                    "enabled": true,
                    "state": "ready",
                    "portForwarding": { "state": "mapped" },
                }),
            );
            assert_text(&host.pairing.unwrap().pin, r"^\d{4}$");
            let empty = mock("?screen=empty").get_streaming_status().await.unwrap();
            assert_eq!(empty.client.hosts, []);
            assert_eq!(empty.host.clients, []);
        });
    }

    #[test]
    fn turning_the_host_on_downloads_sunshine_then_maps_the_ports_pairing_needs_the_host_on() {
        ui_test(async {
            save_host_off();
            let api = mock("");
            assert_rejects(api.start_streaming_pairing().await, "Turn on");
            let states = listen!(&api, StreamingStatus, |s| format!(
                "{}/{}/{}",
                s.host.state, s.host.sunshine.state, s.host.port_forwarding.state
            ));
            api.update_settings(patch(json!({ "streaming": { "hostEnabled": true } })))
                .await
                .unwrap();
            advance(5_000).await;
            assert_eq!(states.lock()[0], "starting/downloading/off");
            assert_eq!(states.lock().last().unwrap(), "ready/running/mapped");
            let opened = api.start_streaming_pairing().await.unwrap();
            assert_text(&opened.host.pairing.unwrap().pin, r"^\d{4}$");
            let cancelled = api.cancel_streaming_pairing().await.unwrap();
            assert_eq!(cancelled.host.pairing, None);
            let removed = api.remove_streaming_client("client-laptop").await.unwrap();
            assert_eq!(removed.host.clients, []);
            api.update_settings(patch(json!({ "streaming": { "hostEnabled": false } })))
                .await
                .unwrap();
            assert_match(
                &api.get_streaming_status().await.unwrap().host,
                json!({ "state": "off", "sunshine": { "state": "installed" } }),
            );
        });
    }

    #[test]
    fn finds_hosts_and_pairs_with_the_pin_1234_only() {
        ui_test(async {
            let api = mock("");
            let found = run(2_000, api.find_streaming_hosts()).await.unwrap();
            let names: Vec<_> = found.iter().map(|h| (h.name.as_str(), h.paired)).collect();
            assert_eq!(names, [("Living Room PC", true), ("Office PC", false)]);
            let wrong = run(1_000, api.pair_streaming_host("192.168.1.40", "0000")).await;
            assert_rejects(wrong, "Wrong PIN");
            assert_rejects(
                api.pair_streaming_host("192.168.1.40", "12").await,
                "4 digits",
            );
            let address = "192.168.1.40:47900";
            let paired = run(1_000, api.pair_streaming_host(address, MOCK_STREAMING_PIN))
                .await
                .unwrap();
            assert_match(
                &paired,
                json!({ "id": "host-office", "name": "Office PC", "online": true }),
            );
            let offered = || async {
                let list = remote_games(&api).await;
                list.iter().any(|g| g.title == "Vampire Survivors")
            };
            assert!(offered().await);
            api.remove_streaming_host("host-office").await.unwrap();
            assert!(!offered().await);
        });
    }

    #[test]
    fn streams_through_preparing_connecting_and_streaming_and_stop_stream_ends_it() {
        ui_test(async {
            let api = mock("");
            let states = listen!(&api, StreamingSession, |s| s.state.as_str());
            let list = remote_games(&api).await;
            let hades2 = by_title(&list, "Hades II");
            run(2_000, api.stream_game(&hades2.id, None)).await.unwrap();
            assert_eq!(*states.lock(), ["preparing", "connecting", "streaming"]);
            assert_rejects(
                api.stream_game("steam:1145360", Some(MOCK_HOST_ID)).await,
                "already streaming",
            );
            api.stop_stream().await.unwrap();
            assert_eq!(states.lock().last(), Some(&"ended"));
            // A game both PCs have streams from the host named.
            run(
                STREAM_MS + 2_000,
                api.stream_game("steam:1145360", Some(MOCK_HOST_ID)),
            )
            .await
            .unwrap();
            {
                let states = states.lock();
                assert_eq!(
                    states[states.len() - 4..],
                    ["preparing", "connecting", "streaming", "ended"]
                );
            }
            assert_rejects(
                api.stream_game("steam:999", None).await,
                "No paired computer",
            );
        });
    }

    #[test]
    fn a_stream_stopped_while_preparing_or_connecting_stays_stopped() {
        ui_test(async {
            let api = mock("");
            let states = listen!(&api, StreamingSession, |s| s.state.as_str());
            let list = remote_games(&api).await;
            let hades2 = by_title(&list, "Hades II");
            let (started, ()) = futures::join!(api.stream_game(&hades2.id, None), async {
                advance(100).await;
                api.stop_stream().await.unwrap();
                advance(STREAM_MS + 2_000).await;
            });
            started.unwrap();
            assert_eq!(*states.lock(), ["preparing", "ended"]);
        });
    }

    #[test]
    fn edits_a_host_only_game_like_main_the_hosts_values_are_scraped_the_edit_goes_with_a_download()
    {
        use playout_shared::metadata_edit::MetadataEditField;

        ui_test(async {
            let api = mock("");
            let libraries = listen!(&api, StreamingLibrary, |lib| {
                let rom = lib.games.iter().find(|g| g.source == SourceId::Rom);
                rom.and_then(|g| g.user.title_override.clone())
                    .unwrap_or_default()
            });
            let rom = remote_rom(&api).await;
            let before = api.get_metadata_layers(&rom.id).await.unwrap();
            assert_eq!(before.local, MetadataEdit::default());
            assert_eq!(before.scraped.title.as_ref(), Some(&rom.title));
            let edit = MetadataEdit {
                description: Some("Mine".into()),
                title: Some("MMX".into()),
                ..Default::default()
            };
            let shown = api
                .set_metadata_edit(&rom.id, edit.clone(), None)
                .await
                .unwrap();
            assert_eq!(shown.id, rom.id);
            assert_eq!(shown.user.title_override.as_deref(), Some("MMX"));
            assert_eq!(libraries.lock().last().unwrap(), "MMX");
            // As the core: the screens' games leave the description out; the game page reads it with
            // get_game_details.
            assert_eq!(shown.metadata.description, None);
            let details = api.get_game_details(&rom.id).await.unwrap().unwrap();
            assert_eq!(details.description.as_deref(), Some("Mine"));
            let layers = api.get_metadata_layers(&rom.id).await.unwrap();
            assert_eq!(layers.local, edit);
            let cleared = api
                .clear_metadata_edit(&rom.id, Some(&[MetadataEditField::Title]))
                .await
                .unwrap();
            assert_eq!(cleared.user.title_override, None);
            assert_rejects(
                api.get_metadata_layers("remote:nowhere:x").await,
                "Unknown game",
            );
            // Downloaded: this PC's record has the edit.
            api.download_remote_rom(&rom.id).await.unwrap();
            advance(ROM_DOWNLOAD_MS + 1_000).await;
            let list = games(&api).await;
            let local = by_title(&list, &rom.title);
            let details = api.get_game_details(&local.id).await.unwrap().unwrap();
            assert_eq!(details.description.as_deref(), Some("Mine"));
            let layers = api.get_metadata_layers(&local.id).await.unwrap();
            assert_eq!(
                layers.local,
                MetadataEdit {
                    description: Some("Mine".into()),
                    ..Default::default()
                }
            );
        });
    }

    #[test]
    fn removing_a_host_cancels_its_running_rom_downloads_like_the_real_service() {
        ui_test(async {
            let api = mock("");
            let progress = listen!(&api, StreamingDownload, |p| format!(
                "{}:{}",
                p.state,
                p.message.as_deref().unwrap_or_default()
            ));
            let rom = remote_rom(&api).await;
            api.download_remote_rom(&rom.id).await.unwrap();
            advance(1_000).await;
            api.remove_streaming_host(MOCK_HOST_ID).await.unwrap();
            assert_eq!(progress.lock().last().unwrap(), "cancelled:");
            let count = progress.lock().len();
            advance(ROM_DOWNLOAD_MS + 500).await;
            assert_eq!(progress.lock().len(), count);
        });
    }

    #[test]
    fn screen_settings_streaming_does_not_save_the_host_as_on_for_later_mock_sessions() {
        ui_test(async {
            save_host_off();
            let saved = local_storage_get(MOCK_SETTINGS_KEY);
            assert!(saved.is_some());
            let api = mock("?screen=settings-streaming");
            assert!(api.get_settings().await.unwrap().streaming.host_enabled);
            api.update_settings(patch(json!({ "ui": {} })))
                .await
                .unwrap();
            assert_eq!(local_storage_get(MOCK_SETTINGS_KEY), saved);
            let later = mock("").get_settings().await.unwrap();
            assert!(!later.streaming.host_enabled);
        });
    }

    #[test]
    fn downloads_a_host_only_rom_into_the_library_and_cancels_one() {
        ui_test(async {
            let api = mock("");
            let progress = listen!(&api, StreamingDownload, |p| format!(
                "{}:{}",
                p.state, p.percent
            ));
            let rom = remote_rom(&api).await;
            let list = remote_games(&api).await;
            let pc = list.iter().find(|g| g.source == SourceId::Steam).unwrap();
            assert_rejects(api.download_remote_rom(&pc.id).await, "Only ROM games");
            api.download_remote_rom(&rom.id).await.unwrap();
            advance(1_000).await;
            api.cancel_remote_rom_download(&rom.id).await.unwrap();
            assert_text(progress.lock().last().unwrap(), "^cancelled:");
            api.download_remote_rom(&rom.id).await.unwrap();
            advance(ROM_DOWNLOAD_MS + 500).await;
            assert_eq!(progress.lock().last().unwrap(), "done:100");
            let list = games(&api).await;
            let local = by_title(&list, "Mega Man X");
            assert_match(
                local,
                json!({ "source": "rom", "installed": true, "platformId": "snes" }),
            );
            let after = api.get_remote_library().await.unwrap();
            let titles: Vec<&str> = after.games.iter().map(|g| g.title.as_str()).collect();
            assert_eq!(titles, ["Hades II", "Sonic the Hedgehog"]);
            assert_eq!(after.also_on_host[&local.id].len(), 1);
        });
    }

    #[test]
    fn queues_a_host_rom_download_behind_a_store_install_like_main_and_cancelling_leaves_the_queue()
    {
        ui_test(async {
            let api = mock("");
            let progress = listen!(&api, StreamingDownload, |p| p.state.as_str());
            let rom = remote_rom(&api).await;
            let store = owned_not_installed(&api).await.remove(0);
            let rename = json!({ "user": { "titleOverride": "Renamed" } });
            api.update_game(&store.id, serde_json::from_value(rename).unwrap())
                .await
                .unwrap();

            assert_eq!(install(&api, &store.id).await, INSTALL_OK);
            api.download_remote_rom(&rom.id).await.unwrap();
            api.download_remote_rom(&rom.id).await.unwrap(); // asking again keeps its place
            assert!(progress.lock().is_empty());
            assert_match(
                &queue(&api).await,
                json!([
                    {
                        "gameId": store.id,
                        "kind": "store",
                        "state": "active",
                        "title": "Renamed",
                    },
                    {
                        "gameId": rom.id,
                        "kind": "host-rom",
                        "state": "waiting",
                        "title": "Mega Man X",
                    },
                ]),
            );

            // Its turn comes when the install ends; then it downloads and leaves the queue once done.
            advance(INSTALL_MS * 3 / 2).await;
            assert_eq!(queue_states(&api).await, [(rom.id.clone(), Active)]);
            assert_eq!(progress.lock()[0], "downloading");
            advance(ROM_DOWNLOAD_MS + 500).await;
            assert_eq!(progress.lock().last(), Some(&"done"));
            assert_eq!(queue(&api).await, []);
        });
    }

    #[test]
    fn cancel_remote_rom_download_takes_the_rom_out_of_the_queue_waiting_or_active_the_next_one_starts(
    ) {
        ui_test(async {
            let api = mock("");
            let progress = listen!(&api, StreamingDownload, |p| p.state.as_str());
            let rom = remote_rom(&api).await;
            let owned = owned_not_installed(&api).await;
            let [first, second] = [0, 1].map(|i: usize| owned[i].id.clone());

            // Waiting: it just leaves.
            install(&api, &first).await;
            api.download_remote_rom(&rom.id).await.unwrap();
            api.cancel_remote_rom_download(&rom.id).await.unwrap();
            assert_eq!(queue_ids(&api).await, [first.clone()]);
            assert!(progress.lock().is_empty());

            // Active: the download is cancelled and the next game starts.
            api.remove_from_install_queue(&first).await.unwrap();
            api.download_remote_rom(&rom.id).await.unwrap();
            install(&api, &second).await;
            assert_eq!(*progress.lock(), ["downloading"]);
            api.cancel_remote_rom_download(&rom.id).await.unwrap();
            assert_eq!(progress.lock().last(), Some(&"cancelled"));
            assert_eq!(queue_states(&api).await, [(second.clone(), Active)]);
            assert_eq!(install_ids(&api).await, [second]);
        });
    }

    #[test]
    fn remove_streaming_host_drops_that_hosts_rom_downloads_waiting_in_the_queue_like_main() {
        ui_test(async {
            let api = mock("");
            let rom = remote_rom(&api).await;
            let store = owned_not_installed(&api).await.remove(0);
            install(&api, &store.id).await;
            api.download_remote_rom(&rom.id).await.unwrap();
            assert_eq!(queue_ids(&api).await, [store.id.clone(), rom.id]);
            api.remove_streaming_host(MOCK_HOST_ID).await.unwrap();
            assert_eq!(queue_states(&api).await, [(store.id, Active)]);
        });
    }

    #[test]
    fn pausing_the_active_rom_download_keeps_what_it_has_starts_the_next_and_resumes_from_there() {
        ui_test(async {
            let api = mock("");
            let progress = listen!(&api, StreamingDownload, |p| (
                p.state.as_str(),
                p.bytes_done
            ));
            let rom = remote_rom(&api).await;
            let store = owned_not_installed(&api).await.remove(0);
            api.download_remote_rom(&rom.id).await.unwrap();
            install(&api, &store.id).await;
            advance(ROM_DOWNLOAD_MS / 2).await;

            api.pause_install(Some(&rom.id)).await.unwrap();
            let (state, kept) = *progress.lock().last().unwrap();
            assert_eq!(state, "paused");
            assert!(kept > 0);
            assert_eq!(
                queue_view(&api).await,
                [
                    format!("{}:active", store.id),
                    format!("{}:waiting:paused", rom.id)
                ]
            );
            // Nothing more arrives while paused, even after the store install ends.
            let count = progress.lock().len();
            advance(INSTALL_MS * 3 / 2).await;
            assert_eq!(progress.lock().len(), count);
            assert_eq!(queue_states(&api).await, [(rom.id.clone(), Waiting)]);

            // Resumed: it starts at once (nothing else downloads) from what it had.
            api.resume_install(Some(&rom.id)).await.unwrap();
            assert_eq!(progress.lock()[count], ("downloading", kept));
            advance(ROM_DOWNLOAD_MS / 2 + 1_000).await;
            assert_eq!(progress.lock().last().unwrap().0, "done");
            assert_eq!(queue(&api).await, []);
        });
    }

    #[test]
    fn removing_a_paused_rom_download_drops_what_it_kept_cancelled() {
        ui_test(async {
            let api = mock("");
            let progress = listen!(&api, StreamingDownload, |p| p.state.as_str());
            let rom = remote_rom(&api).await;
            api.download_remote_rom(&rom.id).await.unwrap();
            advance(1_000).await;
            api.pause_install(None).await.unwrap();
            assert_eq!(progress.lock().last(), Some(&"paused"));
            api.remove_from_install_queue(&rom.id).await.unwrap();
            assert_eq!(progress.lock().last(), Some(&"cancelled"));
            assert_eq!(queue(&api).await, []);
            // Downloading it again starts from nothing.
            api.download_remote_rom(&rom.id).await.unwrap();
            assert_eq!(progress.lock().last(), Some(&"downloading"));
        });
    }

    #[test]
    fn refuses_a_rom_download_while_no_rom_folder_is_set_like_main() {
        ui_test(async {
            let api = mock("");
            let rom = remote_rom(&api).await;
            api.update_settings(patch(json!({ "library": { "romsRoot": null } })))
                .await
                .unwrap();
            assert_rejects(
                api.download_remote_rom(&rom.id).await,
                "Choose your Emulation folder",
            );
        });
    }
}

#[test]
fn sets_up_the_missing_emulators_with_progress_then_reports_them_installed_by_playout() {
    ui_test(async {
        let api = mock("");
        let progress = listen!(&api, EmulatorSetupProgress, |p| p.clone());

        let before = api.get_emulator_setup().await.unwrap();
        assert_eq!(before.items.len(), 14);
        assert!(before
            .items
            .iter()
            .all(|i| i.state == EmulatorSetupItemState::Missing));
        assert_eq!(before.bios_dir, format!("{}\\bios", before.emulation_dir));
        let listed = api.get_emulators().await.unwrap();
        let ryujinx = listed.iter().find(|e| e.id == "RYUJINX").unwrap();
        assert_match(ryujinx, json!({ "installable": true, "path": null }));
        let snes9x = listed.iter().find(|e| e.id == "SNES9X").unwrap();
        assert_eq!(snes9x.installable, Some(false));

        let ids = strings(&["RYUJINX", "DUCKSTATION"]);
        let started = api.setup_emulators(Some(&ids)).await.unwrap();
        assert_eq!(started.progress.total, 2);
        let ryujinx = started.items.iter().find(|i| i.id == "RYUJINX").unwrap();
        assert_eq!(ryujinx.state, EmulatorSetupItemState::Installing);
        // A second call while running changes nothing.
        let second = api.setup_emulators(None).await.unwrap();
        assert_eq!(second.progress.total, 2);

        advance(10_000).await;
        {
            let progress = progress.lock();
            let had = |stage| progress.iter().any(|p| p.stage == Some(stage));
            assert!(had(EmulatorSetupProgressStage::Runtimes));
            assert!(had(EmulatorSetupProgressStage::Bios));
            assert_eq!(progress.last(), Some(&EmulatorSetupProgress::default()));
        }

        let after = api.get_emulator_setup().await.unwrap();
        let installed: Vec<&str> = after
            .items
            .iter()
            .filter(|i| i.state == EmulatorSetupItemState::Installed)
            .map(|i| i.id.as_str())
            .collect();
        assert_eq!(installed, ["DUCKSTATION", "RYUJINX"]);
        assert!(!after.notices.is_empty());
        let listed = api.get_emulators().await.unwrap();
        let ryujinx = listed.iter().find(|e| e.id == "RYUJINX").unwrap();
        assert_match(ryujinx, json!({ "foundBy": "playout" }));
        assert_text(
            ryujinx.path.as_deref().unwrap(),
            r"\\Emulators\\Ryujinx\\Ryujinx\.exe$",
        );
    });
}

#[test]
fn keeps_every_queued_emulator_installing_until_its_worker_finishes_it() {
    ui_test(async {
        let api = mock("");
        let progress = listen!(&api, EmulatorSetupProgress, |p| p.clone());

        api.setup_emulators(None).await.unwrap();
        // Past the runtimes stage: three workers are busy, the rest wait in the queue.
        advance(1_300).await;
        let mid = api.get_emulator_setup().await.unwrap();
        assert!(mid
            .items
            .iter()
            .all(|i| i.state == EmulatorSetupItemState::Installing));
        assert_eq!(mid.progress.current.unwrap().len(), 3);

        // After the first batch, those three are installed and the rest still installing.
        advance(1_850).await;
        let later = api.get_emulator_setup().await.unwrap();
        let count = |state| later.items.iter().filter(|i| i.state == state).count();
        assert_eq!(count(EmulatorSetupItemState::Installed), 3);
        assert_eq!(count(EmulatorSetupItemState::Installing), 11);
        assert_eq!(count(EmulatorSetupItemState::Missing), 0);
        assert!(progress
            .lock()
            .iter()
            .all(|p| p.current.as_ref().map_or(0, Vec::len) <= 3));
    });
}

#[test]
fn steam_dlc_lists_an_installed_games_dlc_and_set_steam_dlc_applies_the_choice_at_once() {
    ui_test(async {
        let api = mock("");
        let id = "steam:1091500";
        let info = api.steam_dlc(id).await.unwrap();
        assert_match(
            &info,
            json!({
                "appId": 1091500,
                "installed": true,
                "steamRunning": true,
                "blocked": null,
                "notOwnedCount": 2,
                "plannedDisabled": null,
            }),
        );
        assert_eq!(info.error, None);
        let by_name = |name: &str| info.dlc.iter().find(|d| d.name.ends_with(name)).unwrap();
        assert_eq!(info.dlc.len(), 4);
        assert_match(
            by_name("Phantom Liberty"),
            json!({ "enabled": true, "installed": true }),
        );
        assert_match(
            by_name("Bonus Content"),
            json!({ "enabled": false, "installed": false }),
        );
        assert_match(
            by_name("Digital Goodies"),
            json!({ "sizeBytes": null, "enabled": true }),
        );
        assert_match(by_name("REDmod"), json!({ "steamOnly": true }));

        // Phantom Liberty off, Bonus Content on: content removed and downloaded, Steam restarted.
        let result = api.set_steam_dlc(id, &[2138330]).await.unwrap();
        assert_eq!(
            result,
            SteamDlcResult {
                ok: true,
                error: None,
                planned: None,
                restarted_steam: Some(true),
            }
        );
        let after = api.steam_dlc(id).await.unwrap();
        let by_id = |app_id: i64| after.dlc.iter().find(|d| d.app_id == app_id).unwrap();
        assert_match(
            by_id(2138330),
            json!({ "enabled": false, "installed": false }),
        );
        assert_match(
            by_id(1477390),
            json!({ "enabled": true, "installed": true }),
        );
        // The Steam-only DLC kept its state.
        assert!(!by_id(2060310).enabled);

        // A running game blocks it (Steam is never closed during a game).
        api.launch_game(id, None).await.unwrap();
        let blocked = api.steam_dlc(id).await.unwrap().blocked;
        assert_text(&blocked.unwrap(), "Cyberpunk 2077 is running");
        assert!(!api.set_steam_dlc(id, &[]).await.unwrap().ok);

        assert_eq!(api.steam_dlc("steam:620").await.unwrap().dlc, []);
        let error = api.steam_dlc("steam:2050650").await.unwrap().error;
        assert!(error.is_some_and(|error| !error.is_empty()));
        assert_rejects(
            api.steam_dlc(EMULATOR_MISSING_GAME_ID).await,
            "not a Steam game",
        );
    });
}

#[test]
fn set_steam_dlc_on_a_game_not_installed_is_planned_and_applied_when_its_install_finishes() {
    ui_test(async {
        let api = mock("");
        let applied = listen!(&api, SteamDlcApplied, |p| format!("{}:{}", p.game_id, p.ok));
        let rdr2 = "steam:1174180";
        let before = api.steam_dlc(rdr2).await.unwrap();
        assert!(!before.installed);
        assert!(before.dlc.iter().all(|d| d.enabled && d.owned.is_none()));
        assert_eq!(before.not_owned_count, 0);

        assert_eq!(install(&api, rdr2).await, INSTALL_OK);
        assert_eq!(
            api.set_steam_dlc(rdr2, &[1404211]).await.unwrap(),
            SteamDlcResult {
                ok: true,
                error: None,
                planned: Some(true),
                restarted_steam: None,
            }
        );
        let planned = api.steam_dlc(rdr2).await.unwrap().planned_disabled;
        assert_eq!(planned, Some(vec![1404211]));

        advance(INSTALL_MS * 2).await;
        assert_eq!(*applied.lock(), [format!("{rdr2}:true")]);
        let after = api.steam_dlc(rdr2).await.unwrap();
        assert!(after.installed);
        assert_eq!(after.planned_disabled, None);
        let by_id = |app_id: i64| after.dlc.iter().find(|d| d.app_id == app_id).unwrap();
        assert_match(
            by_id(1404211),
            json!({ "enabled": false, "installed": false }),
        );
        assert_match(
            by_id(1404212),
            json!({ "enabled": true, "installed": true }),
        );
    });
}

/// `Object.keys(createMockApi())` without `on`: the methods the mock itself writes, from the text of its
/// implementation. (The compiler accepts one that leaves out a method the trait has a default body for.)
fn mock_methods() -> Vec<String> {
    let source = include_str!("index_api.rs");
    let (_, body) = source
        .split_once("impl PlayOutApi for MockApi {")
        .expect("the implementation is in index_api.rs");
    let pattern = Regex::new(r"(?m)^    async fn ([a-z0-9_]+)\b").unwrap();
    pattern
        .captures_iter(body)
        .map(|c| c[1].to_string())
        .collect()
}

#[test]
fn implements_every_method_of_the_playout_api_contract() {
    ui_test(async {
        // That each one is a function with the contract's signature is the compiler's check.
        let api: Arc<dyn PlayOutApi> = mock("");
        let off = api.on(Arc::new(|_: &PlayOutEvent| {}));
        off();
        assert_eq!(mock_methods().len(), ApiMethod::ALL.len());
    });
}

#[test]
fn lists_every_invokable_playout_api_method_in_api_methods_exactly_once() {
    let invokable = mock_methods();
    let listed: Vec<String> = ApiMethod::ALL.iter().map(|m| m.rust_name()).collect();
    let unlisted: Vec<&String> = invokable.iter().filter(|m| !listed.contains(m)).collect();
    assert!(unlisted.is_empty(), "not in API_METHODS: {unlisted:?}");
    let missing: Vec<&String> = listed.iter().filter(|m| !invokable.contains(m)).collect();
    assert!(missing.is_empty(), "not in the mock: {missing:?}");
    let names: HashSet<&str> = API_METHODS.iter().copied().collect();
    assert_eq!(names.len(), API_METHODS.len(), "a method is listed twice");
    assert!(!names.contains("on"));
}

/// `describe('mock api launch options')`.
mod launch_options {
    use super::*;

    #[test]
    fn remembers_a_choice_starts_options_and_finds_programs_of_a_pc_game() {
        ui_test(async {
            let api = mock("");
            let nv = "gog:1454587428";
            let start = |option: &str| {
                let options = LaunchGameOptions {
                    launch_option_id: Some(option.into()),
                    ..Default::default()
                };
                api.launch_game(nv, Some(options))
            };
            let errors = listen!(&api, LaunchError, |p| p.error.message.clone());
            assert_eq!(game(&api, nv).await.launch_options.unwrap().len(), 2);
            let chosen = api.set_launch_default(nv, Some("gog:5d1c0a9e3b")).await;
            assert_eq!(
                serde_json::to_value(chosen.unwrap().user.launch).unwrap(),
                json!({ "defaultId": "gog:5d1c0a9e3b" })
            );
            let tool = api.set_launch_default(nv, Some("gog:8e2f47b1c6")).await;
            assert!(tool.is_err());
            let asked = api.set_launch_default(nv, None).await;
            assert_eq!(
                serde_json::to_value(asked.unwrap().user.launch).unwrap(),
                json!({ "alwaysAsk": true })
            );
            assert_eq!(
                start("gog:8e2f47b1c6").await.unwrap(),
                LaunchResult {
                    ok: true,
                    error: None,
                    started_at: None,
                }
            );
            assert!(!start("user:00000000").await.unwrap().ok);
            assert_text(&errors.lock()[0], "launch option is gone");

            let list = games(&api).await;
            let manual = list.iter().find(|g| g.source == SourceId::Manual).unwrap();
            let found = api.find_launch_programs(&manual.id).await.unwrap();
            let options: Vec<_> = found
                .launch_options
                .unwrap()
                .iter()
                .map(|o| (o.source, o.suggested))
                .collect();
            assert_eq!(
                options,
                [
                    (LaunchOptionSource::Scan, Some(true)),
                    (LaunchOptionSource::Scan, Some(true))
                ]
            );
        });
    }
}
