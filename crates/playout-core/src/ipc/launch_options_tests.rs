// Port of src/main/ipc/launch-options.test.ts.

use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use playout_shared::api::{LaunchGameOptions, PlayOutApi};
use playout_shared::defaults::default_settings;
use playout_shared::peerparty::OfflinePlayOutcome;
use playout_shared::recomp::RecompLaunchResult;
use playout_shared::types::{
    Game, GameUserPatch, LaunchError, LaunchErrorKind, LaunchErrorPayload, LaunchResult,
    PeerpartyOfflineNoticePayload, PlayOutEvent, Settings, SettingsPatch,
};
use serde_json::{json, Value};

use crate::events::EventBus;
use crate::ipc::handlers::testing::{unfaked_services, Calls};
use crate::ipc::handlers::{
    create_handlers, parse_user_patch, ApiHandlers, AppServices, LauncherApi, LibraryApi,
    PeerPartyApi, RecompApi, SettingsApi,
};

const ID: &str = "gog:1454587428";

fn game_only() -> Value {
    json!({
        "id": "gog:aaaaaaaaaa",
        "name": "Game only",
        "spec": { "kind": "exec", "file": "C:\\G\\FalloutNV.exe", "args": [] },
        "isPlay": true,
        "source": "store"
    })
}

fn geck() -> Value {
    let mut option = game_only();
    option["id"] = json!("gog:bbbbbbbbbb");
    option["name"] = json!("GECK");
    option["isPlay"] = json!(false);
    option
}

fn game(overrides: Value) -> Game {
    let mut base = json!({
        "id": ID,
        "source": "gog",
        "externalId": "1454587428",
        "platformId": "gog",
        "title": "Fallout: New Vegas",
        "sortTitle": "fallout: new vegas",
        "installed": true,
        "installDir": "C:\\G",
        "launch": { "kind": "exec", "file": "C:\\G\\FalloutNVLauncher.exe", "args": [] },
        "tracking": { "mode": "installDir", "installDir": "C:\\G" },
        "launchOptions": [game_only(), geck()],
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    for (key, value) in overrides.as_object().expect("an object") {
        base[key.as_str()] = value.clone();
    }
    serde_json::from_value(base).expect("a game")
}

fn launch_error(kind: LaunchErrorKind, message: &str) -> LaunchError {
    LaunchError {
        kind,
        message: message.to_string(),
        emulator_id: None,
        core_file: None,
    }
}

fn started() -> LaunchResult {
    LaunchResult {
        ok: true,
        error: None,
        started_at: Some("2026-12-20T10:00:00.000Z".to_string()),
    }
}

struct FakeLibrary {
    current: Mutex<Game>,
    updates: Calls,
}

impl LibraryApi for FakeLibrary {
    fn require_game(&self, _id: &str) -> anyhow::Result<Game> {
        Ok(self.current.lock().clone())
    }

    fn view(&self, game: &Game) -> Game {
        game.clone()
    }

    fn update_game(&self, id: &str, patch: GameUserPatch, _by_user: bool) -> anyhow::Result<Game> {
        self.updates.push(format!(
            "{id} {}",
            serde_json::to_string(&patch).expect("json")
        ));
        let mut current = self.current.lock();
        if let Some(launch) = patch.user.and_then(|user| user.launch) {
            current.user.launch = launch;
        }
        Ok(current.clone())
    }
}

struct FakeLauncher {
    launches: Calls,
    result: LaunchResult,
}

#[async_trait]
impl LauncherApi for FakeLauncher {
    async fn launch(
        &self,
        _game: &Game,
        options: Option<LaunchGameOptions>,
    ) -> anyhow::Result<LaunchResult> {
        self.launches
            .push(serde_json::to_string(&options).expect("json"));
        Ok(self.result.clone())
    }
}

struct FakeSettings {
    offline_mode: bool,
}

impl SettingsApi for FakeSettings {
    fn get(&self) -> Settings {
        let mut settings = default_settings();
        settings.library.offline_mode = self.offline_mode;
        settings
    }

    fn update(&self, _patch: SettingsPatch) -> Settings {
        self.get()
    }
}

struct FakePeerParty {
    calls: Calls,
    outcome: OfflinePlayOutcome,
}

#[async_trait]
impl PeerPartyApi for FakePeerParty {
    async fn play_offline(
        &self,
        game_id: &str,
        launch_option_id: Option<&str>,
    ) -> anyhow::Result<OfflinePlayOutcome> {
        self.calls.push(format!("{game_id} {launch_option_id:?}"));
        Ok(self.outcome.clone())
    }
}

struct FakeRecomp {
    calls: Calls,
}

#[async_trait]
impl RecompApi for FakeRecomp {
    async fn launch_recomp(
        &self,
        game_id: &str,
        recomp_id: Option<&str>,
    ) -> anyhow::Result<RecompLaunchResult> {
        self.calls.push(format!("{game_id} {recomp_id:?}"));
        Ok(RecompLaunchResult::Ok { warning: None })
    }
}

#[derive(Default)]
struct Options {
    offline_mode: bool,
    offline: Option<OfflinePlayOutcome>,
    launch_result: Option<LaunchResult>,
}

// The handlers plus what they called, for the assertions.
struct Setup {
    handlers: ApiHandlers,
    launches: Calls,
    events: Arc<Mutex<Vec<PlayOutEvent>>>,
    recomps: Calls,
    updates: Calls,
    offline_calls: Calls,
    library: Arc<FakeLibrary>,
}

impl Setup {
    fn current(&self) -> Game {
        self.library.current.lock().clone()
    }

    fn events(&self) -> Vec<PlayOutEvent> {
        self.events.lock().clone()
    }

    fn user_launch(&self) -> Value {
        serde_json::to_value(self.current().user.launch).expect("json")
    }
}

fn setup(start: Game, options: Options) -> Setup {
    let launches = Calls::default();
    let recomps = Calls::default();
    let updates = Calls::default();
    let offline_calls = Calls::default();
    let library = Arc::new(FakeLibrary {
        current: Mutex::new(start),
        updates: updates.clone(),
    });
    let bus = Arc::new(EventBus::new(None));
    let events: Arc<Mutex<Vec<PlayOutEvent>>> = Arc::default();
    let seen = events.clone();
    // Kept for the whole test: dropping the unsubscribe keeps the subscription.
    drop(bus.on_any(Arc::new(move |event: &PlayOutEvent| {
        seen.lock().push(event.clone());
    })));
    let handlers = create_handlers(AppServices {
        library: library.clone(),
        launcher: Arc::new(FakeLauncher {
            launches: launches.clone(),
            result: options.launch_result.unwrap_or(LaunchResult {
                ok: false,
                error: Some(launch_error(LaunchErrorKind::SaveConflict, "saves")),
                started_at: None,
            }),
        }),
        settings: Arc::new(FakeSettings {
            offline_mode: options.offline_mode,
        }),
        peer_party: Arc::new(FakePeerParty {
            calls: offline_calls.clone(),
            outcome: options
                .offline
                .unwrap_or(OfflinePlayOutcome::Normal { notice: None }),
        }),
        recomp: Arc::new(FakeRecomp {
            calls: recomps.clone(),
        }),
        events: bus,
        ..unfaked_services()
    });
    Setup {
        handlers,
        launches,
        events,
        recomps,
        updates,
        offline_calls,
        library,
    }
}

fn with_option(id: &str) -> Option<LaunchGameOptions> {
    Some(LaunchGameOptions {
        emulator_id: None,
        launch_option_id: Some(id.to_string()),
    })
}

// --- user.launch patch ---------------------------------------------------------------------------------------

fn user_option() -> Value {
    json!({
        "id": "user:0123abcd-0000-4000-8000-000000000000",
        "name": "Mod Organizer",
        "spec": {
            "kind": "exec",
            "file": "D:\\MO2\\ModOrganizer.exe",
            "args": ["-p", "NV"],
            "cwd": "D:\\MO2"
        },
        "isPlay": true,
        "source": "user"
    })
}

fn with(mut value: Value, key: &str, replacement: Value) -> Value {
    value[key] = replacement;
    value
}

#[test]
fn accepts_a_full_launch_state_and_null() {
    let user = user_option();
    let launch = json!({
        "added": [user],
        "hidden": ["gog:aaaaaaaaaa"],
        "names": { "default": "Launcher", "xbox:NoAntiCheat": "No AC" },
        "args": { "scan:0123456789": "-windowed" },
        "order": ["default", user["id"]],
        "offered": ["scan:0123456789"],
        "defaultId": user["id"],
        "alwaysAsk": true,
        "steamDialog": true
    });
    let parsed = parse_user_patch(&json!({ "user": { "launch": launch } })).unwrap();
    let parsed_launch = parsed.user.unwrap().launch.unwrap().unwrap();
    assert_eq!(serde_json::to_value(parsed_launch).unwrap(), launch);
    let cleared = parse_user_patch(&json!({ "user": { "launch": null } })).unwrap();
    assert_eq!(cleared.user.unwrap().launch, Some(None));
}

#[test]
fn refuses_relative_programs_unknown_id_formats_too_many_programs_and_extra_keys() {
    let user = user_option();
    let relative = with(
        user.clone(),
        "spec",
        with(user["spec"].clone(), "file", json!("ModOrganizer.exe")),
    );
    let bad = [
        json!({ "added": [relative] }),
        json!({ "added": [with(user.clone(), "id", json!("store:1"))] }),
        json!({ "added": [with(user.clone(), "source", json!("store"))] }),
        json!({ "added": [with(user.clone(), "spec", json!({ "kind": "uri", "uri": "steam://x" }))] }),
        json!({ "hidden": ["steam:620"] }),
        json!({ "defaultId": "DEFAULT" }),
        json!({ "added": vec![user.clone(); 21] }),
        json!({ "surprise": true }),
        json!({ "alwaysAsk": false }),
    ];
    for launch in bad {
        assert!(
            parse_user_patch(&json!({ "user": { "launch": launch } })).is_err(),
            "{launch}"
        );
    }
}

// --- setLaunchDefault ----------------------------------------------------------------------------------------

#[tokio::test]
async fn remembers_a_play_choice_and_clears_ask_every_time_null_asks_every_time() {
    let s = setup(
        game(json!({ "user": { "launch": { "alwaysAsk": true, "names": { "default": "L" } } } })),
        Options::default(),
    );
    s.handlers
        .set_launch_default(ID, Some("gog:aaaaaaaaaa"))
        .await
        .unwrap();
    assert_eq!(
        s.user_launch(),
        json!({ "names": { "default": "L" }, "defaultId": "gog:aaaaaaaaaa" })
    );
    s.handlers.set_launch_default(ID, None).await.unwrap();
    assert_eq!(
        s.user_launch(),
        json!({ "names": { "default": "L" }, "alwaysAsk": true })
    );
}

#[tokio::test]
async fn refuses_a_tool_an_unknown_option_and_a_bad_id() {
    let s = setup(game(json!({})), Options::default());
    assert!(s
        .handlers
        .set_launch_default(ID, Some("gog:bbbbbbbbbb"))
        .await
        .is_err());
    assert!(s
        .handlers
        .set_launch_default(ID, Some("gog:cccccccccc"))
        .await
        .is_err());
    assert!(s
        .handlers
        .set_launch_default(ID, Some("nope"))
        .await
        .is_err());
    assert!(s.updates.is_empty());
}

// --- launchGame with a launch option -------------------------------------------------------------------------

#[tokio::test]
async fn passes_the_option_on_and_on_the_error_event_the_saves_question_starts_the_same_one() {
    let s = setup(game(json!({})), Options::default());
    s.handlers
        .launch_game(ID, with_option("gog:aaaaaaaaaa"))
        .await
        .unwrap();
    assert_eq!(
        s.launches.all(),
        vec!["{\"launchOptionId\":\"gog:aaaaaaaaaa\"}"]
    );
    assert_eq!(
        s.events(),
        vec![PlayOutEvent::LaunchError(LaunchErrorPayload {
            game_id: ID.to_string(),
            error: launch_error(LaunchErrorKind::SaveConflict, "saves"),
            launch_option_id: Some("gog:aaaaaaaaaa".to_string()),
        })]
    );
    assert!(s
        .handlers
        .launch_game(ID, with_option("../x"))
        .await
        .is_err());
}

#[tokio::test]
async fn ignores_it_for_a_picked_emulator_an_emulator_game_and_a_recompilation() {
    let s = setup(
        game(json!({
            "source": "rom",
            "launch": { "kind": "emulator", "systemId": "snes", "romPath": "C:\\roms\\a.sfc" },
            "launchOptions": null
        })),
        Options::default(),
    );
    s.handlers
        .launch_game(
            ID,
            Some(LaunchGameOptions {
                emulator_id: Some("snes9x".to_string()),
                launch_option_id: Some("gog:aaaaaaaaaa".to_string()),
            }),
        )
        .await
        .unwrap();
    s.handlers
        .launch_game(ID, with_option("gog:aaaaaaaaaa"))
        .await
        .unwrap();
    assert_eq!(s.launches.all(), vec!["{\"emulatorId\":\"snes9x\"}", "{}"]);

    let r = setup(
        game(json!({
            "source": "rom",
            "launch": { "kind": "emulator", "systemId": "n64", "romPath": "C:\\roms\\z.z64" },
            // PORT-NOTE: the original's record held `installed` and `preferred` alone, under a cast; the rest is what
            // the type (and every stored record) has.
            "metadata": {
                "recomp": {
                    "titleKey": "n64:z",
                    "count": 1,
                    "installed": ["r1"],
                    "preferred": "r1",
                    "updatedAt": "2026-01-01T00:00:00.000Z"
                }
            }
        })),
        Options::default(),
    );
    r.handlers
        .launch_game(ID, with_option("gog:aaaaaaaaaa"))
        .await
        .unwrap();
    assert_eq!(r.recomps.len(), 1);
    assert!(r.launches.is_empty());
}

// --- launchGame with Offline Mode on -------------------------------------------------------------------------

#[tokio::test]
async fn asks_peer_party_first_with_the_launch_option_a_start_through_it_is_the_answer() {
    let s = setup(
        game(json!({})),
        Options {
            offline_mode: true,
            offline: Some(OfflinePlayOutcome::Started { result: started() }),
            ..Default::default()
        },
    );
    let result = s
        .handlers
        .launch_game(ID, with_option("gog:aaaaaaaaaa"))
        .await
        .unwrap();
    assert_eq!(
        s.offline_calls.all(),
        vec![format!("{ID} Some(\"gog:aaaaaaaaaa\")")]
    );
    assert_eq!(result, started());
    assert!(s.launches.is_empty());
}

#[tokio::test]
async fn a_refusal_is_a_launch_error_and_nothing_starts() {
    let error = launch_error(LaunchErrorKind::SaveConflict, "Pick the saves.");
    let s = setup(
        game(json!({})),
        Options {
            offline_mode: true,
            offline: Some(OfflinePlayOutcome::Failed {
                result: LaunchResult {
                    ok: false,
                    error: Some(error.clone()),
                    started_at: None,
                },
            }),
            ..Default::default()
        },
    );
    let result = s.handlers.launch_game(ID, None).await.unwrap();
    assert!(!result.ok);
    assert!(s.launches.is_empty());
    assert_eq!(
        s.events(),
        vec![PlayOutEvent::LaunchError(LaunchErrorPayload {
            game_id: ID.to_string(),
            error,
            launch_option_id: None,
        })]
    );
}

#[tokio::test]
async fn starts_normally_with_the_notice_only_once_the_normal_start_worked() {
    let notice = OfflinePlayOutcome::Normal {
        notice: Some("started normally: anti-cheat".to_string()),
    };
    let s = setup(
        game(json!({})),
        Options {
            offline_mode: true,
            offline: Some(notice.clone()),
            launch_result: Some(started()),
        },
    );
    s.handlers.launch_game(ID, None).await.unwrap();
    assert_eq!(s.launches.len(), 1);
    assert_eq!(
        s.events(),
        vec![PlayOutEvent::PeerpartyOfflineNotice(
            PeerpartyOfflineNoticePayload {
                game_id: ID.to_string(),
                title: "Fallout: New Vegas".to_string(),
                message: "started normally: anti-cheat".to_string(),
            }
        )]
    );

    let failed = setup(
        game(json!({})),
        Options {
            offline_mode: true,
            offline: Some(notice),
            launch_result: None,
        },
    );
    failed.handlers.launch_game(ID, None).await.unwrap();
    let failed_events = failed.events();
    assert_eq!(failed_events.len(), 1);
    assert!(matches!(failed_events[0], PlayOutEvent::LaunchError(_)));

    let silent = setup(
        game(json!({})),
        Options {
            offline_mode: true,
            offline: None,
            launch_result: Some(started()),
        },
    );
    silent.handlers.launch_game(ID, None).await.unwrap();
    assert!(silent.events().is_empty());
}

#[tokio::test]
async fn is_not_asked_while_off_for_an_emulator_a_picked_emulator_or_another_pcs_game() {
    let off = setup(
        game(json!({})),
        Options {
            launch_result: Some(started()),
            ..Default::default()
        },
    );
    off.handlers.launch_game(ID, None).await.unwrap();
    assert!(off.offline_calls.is_empty());
    assert_eq!(off.launches.len(), 1);

    let rom = setup(
        game(json!({
            "source": "rom",
            "launch": { "kind": "emulator", "systemId": "snes", "romPath": "C:\\roms\\a.sfc" },
            "launchOptions": null
        })),
        Options {
            offline_mode: true,
            launch_result: Some(started()),
            ..Default::default()
        },
    );
    rom.handlers.launch_game(ID, None).await.unwrap();
    rom.handlers
        .launch_game(
            ID,
            Some(LaunchGameOptions {
                emulator_id: Some("snes9x".to_string()),
                launch_option_id: None,
            }),
        )
        .await
        .unwrap();
    assert!(rom.offline_calls.is_empty());

    let remote = setup(
        game(json!({
            "remote": {
                "hostId": "h",
                "hostName": "Desk",
                "hostGameId": "gog:1454587428",
                "streamable": true,
                "downloadable": false
            }
        })),
        Options {
            offline_mode: true,
            launch_result: Some(started()),
            ..Default::default()
        },
    );
    remote.handlers.launch_game(ID, None).await.unwrap();
    assert!(remote.offline_calls.is_empty());
}
