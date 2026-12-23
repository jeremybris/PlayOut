use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    EmulatorStatus, Game, LaunchError, LaunchErrorKind, LaunchResult, Platform, PlayOutEvent,
    PlayOutEventName, SessionEndedPayload, SessionStartedPayload, Settings, SystemDefinition,
    SystemInfo, TrackingSpec,
};
use regex::Regex;
use serde_json::{json, Value};

use super::launcher::{
    build_spawn_command, create_game_launcher, elevated_start_script, is_allowed_launch_uri,
    is_protected_process, plan_launch, quote_cmd_arg, quote_windows_arg, safe_handoff_dir,
    tokenize_args, BeforeLaunchContext, DefaultLaunchIo, GameBeforeGameLaunchFn,
    GameBeforeLaunchFn, GameLauncher, GameLauncherDeps, LaunchIo, LaunchPlan, LaunchTracker,
    ListNamesFn, PlanLaunchOptions, RunPowerShellOptions, ShortcutTarget, SpawnCommand,
    SpawnCommandResult, SpawnError, SpawnOptions, SpawnPlan, SpawnStdio, ALLOWED_LAUNCH_SCHEMES,
};
use super::process_monitor::{create_process_monitor, ProcessInfo, ProcessMonitor};
use super::session_tracker::{
    create_session_tracker, EndOptions, PartialSessionTiming, SessionLibrary, SessionSettings,
    SessionTrackerDeps, TrackedLaunch, TrackedSession,
};
use super::types::{
    BeforeGameLaunchOptions, ChildProcess, LaunchBlockedFn, LaunchOptions, LaunchedOption,
    RunningGame, TrackOptions, WindowController,
};
use crate::emulation::types::{
    EmulationService, ImportEsdeResult, LaunchResolution, ResolvedLaunch, ScanRomsResult,
};
use crate::events::EventBus;
use crate::installs::install_uri::ALLOWED_INSTALL_SCHEMES;
use crate::logger::{create_logger, Logger};
use crate::providers::types::ScanContext;
use crate::services::library_service::ActiveSession;
use crate::system::powershell::PowerShellResult;

fn system_root() -> String {
    std::env::var("SystemRoot")
        .ok()
        .filter(|root| !root.is_empty())
        .unwrap_or_else(|| "C:\\Windows".to_string())
}

fn join(dir: &str, name: &str) -> String {
    Path::new(dir).join(name).to_string_lossy().into_owned()
}

fn system32() -> String {
    join(&system_root(), "System32")
}

fn notepad() -> String {
    join(&system32(), "notepad.exe")
}

fn have_notepad() -> bool {
    cfg!(windows) && Path::new(&notepad()).exists()
}

/// What the logger wrote while a test ran (TS: a logger whose methods push to `lines`): the lines of this thread.
struct LogLines(Arc<Mutex<Vec<String>>>);

struct MessageOf(String);

impl tracing::field::Visit for MessageOf {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl tracing::Subscriber for LogLines {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut message = MessageOf(String::new());
        event.record(&mut message);
        self.0.lock().push(message.0);
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// A logger and the lines it wrote. The test's runtime runs on this thread alone, so the launcher's lines come
/// here; make one a test (the capture is the thread's).
struct CollectingLog {
    log: Logger,
    lines: Arc<Mutex<Vec<String>>>,
    _capture: tracing::subscriber::DefaultGuard,
}

impl CollectingLog {
    fn matches(&self, pattern: &str) -> bool {
        let pattern = Regex::new(pattern).expect("a pattern");
        self.lines.lock().iter().any(|line| pattern.is_match(line))
    }

    fn includes(&self, text: &str) -> bool {
        self.lines.lock().iter().any(|line| line.contains(text))
    }
}

fn collecting_log() -> CollectingLog {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let capture = tracing::subscriber::set_default(LogLines(lines.clone()));
    CollectingLog {
        log: create_logger("launcher"),
        lines,
        _capture: capture,
    }
}

fn quiet() -> Logger {
    Logger::silent()
}

fn make_game(overrides: Value) -> Game {
    let mut game = json!({
        "id": "manual:notepad",
        "source": "manual",
        "externalId": "notepad",
        "platformId": "windows",
        "title": "Notepad",
        "sortTitle": "notepad",
        "installed": true,
        "launch": { "kind": "exec", "file": notepad(), "args": [] },
        "tracking": { "mode": "spawned" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    if let (Some(game), Value::Object(overrides)) = (game.as_object_mut(), overrides) {
        for (key, value) in overrides {
            game.insert(key, value);
        }
    }
    serde_json::from_value(game).expect("a game")
}

fn launch_error(kind: LaunchErrorKind, message: &str) -> LaunchError {
    LaunchError {
        kind,
        message: message.to_string(),
        emulator_id: None,
        core_file: None,
    }
}

fn refusal(kind: LaunchErrorKind, message: &str) -> LaunchResult {
    LaunchResult {
        ok: false,
        error: Some(launch_error(kind, message)),
        started_at: None,
    }
}

fn error_of(result: &LaunchResult) -> &LaunchError {
    result.error.as_ref().expect("an error")
}

fn message_matches(result: &LaunchResult, pattern: &str) -> bool {
    Regex::new(pattern)
        .expect("a pattern")
        .is_match(&error_of(result).message)
}

struct FakeEmulation {
    resolution: LaunchResolution,
    /// (game id, emulator id) of every resolve_launch call.
    calls: Mutex<Vec<(String, Option<String>)>>,
}

#[async_trait]
impl EmulationService for FakeEmulation {
    fn systems(&self) -> Vec<SystemDefinition> {
        Vec::new()
    }

    fn find_system(&self, _id: &str) -> Option<SystemDefinition> {
        None
    }

    fn find_system_for_folder(&self, _folder_name: &str) -> Option<SystemDefinition> {
        None
    }

    async fn system_infos(
        &self,
        _game_counts: &IndexMap<String, i64>,
    ) -> anyhow::Result<Vec<SystemInfo>> {
        Ok(Vec::new())
    }

    fn platforms_for_systems(&self, _system_ids: &[String]) -> Vec<Platform> {
        Vec::new()
    }

    async fn emulators(&self) -> anyhow::Result<Vec<EmulatorStatus>> {
        Ok(Vec::new())
    }

    async fn scan_roms(&self, _ctx: &ScanContext) -> anyhow::Result<ScanRomsResult> {
        Ok(ScanRomsResult::default())
    }

    async fn resolve_launch(&self, game: &Game, emulator_id: Option<&str>) -> LaunchResolution {
        self.calls
            .lock()
            .push((game.id.clone(), emulator_id.map(str::to_string)));
        self.resolution.clone()
    }

    async fn import_esde(&self, _games: &[Game]) -> anyhow::Result<ImportEsdeResult> {
        Ok(ImportEsdeResult::default())
    }
}

fn fake_emulation(resolution: LaunchResolution) -> Arc<FakeEmulation> {
    Arc::new(FakeEmulation {
        resolution,
        calls: Mutex::new(Vec::new()),
    })
}

fn no_emulation() -> Arc<FakeEmulation> {
    fake_emulation(Err(launch_error(
        LaunchErrorKind::Failed,
        "resolveLaunch must not be called",
    )))
}

fn resolved(file: &str, args: &[&str]) -> ResolvedLaunch {
    ResolvedLaunch {
        file: file.to_string(),
        args: args.iter().map(|arg| arg.to_string()).collect(),
        cwd: None,
        run_in_background: false,
        hide_window: false,
        emulator_id: None,
    }
}

async fn sleep(ms: u64) {
    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
}

async fn wait_until(check: impl Fn() -> bool, timeout_ms: i64, what: &str) {
    let deadline = chrono::Utc::now().timestamp_millis() + timeout_ms;
    while !check() {
        assert!(
            chrono::Utc::now().timestamp_millis() <= deadline,
            "timed out after {timeout_ms} ms waiting for {what}"
        );
        sleep(25).await;
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

// tokenizeArgs

#[test]
fn splits_on_whitespace_and_drops_empty_input() {
    assert_eq!(tokenize_args(""), Vec::<String>::new());
    assert_eq!(tokenize_args("   "), Vec::<String>::new());
    assert_eq!(
        tokenize_args("  -a   -b\t-c "),
        strings(&["-a", "-b", "-c"])
    );
}

#[test]
fn groups_double_quoted_text_and_removes_the_quotes() {
    assert_eq!(
        tokenize_args("-f \"C:\\Program Files\\Game\" --x=1"),
        strings(&["-f", "C:\\Program Files\\Game", "--x=1"])
    );
    assert_eq!(tokenize_args("a\"b c\"d"), strings(&["ab cd"]));
    assert_eq!(tokenize_args("\"\" a"), strings(&["", "a"]));
}

#[test]
fn keeps_an_escaped_quote_and_closes_an_unterminated_one_at_the_end() {
    assert_eq!(
        tokenize_args("--title=\\\"Quoted\\\""),
        strings(&["--title=\"Quoted\""])
    );
    assert_eq!(
        tokenize_args("\"unterminated arg"),
        strings(&["unterminated arg"])
    );
}

#[test]
fn leaves_path_backslashes_alone() {
    assert_eq!(
        tokenize_args("C:\\path\\to\\rom.zip -L \"C:\\cores\\snes9x_libretro.dll\""),
        strings(&[
            "C:\\path\\to\\rom.zip",
            "-L",
            "C:\\cores\\snes9x_libretro.dll"
        ])
    );
}

// quoteWindowsArg

#[test]
fn quotes_only_what_command_line_to_argv_w_needs() {
    assert_eq!(quote_windows_arg("plain"), "plain");
    assert_eq!(quote_windows_arg("C:\\no\\spaces\\"), "C:\\no\\spaces\\");
    assert_eq!(quote_windows_arg(""), "\"\"");
    assert_eq!(quote_windows_arg("a b"), "\"a b\"");
    assert_eq!(quote_windows_arg("say \"hi\""), "\"say \\\"hi\\\"\"");
}

#[test]
fn doubles_backslashes_that_precede_a_quote_or_the_end_of_a_quoted_argument() {
    assert_eq!(quote_windows_arg("C:\\my dir\\"), "\"C:\\my dir\\\\\"");
    assert_eq!(quote_windows_arg("x\\\"y"), "\"x\\\\\\\"y\"");
}

// buildSpawnCommand

fn comspec() -> String {
    std::env::var("ComSpec")
        .ok()
        .filter(|comspec| !comspec.is_empty())
        .unwrap_or_else(|| "cmd.exe".to_string())
}

fn command(result: SpawnCommandResult) -> SpawnCommand {
    match result {
        Ok(command) => command,
        Err(error) => panic!("unexpected error: {}", error.message),
    }
}

fn command_error(result: SpawnCommandResult) -> LaunchError {
    match result {
        Ok(command) => panic!("expected an error, got {}", command.args.join(" ")),
        Err(error) => error,
    }
}

fn last_arg(command: &SpawnCommand) -> &str {
    command.args.last().expect("an argument")
}

#[test]
fn passes_executables_through_unchanged() {
    assert_eq!(
        build_spawn_command("C:\\G\\game.exe", &strings(&["-a", "b c"])),
        Ok(SpawnCommand {
            file: "C:\\G\\game.exe".to_string(),
            args: strings(&["-a", "b c"]),
            verbatim: false,
        })
    );
}

#[test]
fn wraps_batch_files_in_cmd_d_s_v_off_c_with_every_token_quoted_for_cmd() {
    let cmd = command(build_spawn_command(
        "C:\\My Games\\run.bat",
        &strings(&["--full screen", "-x"]),
    ));
    assert_eq!(cmd.file, comspec());
    assert!(cmd.verbatim);
    assert_eq!(
        cmd.args,
        strings(&[
            "/d",
            "/s",
            "/V:OFF",
            "/c",
            "\"\"C:\\My Games\\run.bat\" \"--full screen\" \"-x\"\""
        ])
    );
    assert_eq!(
        command(build_spawn_command("C:\\x\\RUN.CMD", &[])).args,
        strings(&["/d", "/s", "/V:OFF", "/c", "\"\"C:\\x\\RUN.CMD\"\""])
    );
}

#[test]
fn quotes_cmd_metacharacters_so_a_commands_or_extra_args_token_cannot_chain_a_command() {
    let cmd = command(build_spawn_command(
        "C:\\emu\\ra.bat",
        &strings(&["foo", "&", "calc", "a|b", "<x>", "^y"]),
    ));
    let line = last_arg(&cmd);
    assert_eq!(
        line,
        "\"\"C:\\emu\\ra.bat\" \"foo\" \"&\" \"calc\" \"a|b\" \"<x>\" \"^y\"\""
    );
    // Nothing outside the quotes but spaces: every metacharacter sits inside a quoted token.
    let quoted = Regex::new("\"[^\"]*\"").expect("a pattern");
    let outside = quoted.replace_all(&line[1..line.len() - 1], "");
    assert!(Regex::new("^ *$").expect("a pattern").is_match(&outside));
    // A path with `&` and no spaces is quoted too, for the `start ""` fallback as well.
    assert_eq!(
        last_arg(&command(build_spawn_command("C:\\a&b\\run.bat", &[]))),
        "\"\"C:\\a&b\\run.bat\"\""
    );
    assert_eq!(
        last_arg(&command(build_spawn_command("C:\\a&b\\Game.lnk", &[]))),
        "\"start \"\" \"C:\\a&b\\Game.lnk\"\""
    );
}

#[test]
fn refuses_tokens_cmd_would_still_interpret_inside_quotes() {
    assert_eq!(quote_cmd_arg("plain").as_deref(), Some("\"plain\""));
    assert_eq!(quote_cmd_arg("a b & c").as_deref(), Some("\"a b & c\""));
    assert_eq!(quote_cmd_arg("a%PATH%b"), None);
    assert_eq!(quote_cmd_arg("say\"hi"), None);
    assert_eq!(quote_cmd_arg("a\r\nb"), None);
    for bad in ["a%PATH%b", "say\"hi", "line\nbreak"] {
        let err = command_error(build_spawn_command(
            "C:\\emu\\ra.bat",
            &strings(&["ok", bad]),
        ));
        assert_eq!(err.kind, LaunchErrorKind::Failed);
        assert!(err.message.contains("cmd.exe would interpret"));
    }
    assert_eq!(
        command_error(build_spawn_command("C:\\100%\\run.bat", &[])).kind,
        LaunchErrorKind::Failed
    );
    // `!` is inert because delayed expansion is off (/V:OFF), so it is allowed through.
    assert_eq!(
        last_arg(&command(build_spawn_command(
            "C:\\emu\\ra.bat",
            &strings(&["a!b"])
        ))),
        "\"\"C:\\emu\\ra.bat\" \"a!b\"\""
    );
    // Executables never go through cmd, so the same tokens are fine there.
    assert_eq!(
        build_spawn_command("C:\\G\\game.exe", &strings(&["a%PATH%b", "&"])),
        Ok(SpawnCommand {
            file: "C:\\G\\game.exe".to_string(),
            args: strings(&["a%PATH%b", "&"]),
            verbatim: false,
        })
    );
}

#[test]
fn starts_an_unresolved_shortcut_through_start() {
    let cmd = command(build_spawn_command("C:\\Users\\me\\Desktop\\Game.lnk", &[]));
    assert_eq!(cmd.file, comspec());
    assert_eq!(
        cmd.args,
        strings(&[
            "/d",
            "/s",
            "/V:OFF",
            "/c",
            "\"start \"\" \"C:\\Users\\me\\Desktop\\Game.lnk\"\""
        ])
    );
}

// elevatedStartScript

#[test]
fn builds_a_start_process_verb_run_as_line_with_one_pre_quoted_argument_string() {
    let script = elevated_start_script(
        "C:\\Games\\O'Neil\\game.exe",
        &strings(&["-x", "a b"]),
        Some("C:\\Games"),
        false,
    );
    assert_eq!(
        script,
        "$p = Start-Process -FilePath 'C:\\Games\\O''Neil\\game.exe' -WorkingDirectory 'C:\\Games' \
         -ArgumentList '-x \"a b\"' -Verb RunAs -PassThru\n$p.Id"
    );
    // No -ArgumentList at all without arguments (PowerShell 5.1 rejects an empty one); cwd defaults to the folder.
    // PORT-NOTE: the folder of a Windows path is only found where `\` separates paths (the TS test had the same
    // limit: Node's `dirname` follows the platform).
    if cfg!(windows) {
        assert_eq!(
            elevated_start_script("C:\\G\\game.exe", &[], None, true),
            "$p = Start-Process -FilePath 'C:\\G\\game.exe' -WorkingDirectory 'C:\\G' -WindowStyle Hidden \
             -Verb RunAs -PassThru\n$p.Id"
        );
    }
}

// safeHandoffDir

fn env_or(name: &str, fallback: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

#[test]
fn rejects_roots_that_host_unrelated_processes() {
    assert_eq!(safe_handoff_dir(None), None);
    assert_eq!(safe_handoff_dir(Some("C:")), None);
    assert_eq!(safe_handoff_dir(Some("C:\\")), None);
    assert_eq!(safe_handoff_dir(Some("relative\\dir")), None);
    assert_eq!(safe_handoff_dir(Some(&system_root())), None);
    assert_eq!(safe_handoff_dir(Some(&system32())), None);
    assert_eq!(
        safe_handoff_dir(Some(&env_or("ProgramFiles", "C:\\Program Files"))),
        None
    );
    assert_eq!(
        safe_handoff_dir(Some(&env_or("USERPROFILE", "C:\\Users\\me"))),
        None
    );
    assert_eq!(safe_handoff_dir(Some("C:\\Users")), None);
}

#[test]
fn keeps_game_folders_as_given() {
    assert_eq!(
        safe_handoff_dir(Some("C:\\Games\\Portal 2\\")).as_deref(),
        Some("C:\\Games\\Portal 2\\")
    );
    assert_eq!(
        safe_handoff_dir(Some("D:\\Emulators\\RetroArch")).as_deref(),
        Some("D:\\Emulators\\RetroArch")
    );
    assert!(safe_handoff_dir(Some(&join(
        &env_or("ProgramFiles", "C:\\Program Files"),
        "Some Game"
    )))
    .is_some());
}

// ---------------------------------------------------------------------------
// planLaunch
// ---------------------------------------------------------------------------

fn spawn_plan(plan: Result<LaunchPlan, LaunchError>) -> SpawnPlan {
    match plan {
        Ok(LaunchPlan::Spawn(plan)) => plan,
        other => panic!("expected a spawn plan, got {other:?}"),
    }
}

#[tokio::test]
async fn passes_uris_through() {
    let game = make_game(json!({ "launch": { "kind": "uri", "uri": "steam://rungameid/620" } }));
    assert_eq!(
        plan_launch(&game, None, no_emulation().as_ref(), &quiet()).await,
        Ok(LaunchPlan::Uri {
            uri: "steam://rungameid/620".to_string()
        })
    );
}

#[tokio::test]
async fn passes_every_store_client_scheme_the_providers_and_the_owned_records_emit() {
    let uris = [
        "steam://rungameid/620",
        "com.epicgames.launcher://apps/ns%3Aid%3AApp?action=launch&silent=true",
        "origin2://game/launch?offerIds=OFB-EAST:109552316",
        "origin2://library/open",
        "battlenet://Pro",
        "uplay://launch/5541/0",
        "goggalaxy://openGameView/1207658924",
        "msxbox://game/?productId=9NBLGGH4R315",
        "ms-windows-store://pdp/?ProductId=9NBLGGH4R315",
        "STEAM://rungameid/620",
    ];
    for uri in uris {
        assert!(is_allowed_launch_uri(uri));
        let game = make_game(json!({ "launch": { "kind": "uri", "uri": uri } }));
        assert_eq!(
            plan_launch(&game, None, no_emulation().as_ref(), &quiet()).await,
            Ok(LaunchPlan::Uri {
                uri: uri.to_string()
            })
        );
    }
    let mut launch: Vec<&str> = ALLOWED_LAUNCH_SCHEMES.to_vec();
    launch.sort();
    let mut install: Vec<&str> = ALLOWED_INSTALL_SCHEMES.to_vec();
    install.sort();
    assert_eq!(launch, install);
}

#[tokio::test]
async fn refuses_a_uri_whose_scheme_is_not_a_store_client_with_a_message_naming_it() {
    let refused = [
        "https://evil.example/x",
        "http://evil.example/x",
        "file:///C:/Windows/System32/calc.exe",
        "ms-settings:appsfeatures",
        "search-ms:query=x",
        "javascript:alert(1)",
        " steam://rungameid/620",
        "C:\\Windows\\System32\\calc.exe",
    ];
    for uri in refused {
        let game =
            make_game(json!({ "title": "Portal 2", "launch": { "kind": "uri", "uri": uri } }));
        let plan = plan_launch(&game, None, no_emulation().as_ref(), &quiet()).await;
        assert_eq!(
            plan.expect_err("a refused link").kind,
            LaunchErrorKind::Failed
        );
    }
    let https = plan_launch(
        &make_game(json!({
            "title": "Portal 2",
            "launch": { "kind": "uri", "uri": "https://evil.example/x" }
        })),
        None,
        no_emulation().as_ref(),
        &quiet(),
    )
    .await;
    assert_eq!(
        https,
        Err(launch_error(
            LaunchErrorKind::Failed,
            "Portal 2 cannot be started: its launch link uses https: which is not a store client's link"
        ))
    );
    let empty = plan_launch(
        &make_game(json!({ "title": "Portal 2", "launch": { "kind": "uri", "uri": "" } })),
        None,
        no_emulation().as_ref(),
        &quiet(),
    )
    .await;
    assert_eq!(
        empty,
        Err(launch_error(
            LaunchErrorKind::Failed,
            "Portal 2 cannot be started: it has no usable launch link"
        ))
    );
}

#[tokio::test]
async fn never_hands_a_refused_uri_to_the_shell_and_leaves_the_running_session_alone() {
    let tracker = fake_tracker();
    let opened = Arc::new(Mutex::new(Vec::<String>::new()));
    let launcher = create_game_launcher(deps(
        &tracker,
        &quiet(),
        FakeIo {
            open_external: Some(record_opened(&opened)),
            ..FakeIo::default()
        },
    ));
    let result = launcher
        .launch(
            &make_game(json!({
                "id": "steam:620",
                "launch": { "kind": "uri", "uri": "https://evil.example/x" }
            })),
            None,
        )
        .await;
    assert!(!result.ok);
    assert_eq!(error_of(&result).kind, LaunchErrorKind::Failed);
    assert!(opened.lock().is_empty());
    assert!(tracker.calls().is_empty());
    launcher.dispose();
}

#[tokio::test]
async fn reports_a_missing_executable_with_its_path() {
    let game = make_game(
        json!({ "launch": { "kind": "exec", "file": "C:\\nope\\missing.exe", "args": [] } }),
    );
    assert_eq!(
        plan_launch(&game, None, no_emulation().as_ref(), &quiet()).await,
        Err(launch_error(
            LaunchErrorKind::FileMissing,
            "Executable not found: C:\\nope\\missing.exe"
        ))
    );
}

#[tokio::test]
async fn builds_an_exec_plan_with_tokenized_extra_args_and_a_safe_working_directory() {
    if !have_notepad() {
        return;
    }
    let log = collecting_log();
    let game = make_game(json!({
        "launch": { "kind": "exec", "file": notepad(), "args": ["/A"], "cwd": "C:\\does\\not\\exist" },
        "user": { "extraArgs": "\"C:\\My Notes\\todo.txt\" /x" }
    }));
    let plan = spawn_plan(plan_launch(&game, None, no_emulation().as_ref(), &log.log).await);
    assert_eq!(plan.file, notepad());
    assert_eq!(plan.args, strings(&["/A", "C:\\My Notes\\todo.txt", "/x"]));
    assert!(!plan.hide_window);
    assert!(!plan.run_in_background);
    assert_eq!(plan.handoff_dir, None);
    assert_eq!(
        plan.cwd.expect("a working directory").to_lowercase(),
        system32().to_lowercase()
    );
    assert!(log.matches(r"working directory C:\\does\\not\\exist does not exist"));

    let with_dir = spawn_plan(
        plan_launch(
            &make_game(json!({ "installDir": "C:\\Games\\Notes" })),
            None,
            no_emulation().as_ref(),
            &log.log,
        )
        .await,
    );
    assert_eq!(with_dir.handoff_dir.as_deref(), Some("C:\\Games\\Notes"));
    assert_eq!(
        with_dir.cwd.expect("a working directory").to_lowercase(),
        system32().to_lowercase()
    );
}

#[tokio::test]
async fn returns_the_emulation_error_unchanged_and_asks_for_the_chosen_emulator() {
    let error = LaunchError {
        kind: LaunchErrorKind::EmulatorMissing,
        message: "RetroArch not found".to_string(),
        emulator_id: Some("retroarch".to_string()),
        core_file: None,
    };
    let emulation = fake_emulation(Err(error.clone()));
    let game = make_game(json!({
        "id": "rom:snes:abc",
        "source": "rom",
        "romPath": "C:\\ROMs\\snes\\game.sfc",
        "launch": { "kind": "emulator", "systemId": "snes", "romPath": "C:\\ROMs\\snes\\game.sfc" },
        "user": { "emulatorId": "snes9x" }
    }));
    let options = PlanLaunchOptions {
        emulator_id: Some("retroarch".to_string()),
    };
    let plan = plan_launch(&game, Some(&options), emulation.as_ref(), &quiet()).await;
    assert_eq!(plan, Err(error));
    assert_eq!(
        emulation.calls.lock().last().cloned(),
        Some((game.id.clone(), Some("retroarch".to_string())))
    );

    let _ = plan_launch(&game, None, emulation.as_ref(), &quiet()).await;
    assert_eq!(
        emulation.calls.lock().last().cloned(),
        Some((game.id.clone(), Some("snes9x".to_string())))
    );
}

#[tokio::test]
async fn checks_that_the_resolved_emulator_and_the_rom_exist() {
    let rom = "C:\\ROMs\\snes\\missing.sfc";
    let game = make_game(json!({
        "romPath": rom,
        "launch": { "kind": "emulator", "systemId": "snes", "romPath": rom }
    }));
    let missing_emu = fake_emulation(Ok(resolved("C:\\Emulators\\missing\\emu.exe", &[rom])));
    assert_eq!(
        plan_launch(&game, None, missing_emu.as_ref(), &quiet()).await,
        Err(launch_error(
            LaunchErrorKind::FileMissing,
            "Emulator not found: C:\\Emulators\\missing\\emu.exe"
        ))
    );
    if !have_notepad() {
        return;
    }
    let missing_rom = fake_emulation(Ok(resolved(&notepad(), &[rom])));
    assert_eq!(
        plan_launch(&game, None, missing_rom.as_ref(), &quiet()).await,
        Err(launch_error(
            LaunchErrorKind::FileMissing,
            &format!("ROM not found: {rom}")
        ))
    );
}

#[tokio::test]
async fn builds_an_emulator_plan_honouring_hide_window_run_in_background_and_cwd() {
    if !have_notepad() {
        return;
    }
    // A directory ROM (dirExtensions systems) only needs to exist.
    let rom = system32();
    let game = make_game(json!({
        "romPath": rom,
        "launch": { "kind": "emulator", "systemId": "ps3", "romPath": rom }
    }));
    let emulation = fake_emulation(Ok(ResolvedLaunch {
        cwd: Some(system_root()),
        run_in_background: true,
        hide_window: true,
        ..resolved(&notepad(), &["--no-gui", &rom])
    }));
    assert_eq!(
        plan_launch(&game, None, emulation.as_ref(), &quiet()).await,
        Ok(LaunchPlan::Spawn(SpawnPlan {
            file: notepad(),
            args: strings(&["--no-gui", &rom]),
            cwd: Some(system_root()),
            hide_window: true,
            run_in_background: true,
            handoff_dir: None,
            emulator_id: None,
            rom: Some(rom.clone()),
        }))
    );
}

#[tokio::test]
async fn launches_packaged_apps_through_explorer_exe() {
    let game = make_game(json!({
        "launch": { "kind": "uwp", "aumid": "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App" }
    }));
    assert_eq!(
        plan_launch(&game, None, no_emulation().as_ref(), &quiet()).await,
        Ok(LaunchPlan::Spawn(SpawnPlan {
            file: "explorer.exe".to_string(),
            args: strings(&["shell:AppsFolder\\Microsoft.WindowsNotepad_8wekyb3d8bbwe!App"]),
            cwd: None,
            hide_window: false,
            run_in_background: false,
            handoff_dir: None,
            emulator_id: None,
            rom: None,
        }))
    );
}

// ---------------------------------------------------------------------------
// createGameLauncher with fake IO and tracker
// ---------------------------------------------------------------------------

type ProcessesFn = Box<dyn FnMut() -> anyhow::Result<Vec<ProcessInfo>> + Send>;

struct FakeTracker {
    calls: Mutex<Vec<String>>,
    launches: Mutex<Vec<TrackedLaunch>>,
    current: Mutex<Option<TrackedSession>>,
    /// What game_processes() answers.
    processes: Mutex<ProcessesFn>,
}

impl FakeTracker {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().clone()
    }

    fn launch(&self, index: usize) -> TrackedLaunch {
        self.launches.lock()[index].clone()
    }

    fn set_processes(
        &self,
        processes: impl FnMut() -> anyhow::Result<Vec<ProcessInfo>> + Send + 'static,
    ) {
        *self.processes.lock() = Box::new(processes);
    }
}

#[async_trait]
impl LaunchTracker for FakeTracker {
    fn start(&self, launch: TrackedLaunch) -> ActiveSession {
        self.calls.lock().push(format!("start:{}", launch.game.id));
        let session = TrackedSession {
            game_id: launch.game.id.clone(),
            started_at: "2026-03-01T10:00:00.000Z".to_string(),
            pid: launch
                .child
                .as_ref()
                .and_then(ChildProcess::pid)
                .or(launch.pid),
            seen: false,
            ..TrackedSession::default()
        };
        let active = ActiveSession {
            session_id: "s1".to_string(),
            game_id: launch.game.id.clone(),
            started_at: session.started_at.clone(),
        };
        self.launches.lock().push(launch);
        *self.current.lock() = Some(session);
        active
    }

    fn current(&self) -> Option<TrackedSession> {
        self.current.lock().clone()
    }

    async fn game_processes(&self) -> anyhow::Result<Vec<ProcessInfo>> {
        let mut processes = self.processes.lock();
        (*processes)()
    }

    fn end(&self, options: Option<EndOptions>) {
        let restore = options.and_then(|options| options.restore).unwrap_or(true);
        self.calls.lock().push(format!("end:{restore}"));
        *self.current.lock() = None;
    }

    fn restore_window(&self) {
        self.calls.lock().push("restore".to_string());
    }

    fn dispose(&self) {
        self.calls.lock().push("dispose".to_string());
        *self.current.lock() = None;
    }
}

fn fake_tracker() -> Arc<FakeTracker> {
    Arc::new(FakeTracker {
        calls: Mutex::new(Vec::new()),
        launches: Mutex::new(Vec::new()),
        current: Mutex::new(None),
        processes: Mutex::new(Box::new(|| Ok(Vec::new()))),
    })
}

/// What the fake `spawn` answers (TS: a child that emits `'spawn'` or `'error'` a moment later).
fn fake_child(pid: u32) -> Result<ChildProcess, SpawnError> {
    Ok(ChildProcess::new(Some(pid)))
}

fn fake_spawn_error(code: &str) -> Result<ChildProcess, SpawnError> {
    Err(SpawnError::new(code, format!("spawn {code}")))
}

type OpenExternalFn = Box<dyn Fn(&str) -> anyhow::Result<()> + Send + Sync>;
type SpawnFn =
    Box<dyn Fn(&str, &[String], &SpawnOptions) -> Result<ChildProcess, SpawnError> + Send + Sync>;
type RunPowerShellFn =
    Box<dyn Fn(&str, RunPowerShellOptions) -> anyhow::Result<PowerShellResult> + Send + Sync>;
type ReadShortcutFn = Box<dyn Fn(&str) -> anyhow::Result<ShortcutTarget> + Send + Sync>;

/// TS `io: Partial<LaunchIo>`: what a test fakes; the rest stays the real thing.
#[derive(Default)]
struct FakeIo {
    open_external: Option<OpenExternalFn>,
    spawn: Option<SpawnFn>,
    sleep: Option<Box<dyn Fn(u64) + Send + Sync>>,
    run_power_shell: Option<RunPowerShellFn>,
    read_shortcut_link: Option<ReadShortcutFn>,
    kill_tree: Option<Box<dyn Fn(u32) -> anyhow::Result<()> + Send + Sync>>,
    now: Option<Box<dyn Fn() -> i64 + Send + Sync>>,
}

#[async_trait]
impl LaunchIo for FakeIo {
    async fn open_external(&self, uri: &str) -> anyhow::Result<()> {
        match &self.open_external {
            Some(open_external) => open_external(uri),
            None => DefaultLaunchIo.open_external(uri).await,
        }
    }

    fn spawn(
        &self,
        file: &str,
        args: &[String],
        options: &SpawnOptions,
    ) -> Result<ChildProcess, SpawnError> {
        match &self.spawn {
            Some(spawn) => spawn(file, args, options),
            None => DefaultLaunchIo.spawn(file, args, options),
        }
    }

    async fn sleep(&self, ms: u64) {
        match &self.sleep {
            Some(sleep) => sleep(ms),
            None => DefaultLaunchIo.sleep(ms).await,
        }
    }

    async fn run_power_shell(
        &self,
        script: &str,
        options: RunPowerShellOptions,
    ) -> anyhow::Result<PowerShellResult> {
        match &self.run_power_shell {
            Some(run_power_shell) => run_power_shell(script, options),
            None => DefaultLaunchIo.run_power_shell(script, options).await,
        }
    }

    async fn read_shortcut_link(&self, file: &str) -> anyhow::Result<ShortcutTarget> {
        match &self.read_shortcut_link {
            Some(read_shortcut_link) => read_shortcut_link(file),
            None => DefaultLaunchIo.read_shortcut_link(file).await,
        }
    }

    async fn kill_tree(&self, pid: u32) -> anyhow::Result<()> {
        match &self.kill_tree {
            Some(kill_tree) => kill_tree(pid),
            None => DefaultLaunchIo.kill_tree(pid).await,
        }
    }

    fn now(&self) -> i64 {
        match &self.now {
            Some(now) => now(),
            None => DefaultLaunchIo.now(),
        }
    }
}

fn record_opened(opened: &Arc<Mutex<Vec<String>>>) -> OpenExternalFn {
    let opened = opened.clone();
    Box::new(move |uri| {
        opened.lock().push(uri.to_string());
        Ok(())
    })
}

#[derive(Debug, Clone)]
struct Spawned {
    file: String,
    args: Vec<String>,
    options: SpawnOptions,
}

type Spawns = Arc<Mutex<Vec<Spawned>>>;

/// A `spawn` that records the call and answers with a child of pid `first_pid`, `first_pid + 1`, ...
fn record_spawns(spawns: &Spawns, first_pid: u32) -> SpawnFn {
    let spawns = spawns.clone();
    Box::new(move |file, args, options| {
        let mut spawns = spawns.lock();
        spawns.push(Spawned {
            file: file.to_string(),
            args: args.to_vec(),
            options: options.clone(),
        });
        fake_child(first_pid + spawns.len() as u32 - 1)
    })
}

fn spawned_files(spawns: &Spawns) -> Vec<String> {
    spawns.lock().iter().map(|s| s.file.clone()).collect()
}

fn deps(tracker: &Arc<FakeTracker>, log: &Logger, io: FakeIo) -> GameLauncherDeps {
    GameLauncherDeps {
        emulation: no_emulation(),
        tracker: tracker.clone(),
        log: log.clone(),
        monitor: None,
        before_launch: None,
        events: None,
        launch_blocked: None,
        before_game_launch: None,
        io: Some(Arc::new(io)),
    }
}

/// A scratch folder with an empty .bat and .lnk so plan_launch's is_file check passes for them.
struct ScratchFiles {
    dir: tempfile::TempDir,
    bat: String,
    lnk: String,
}

impl ScratchFiles {
    fn dir(&self) -> String {
        self.dir.path().to_string_lossy().into_owned()
    }
}

fn scratch_files() -> ScratchFiles {
    let dir = tempfile::Builder::new()
        .prefix("playout-launcher-")
        .tempdir()
        .expect("a scratch folder");
    let bat = dir.path().join("run.bat");
    let lnk = dir.path().join("Game.lnk");
    std::fs::write(&bat, "@echo off\r\n").expect("the batch file");
    std::fs::write(&lnk, "").expect("the shortcut");
    ScratchFiles {
        bat: bat.to_string_lossy().into_owned(),
        lnk: lnk.to_string_lossy().into_owned(),
        dir,
    }
}

// createGameLauncher.track

#[tokio::test]
async fn tracks_a_child_as_spawned_ends_the_running_session_first_and_passes_a_safe_hand_off_folder(
) {
    let tracker = fake_tracker();
    let launcher = create_game_launcher(deps(&tracker, &quiet(), FakeIo::default()));
    let child = ChildProcess::new(Some(4242));
    launcher.track(&make_game(json!({ "id": "a" })), child.clone(), None);
    assert_eq!(tracker.launch(0).game.tracking, TrackingSpec::Spawned);
    assert_eq!(tracker.launch(0).handoff_dir, None);
    launcher.track(
        &make_game(json!({ "id": "b" })),
        child.clone(),
        Some(TrackOptions {
            handoff_dir: Some(PathBuf::from("D:\\XboxGames\\Halo")),
            reason: Some("PeerParty".to_string()),
            launched: None,
        }),
    );
    assert_eq!(tracker.calls(), ["start:a", "end:false", "start:b"]);
    assert_eq!(
        tracker.launch(1).handoff_dir,
        Some(PathBuf::from("D:\\XboxGames\\Halo"))
    );
    // A drive root is never a hand-off folder (unrelated processes would keep the session open).
    launcher.track(
        &make_game(json!({ "id": "c" })),
        child.clone(),
        Some(TrackOptions {
            handoff_dir: Some(PathBuf::from("D:\\")),
            ..TrackOptions::default()
        }),
    );
    assert_eq!(tracker.launch(2).handoff_dir, None);
    // The remembered launch option a PeerParty start used is recorded on the session.
    let launched = LaunchedOption {
        option_id: "gog:aaaaaaaaaa".to_string(),
        exe: Some("D:\\G\\game.exe".to_string()),
    };
    launcher.track(
        &make_game(json!({ "id": "d" })),
        child,
        Some(TrackOptions {
            launched: Some(launched.clone()),
            ..TrackOptions::default()
        }),
    );
    assert_eq!(tracker.launch(3).launched, Some(launched));
    assert_eq!(tracker.launch(0).launched, None);
    launcher.dispose();
}

// createGameLauncher

#[tokio::test]
async fn refuses_a_game_while_launch_blocked_gives_a_reason_an_upgrade_rewriting_it_and_starts_it_after(
) {
    let tracker = fake_tracker();
    let opened = Arc::new(Mutex::new(Vec::<String>::new()));
    let blocked = Arc::new(Mutex::new(Some(
        "An upgrade is changing this game.".to_string(),
    )));
    let launcher = create_game_launcher(GameLauncherDeps {
        launch_blocked: Some({
            let blocked = blocked.clone();
            Arc::new(move |_game: &Game| blocked.lock().clone())
        }),
        ..deps(
            &tracker,
            &quiet(),
            FakeIo {
                open_external: Some(record_opened(&opened)),
                ..FakeIo::default()
            },
        )
    });
    let game = make_game(json!({
        "id": "steam:620",
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" }
    }));
    assert_eq!(
        launcher.launch(&game, None).await,
        refusal(LaunchErrorKind::Failed, "An upgrade is changing this game.")
    );
    assert!(opened.lock().is_empty());
    assert!(tracker.calls().is_empty());
    *blocked.lock() = None;
    assert!(launcher.launch(&game, None).await.ok);
    assert_eq!(*opened.lock(), ["steam://rungameid/620"]);
    launcher.dispose();
}

#[derive(Clone, Copy, PartialEq)]
enum Answer {
    Refuse,
    Throw,
    Fine,
}

#[tokio::test]
async fn asks_before_game_launch_first_its_error_refuses_the_start_a_throw_does_not_a_stream_says_so(
) {
    let tracker = fake_tracker();
    let opened = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
    let answer = Arc::new(Mutex::new(Answer::Refuse));
    let before_game_launch: GameBeforeGameLaunchFn = {
        let seen = seen.clone();
        let answer = answer.clone();
        Arc::new(move |game: &Game, context: BeforeGameLaunchOptions| {
            seen.lock().push((game.id.clone(), context.streamed));
            let answer = *answer.lock();
            async move {
                match answer {
                    Answer::Throw => Err(anyhow::anyhow!("disk gone")),
                    Answer::Refuse => Ok(Some(launch_error(
                        LaunchErrorKind::SaveConflict,
                        "Pick the saves.",
                    ))),
                    Answer::Fine => Ok(None),
                }
            }
            .boxed()
        })
    };
    let launcher = create_game_launcher(GameLauncherDeps {
        before_game_launch: Some(before_game_launch),
        ..deps(
            &tracker,
            &quiet(),
            FakeIo {
                open_external: Some(record_opened(&opened)),
                ..FakeIo::default()
            },
        )
    });
    let game = make_game(json!({
        "id": "manual:x",
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" }
    }));
    assert_eq!(
        launcher.launch(&game, None).await,
        refusal(LaunchErrorKind::SaveConflict, "Pick the saves.")
    );
    assert!(opened.lock().is_empty());
    assert!(tracker.calls().is_empty());
    *answer.lock() = Answer::Throw;
    let streamed = LaunchOptions {
        streamed: Some(true),
        ..LaunchOptions::default()
    };
    assert!(launcher.launch(&game, Some(streamed)).await.ok);
    *answer.lock() = Answer::Fine;
    assert!(launcher.launch(&game, None).await.ok);
    assert_eq!(
        *seen.lock(),
        [
            ("manual:x".to_string(), false),
            ("manual:x".to_string(), true),
            ("manual:x".to_string(), false)
        ]
    );
    launcher.dispose();
}

// Not in the TS file: there a promise ran on by itself, here a future only runs while something polls it.
#[tokio::test]
async fn a_launch_goes_on_when_its_caller_stops_waiting() {
    let tracker = fake_tracker();
    let opened = Arc::new(Mutex::new(Vec::<String>::new()));
    let (release, held) = tokio::sync::oneshot::channel::<()>();
    let held = held.map(|_| ()).shared();
    let before_game_launch: GameBeforeGameLaunchFn =
        Arc::new(move |_game: &Game, _context: BeforeGameLaunchOptions| {
            let held = held.clone();
            async move {
                held.await;
                Ok(None)
            }
            .boxed()
        });
    let launcher = create_game_launcher(GameLauncherDeps {
        before_game_launch: Some(before_game_launch),
        ..deps(
            &tracker,
            &quiet(),
            FakeIo {
                open_external: Some(record_opened(&opened)),
                ..FakeIo::default()
            },
        )
    });
    let game = make_game(json!({
        "id": "steam:620",
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" }
    }));
    // Polled once, then dropped while the step before the start still runs.
    assert!(launcher.launch(&game, None).now_or_never().is_none());
    assert!(opened.lock().is_empty());
    let _ = release.send(());
    wait_until(|| !tracker.calls().is_empty(), 5_000, "the launch to go on").await;
    assert_eq!(*opened.lock(), ["steam://rungameid/620"]);
    assert_eq!(tracker.calls(), ["start:steam:620"]);
    launcher.dispose();
}

// Not in the TS file, for the same reason.
#[tokio::test]
async fn a_stop_goes_on_when_its_caller_stops_waiting() {
    let tracker = fake_tracker();
    tracker.start(TrackedLaunch::new(portal_game()));
    let gone = Arc::new(AtomicBool::new(false));
    tracker.set_processes({
        let gone = gone.clone();
        move || {
            Ok(if gone.load(Ordering::SeqCst) {
                Vec::new()
            } else {
                vec![portal(10)]
            })
        }
    });
    let kills = Arc::new(AtomicUsize::new(0));
    // The real sleep, so the first poll of stop() ends in it: the kill takes effect only afterwards.
    let launcher = create_game_launcher(deps(
        &tracker,
        &quiet(),
        FakeIo {
            kill_tree: Some({
                let kills = kills.clone();
                Box::new(move |_| {
                    kills.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }),
            ..FakeIo::default()
        },
    ));
    assert!(launcher.stop("steam:620").now_or_never().is_none());
    assert_eq!(kills.load(Ordering::SeqCst), 1);
    gone.store(true, Ordering::SeqCst);
    wait_until(|| tracker.calls().len() > 1, 5_000, "the session to end").await;
    assert_eq!(tracker.calls(), ["start:steam:620", "end:true"]);
    launcher.dispose();
}

#[tokio::test]
async fn opens_uris_with_the_shell_and_starts_a_session_without_a_child() {
    let tracker = fake_tracker();
    let opened = Arc::new(Mutex::new(Vec::<String>::new()));
    let launcher = create_game_launcher(deps(
        &tracker,
        &quiet(),
        FakeIo {
            open_external: Some(record_opened(&opened)),
            spawn: Some(Box::new(|_, _, _| {
                panic!("spawn must not be called for a uri launch")
            })),
            ..FakeIo::default()
        },
    ));
    let game = make_game(json!({
        "id": "steam:620",
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" }
    }));
    assert_eq!(
        launcher.launch(&game, None).await,
        LaunchResult {
            ok: true,
            error: None,
            started_at: Some("2026-03-01T10:00:00.000Z".to_string()),
        }
    );
    assert_eq!(*opened.lock(), ["steam://rungameid/620"]);
    assert_eq!(tracker.calls(), ["start:steam:620"]);
    let tracked = tracker.launch(0);
    assert_eq!(tracked.game, game);
    assert!(tracked.child.is_none());
    assert_eq!(tracked.run_in_background, Some(false));
    assert_eq!(tracked.handoff_dir, None);
    assert_eq!(
        launcher.running(),
        Some(RunningGame {
            game_id: "steam:620".to_string(),
            started_at: "2026-03-01T10:00:00.000Z".to_string(),
            ..RunningGame::default()
        })
    );
    launcher.dispose();
    assert!(tracker.calls().contains(&"dispose".to_string()));
    assert_eq!(launcher.running(), None);
}

#[tokio::test]
async fn spawns_executables_detached_unrefs_them_and_hands_the_child_to_the_tracker() {
    if !have_notepad() {
        return;
    }
    let tracker = fake_tracker();
    let spawns: Spawns = Arc::default();
    let child = ChildProcess::new(Some(777));
    let launcher = create_game_launcher(deps(
        &tracker,
        &quiet(),
        FakeIo {
            spawn: Some({
                let spawns = spawns.clone();
                let child = child.clone();
                Box::new(move |file, args, options| {
                    spawns.lock().push(Spawned {
                        file: file.to_string(),
                        args: args.to_vec(),
                        options: options.clone(),
                    });
                    Ok(child.clone())
                })
            }),
            ..FakeIo::default()
        },
    ));
    let game = make_game(json!({
        "installDir": "C:\\Games\\Notes",
        "user": { "extraArgs": "-x \"a b\"" }
    }));
    let result = launcher.launch(&game, None).await;
    assert!(result.ok);
    let spawns = spawns.lock().clone();
    assert_eq!(spawns.len(), 1);
    assert_eq!(spawns[0].file, notepad());
    assert_eq!(spawns[0].args, strings(&["-x", "a b"]));
    assert!(spawns[0].options.detached);
    assert_eq!(spawns[0].options.stdio, SpawnStdio::Ignore);
    assert!(!spawns[0].options.windows_hide);
    assert!(!spawns[0].options.windows_verbatim_arguments);
    assert_eq!(
        spawns[0]
            .options
            .cwd
            .clone()
            .unwrap_or_default()
            .to_lowercase(),
        system32().to_lowercase()
    );
    // NOT-PORTED: the TS test also counted `child.unref()` calls; a spawned process holds nothing of PlayOut here,
    // so there is no such call to count.
    let tracked = tracker.launch(0);
    assert!(tracked
        .child
        .as_ref()
        .is_some_and(|tracked| tracked.same(&child)));
    assert_eq!(tracked.handoff_dir, Some(PathBuf::from("C:\\Games\\Notes")));
    assert_eq!(tracked.run_in_background, Some(false));
    assert_eq!(
        launcher.running().map(|running| running.game_id),
        Some("manual:notepad".to_string())
    );
}

#[tokio::test]
async fn reports_a_spawn_failure_and_restores_a_window_the_replaced_session_minimized() {
    if !have_notepad() {
        return;
    }
    let tracker = fake_tracker();
    tracker.start(TrackedLaunch::new(make_game(json!({ "id": "steam:1" }))));
    let log = collecting_log();
    let power_shell_calls = Arc::new(AtomicUsize::new(0));
    let launcher = create_game_launcher(deps(
        &tracker,
        &log.log,
        FakeIo {
            spawn: Some(Box::new(|_, _, _| fake_spawn_error("ENOENT"))),
            run_power_shell: Some({
                let calls = power_shell_calls.clone();
                Box::new(move |_, _| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err(anyhow::anyhow!("PowerShell must not run"))
                })
            }),
            ..FakeIo::default()
        },
    ));
    let result = launcher.launch(&make_game(json!({})), None).await;
    assert!(!result.ok);
    assert_eq!(error_of(&result).kind, LaunchErrorKind::Failed);
    assert!(message_matches(
        &result,
        "Could not start Notepad: spawn ENOENT"
    ));
    // Only ERROR_ELEVATION_REQUIRED (EACCES) earns the UAC retry.
    assert_eq!(power_shell_calls.load(Ordering::SeqCst), 0);
    // The running session ended (without restoring) before the attempt; the failure then brought the window back.
    assert_eq!(tracker.calls(), ["start:steam:1", "end:false", "restore"]);
    assert_eq!(launcher.running(), None);
    assert!(log.matches("launch of Notepad failed"));
}

// executables that need elevation (spawn EACCES)

struct ElevatedHarness {
    tracker: Arc<FakeTracker>,
    scripts: Arc<Mutex<Vec<String>>>,
    timeouts: Arc<Mutex<Vec<u64>>>,
    spawns: Spawns,
    launcher: GameLauncher,
}

fn elevated_harness(result: Result<PowerShellResult, String>, log: &Logger) -> ElevatedHarness {
    let tracker = fake_tracker();
    let scripts = Arc::new(Mutex::new(Vec::<String>::new()));
    let timeouts = Arc::new(Mutex::new(Vec::<u64>::new()));
    let spawns: Spawns = Arc::default();
    let launcher = create_game_launcher(deps(
        &tracker,
        log,
        FakeIo {
            spawn: Some({
                let spawns = spawns.clone();
                Box::new(move |file, args, options| {
                    spawns.lock().push(Spawned {
                        file: file.to_string(),
                        args: args.to_vec(),
                        options: options.clone(),
                    });
                    fake_spawn_error("EACCES")
                })
            }),
            run_power_shell: Some({
                let scripts = scripts.clone();
                let timeouts = timeouts.clone();
                Box::new(move |script, options| {
                    scripts.lock().push(script.to_string());
                    timeouts.lock().push(options.timeout_ms);
                    result.clone().map_err(|message| anyhow::anyhow!(message))
                })
            }),
            ..FakeIo::default()
        },
    ));
    ElevatedHarness {
        tracker,
        scripts,
        timeouts,
        spawns,
        launcher,
    }
}

fn power_shell_result(code: i32, stdout: &str, stderr: &str) -> PowerShellResult {
    PowerShellResult {
        code: code as _,
        stdout: stdout.to_string(),
        stderr: stderr.to_string(),
    }
}

#[tokio::test]
async fn retries_through_start_process_verb_run_as_and_tracks_the_returned_pid() {
    if !have_notepad() {
        return;
    }
    let log = collecting_log();
    let h = elevated_harness(Ok(power_shell_result(0, "4321\r\n", "")), &log.log);
    let game = make_game(json!({
        "installDir": "C:\\Games\\Notes",
        "user": { "extraArgs": "-x \"a b\"" }
    }));
    let result = h.launcher.launch(&game, None).await;
    assert!(result.ok);
    assert_eq!(spawned_files(&h.spawns), [notepad()]);
    let scripts = h.scripts.lock().clone();
    assert_eq!(scripts.len(), 1);
    assert!(scripts[0].contains(" -Verb RunAs -PassThru"));
    assert!(scripts[0].contains(&format!("-FilePath '{}'", notepad())));
    assert!(scripts[0].to_lowercase().contains(&format!(
        "-workingdirectory '{}'",
        system32().to_lowercase()
    )));
    assert!(scripts[0].contains("-ArgumentList '-x \"a b\"'"));
    // Long enough for the user to answer the UAC prompt (it dismisses itself after about two minutes).
    assert!(h.timeouts.lock()[0] >= 120_000);
    let tracked = h.tracker.launch(0);
    assert!(tracked.child.is_none());
    assert_eq!(tracked.pid, Some(4321));
    assert_eq!(tracked.handoff_dir, Some(PathBuf::from("C:\\Games\\Notes")));
    assert!(log.matches("needs elevation"));
}

#[tokio::test]
async fn fails_with_a_clear_message_when_the_uac_prompt_is_declined_or_the_start_produced_no_pid() {
    if !have_notepad() {
        return;
    }
    let declined = elevated_harness(
        Ok(power_shell_result(
            1,
            "",
            "The operation was canceled by the user.\r\nAt line:1",
        )),
        &quiet(),
    );
    declined
        .tracker
        .start(TrackedLaunch::new(make_game(json!({ "id": "steam:1" }))));
    let result = declined.launcher.launch(&make_game(json!({})), None).await;
    assert!(!result.ok);
    assert_eq!(error_of(&result).kind, LaunchErrorKind::Failed);
    assert!(message_matches(
        &result,
        r"administrator rights.*declined or failed \(The operation was canceled by the user\.\)"
    ));
    assert_eq!(
        declined.tracker.calls(),
        ["start:steam:1", "end:false", "restore"]
    );

    let no_pid = elevated_harness(Ok(power_shell_result(0, "garbage", "")), &quiet());
    let result = no_pid.launcher.launch(&make_game(json!({})), None).await;
    assert_eq!(error_of(&result).kind, LaunchErrorKind::Failed);

    let thrown = elevated_harness(Err("powershell.exe missing".to_string()), &quiet());
    let result = thrown.launcher.launch(&make_game(json!({})), None).await;
    assert_eq!(error_of(&result).kind, LaunchErrorKind::Failed);
    assert!(message_matches(&result, r"powershell\.exe missing"));
}

#[tokio::test]
async fn does_not_retry_a_bat_launch_the_cmd_exe_wrapper_never_needs_elevation() {
    if !have_notepad() {
        return;
    }
    let files = scratch_files();
    let h = elevated_harness(Ok(power_shell_result(0, "1", "")), &quiet());
    let game = make_game(json!({ "launch": { "kind": "exec", "file": files.bat, "args": [] } }));
    let result = h.launcher.launch(&game, None).await;
    assert!(!result.ok);
    assert_eq!(error_of(&result).kind, LaunchErrorKind::Failed);
    assert!(message_matches(&result, "spawn EACCES"));
    assert!(h.scripts.lock().is_empty());
}

// shortcut (.lnk) launches

struct LnkHarness {
    spawns: Spawns,
    launcher: GameLauncher,
}

fn lnk_harness(
    read_shortcut_link: impl Fn(&str) -> anyhow::Result<ShortcutTarget> + Send + Sync + 'static,
) -> LnkHarness {
    let tracker = fake_tracker();
    let spawns: Spawns = Arc::default();
    let launcher = create_game_launcher(deps(
        &tracker,
        &quiet(),
        FakeIo {
            spawn: Some({
                let spawns = spawns.clone();
                Box::new(move |file, args, options| {
                    spawns.lock().push(Spawned {
                        file: file.to_string(),
                        args: args.to_vec(),
                        options: options.clone(),
                    });
                    fake_child(55)
                })
            }),
            read_shortcut_link: Some(Box::new(read_shortcut_link)),
            ..FakeIo::default()
        },
    ));
    LnkHarness { spawns, launcher }
}

fn lnk_game(files: &ScratchFiles) -> Game {
    make_game(json!({
        "launch": { "kind": "exec", "file": files.lnk, "args": [] },
        "user": { "extraArgs": "--extra" }
    }))
}

fn cmd_exe() -> Regex {
    Regex::new(r"cmd\.exe$").expect("a pattern")
}

#[tokio::test]
async fn spawns_the_resolved_target_directly_with_the_shortcut_arguments_and_working_directory() {
    if !have_notepad() {
        return;
    }
    let files = scratch_files();
    let h = lnk_harness(|_| {
        Ok(ShortcutTarget {
            target: notepad(),
            args: Some("-a \"b c\"".to_string()),
            cwd: Some(system32()),
        })
    });
    assert!(h.launcher.launch(&lnk_game(&files), None).await.ok);
    let spawns = h.spawns.lock().clone();
    assert_eq!(spawns.len(), 1);
    assert_eq!(spawns[0].file, notepad());
    assert_eq!(spawns[0].args, strings(&["-a", "b c", "--extra"]));
    assert_eq!(spawns[0].options.cwd, Some(system32()));
    assert!(!spawns[0].options.windows_verbatim_arguments);
}

#[tokio::test]
async fn applies_the_cmd_rules_when_the_shortcut_points_at_a_batch_file() {
    if !have_notepad() {
        return;
    }
    let files = scratch_files();
    let bat = files.bat.clone();
    let h = lnk_harness(move |_| {
        Ok(ShortcutTarget {
            target: bat.clone(),
            args: Some("x & calc".to_string()),
            cwd: None,
        })
    });
    assert!(h.launcher.launch(&lnk_game(&files), None).await.ok);
    let spawned = h.spawns.lock()[0].clone();
    assert!(cmd_exe().is_match(&spawned.file.to_lowercase()));
    assert!(spawned.options.windows_verbatim_arguments);
    assert_eq!(
        spawned.args.last().cloned(),
        Some(format!(
            "\"\"{}\" \"x\" \"&\" \"calc\" \"--extra\"\"",
            files.bat
        ))
    );
    assert_eq!(spawned.options.cwd, Some(files.dir()));

    let bat = files.bat.clone();
    let injected = lnk_harness(move |_| {
        Ok(ShortcutTarget {
            target: bat.clone(),
            args: Some("%USERPROFILE%".to_string()),
            cwd: None,
        })
    });
    let result = injected.launcher.launch(&lnk_game(&files), None).await;
    assert_eq!(error_of(&result).kind, LaunchErrorKind::Failed);
    assert!(message_matches(&result, r"cmd\.exe would interpret"));
    assert!(injected.spawns.lock().is_empty());
}

#[tokio::test]
async fn reports_a_missing_target_and_falls_back_to_start_when_the_shortcut_cannot_be_read() {
    if !have_notepad() {
        return;
    }
    let files = scratch_files();
    let missing = lnk_harness(|_| {
        Ok(ShortcutTarget {
            target: "C:\\gone\\game.exe".to_string(),
            args: None,
            cwd: None,
        })
    });
    let result = missing.launcher.launch(&lnk_game(&files), None).await;
    assert_eq!(error_of(&result).kind, LaunchErrorKind::FileMissing);
    assert!(message_matches(&result, "Shortcut target not found"));
    assert!(missing.spawns.lock().is_empty());

    let unreadable = lnk_harness(|_| Err(anyhow::anyhow!("not a shortcut")));
    assert!(unreadable.launcher.launch(&lnk_game(&files), None).await.ok);
    let spawned = unreadable.spawns.lock()[0].clone();
    assert!(cmd_exe().is_match(&spawned.file.to_lowercase()));
    assert_eq!(
        spawned.args.last().cloned(),
        Some(format!("\"start \"\" \"{}\" \"--extra\"\"", files.lnk))
    );
}

#[tokio::test]
async fn ends_the_running_session_before_a_replacement_launch_and_never_touches_io_on_a_planning_error(
) {
    let tracker = fake_tracker();
    tracker.start(TrackedLaunch::new(make_game(json!({ "id": "steam:1" }))));
    let io_calls = Arc::new(AtomicUsize::new(0));
    let launcher = create_game_launcher(deps(
        &tracker,
        &quiet(),
        FakeIo {
            open_external: Some({
                let io_calls = io_calls.clone();
                Box::new(move |_| {
                    io_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }),
            spawn: Some({
                let io_calls = io_calls.clone();
                Box::new(move |_, _, _| {
                    io_calls.fetch_add(1, Ordering::SeqCst);
                    Err(SpawnError::new("", "unexpected"))
                })
            }),
            ..FakeIo::default()
        },
    ));
    let missing = make_game(json!({
        "id": "manual:gone",
        "launch": { "kind": "exec", "file": "C:\\nope\\gone.exe", "args": [] }
    }));
    let failed = launcher.launch(&missing, None).await;
    assert_eq!(
        failed,
        refusal(
            LaunchErrorKind::FileMissing,
            "Executable not found: C:\\nope\\gone.exe"
        )
    );
    assert_eq!(io_calls.load(Ordering::SeqCst), 0);
    // A plan that cannot even start leaves the running game alone.
    assert_eq!(tracker.calls(), ["start:steam:1"]);

    let next = make_game(json!({
        "id": "steam:2",
        "launch": { "kind": "uri", "uri": "steam://rungameid/2" }
    }));
    assert!(launcher.launch(&next, None).await.ok);
    assert_eq!(io_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        tracker.calls(),
        ["start:steam:1", "end:false", "start:steam:2"]
    );
}

// ---------------------------------------------------------------------------
// Battle.net: the client must be running before `--exec=launch` is sent
// ---------------------------------------------------------------------------

const BATTLENET_CLIENT: &str = "C:\\Battle.net\\Battle.net.exe";

fn battlenet_game() -> Game {
    make_game(json!({
        "id": "battlenet:d3",
        "source": "battlenet",
        "externalId": "d3",
        "launch": { "kind": "exec", "file": notepad(), "args": ["--exec=launch D3"] },
        "tracking": { "mode": "process", "processNames": ["Diablo III64"] },
        "extra": { "productCode": "D3", "launchesViaClient": true, "clientPath": BATTLENET_CLIENT }
    }))
}

fn named_process(name: &str, pid: u32) -> ProcessInfo {
    ProcessInfo {
        pid,
        parent_pid: Some(1),
        name: name.to_string(),
        path: None,
        session_id: 1,
        created_at: None,
    }
}

struct BattlenetHarness {
    spawns: Arc<Mutex<Vec<String>>>,
    sleeps: Arc<Mutex<Vec<u64>>>,
    log: CollectingLog,
    launcher: GameLauncher,
}

/// `client_fails`: the client's spawn answers an error (TS `clientOutcome: 'error'`).
fn battlenet_harness(initial_client_processes: u32, client_fails: bool) -> BattlenetHarness {
    let spawns = Arc::new(Mutex::new(Vec::<String>::new()));
    let sleeps = Arc::new(Mutex::new(Vec::<u64>::new()));
    let log = collecting_log();
    let list = Arc::new(Mutex::new(
        (0..initial_client_processes)
            .map(|i| named_process("Battle.net.exe", 100 + i))
            .collect::<Vec<_>>(),
    ));
    let monitor: ListNamesFn = {
        let list = list.clone();
        Arc::new(move || {
            let list = list.lock().clone();
            async move { Ok(list) }.boxed()
        })
    };
    let launcher = create_game_launcher(GameLauncherDeps {
        monitor: Some(monitor),
        ..deps(
            &fake_tracker(),
            &log.log,
            FakeIo {
                spawn: Some({
                    let spawns = spawns.clone();
                    let list = list.clone();
                    Box::new(move |file, _, _| {
                        let mut spawns = spawns.lock();
                        spawns.push(file.to_string());
                        if file == BATTLENET_CLIENT {
                            if client_fails {
                                return fake_spawn_error("EACCES");
                            }
                            // The client spawns its helper processes shortly after the first poll.
                            *list.lock() = (1..=5)
                                .map(|i| named_process("Battle.net.exe", i))
                                .collect();
                        }
                        fake_child(900 + spawns.len() as u32)
                    })
                }),
                sleep: Some({
                    let sleeps = sleeps.clone();
                    Box::new(move |ms| sleeps.lock().push(ms))
                }),
                ..FakeIo::default()
            },
        )
    });
    BattlenetHarness {
        spawns,
        sleeps,
        log,
        launcher,
    }
}

#[tokio::test]
async fn survives_a_client_that_cannot_be_started_and_sends_the_launch_command_anyway() {
    if !have_notepad() {
        return;
    }
    let h = battlenet_harness(0, true);
    // A failed client start must not fail the launch: it resolves normally.
    let result = h.launcher.launch(&battlenet_game(), None).await;
    assert!(result.ok);
    assert_eq!(*h.spawns.lock(), [BATTLENET_CLIENT.to_string(), notepad()]);
    assert!(h.sleeps.lock().is_empty());
    assert!(h
        .log
        .matches(r"could not start the Battle\.net client .*spawn EACCES"));
}

#[tokio::test]
async fn starts_the_client_waits_for_it_to_settle_and_then_sends_the_launch_command() {
    if !have_notepad() {
        return;
    }
    let h = battlenet_harness(0, false);
    let result = h.launcher.launch(&battlenet_game(), None).await;
    assert!(result.ok);
    assert_eq!(*h.spawns.lock(), [BATTLENET_CLIENT.to_string(), notepad()]);
    assert_eq!(*h.sleeps.lock(), [1_000, 5_000]);
}

#[tokio::test]
async fn launches_straight_away_when_the_client_is_already_running() {
    if !have_notepad() {
        return;
    }
    let h = battlenet_harness(1, false);
    let result = h.launcher.launch(&battlenet_game(), None).await;
    assert!(result.ok);
    assert_eq!(*h.spawns.lock(), [notepad()]);
    assert!(h.sleeps.lock().is_empty());
}

#[tokio::test]
async fn does_not_touch_the_client_for_games_of_other_sources() {
    if !have_notepad() {
        return;
    }
    let h = battlenet_harness(0, false);
    let result = h.launcher.launch(&make_game(json!({})), None).await;
    assert!(result.ok);
    assert_eq!(*h.spawns.lock(), [notepad()]);
}

// ---------------------------------------------------------------------------
// Integration: a real notepad.exe with 'spawned' tracking, a real process monitor, fake library + EventBus
// ---------------------------------------------------------------------------

fn is_notepad(p: &ProcessInfo) -> bool {
    p.name.to_lowercase() == "notepad.exe"
}

async fn stop_processes(pids: &[u32]) -> anyhow::Result<()> {
    if pids.is_empty() {
        return Ok(());
    }
    let ids = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let result = DefaultLaunchIo
        .run_power_shell(
            &format!("Stop-Process -Id {ids} -Force -ErrorAction SilentlyContinue; \"stopped\""),
            RunPowerShellOptions { timeout_ms: 15_000 },
        )
        .await?;
    if !result.stdout.contains("stopped") {
        anyhow::bail!(
            "Stop-Process failed (exit {:?}): {}",
            result.code,
            result.stderr
        );
    }
    Ok(())
}

fn iso_now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn parse_iso(text: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(text)
        .expect("an ISO time")
        .timestamp_millis()
}

struct IntegrationLibrary {
    events: EventBus,
}

impl SessionLibrary for IntegrationLibrary {
    fn begin_session(&self, game_id: &str) -> ActiveSession {
        let started_at = iso_now();
        self.events
            .emit(PlayOutEvent::SessionStarted(SessionStartedPayload {
                game_id: game_id.to_string(),
                started_at: started_at.clone(),
            }));
        ActiveSession {
            session_id: "integration".to_string(),
            game_id: game_id.to_string(),
            started_at,
        }
    }

    fn end_session(&self, active: &ActiveSession, minutes: Option<i64>) -> anyhow::Result<()> {
        let ended_at = iso_now();
        let minutes = minutes.unwrap_or_else(|| {
            let ms = parse_iso(&ended_at) - parse_iso(&active.started_at);
            // Math.round(ms / 60_000), never below 0.
            ((ms as f64 / 60_000.0 + 0.5).floor() as i64).max(0)
        });
        self.events
            .emit(PlayOutEvent::SessionEnded(SessionEndedPayload {
                game_id: active.game_id.clone(),
                started_at: active.started_at.clone(),
                ended_at,
                minutes,
            }));
        Ok(())
    }
}

struct FixedSettings(Settings);

impl SessionSettings for FixedSettings {
    fn get(&self) -> Settings {
        self.0.clone()
    }
}

#[derive(Default)]
struct RecordingWindow {
    calls: Mutex<Vec<String>>,
    minimized: AtomicBool,
}

impl WindowController for RecordingWindow {
    fn minimize(&self) {
        self.calls.lock().push("minimize".to_string());
        self.minimized.store(true, Ordering::SeqCst);
    }

    fn restore(&self) {
        self.calls.lock().push("restore".to_string());
        self.minimized.store(false, Ordering::SeqCst);
    }

    fn is_minimized(&self) -> bool {
        self.minimized.load(Ordering::SeqCst)
    }

    fn focus(&self) {
        self.calls.lock().push("focus".to_string());
    }

    fn is_visible(&self) -> bool {
        true
    }
}

async fn notepad_pids(monitor: &Arc<dyn ProcessMonitor>) -> anyhow::Result<Vec<u32>> {
    Ok(monitor
        .list(None)
        .await?
        .iter()
        .filter(|p| is_notepad(p))
        .map(|p| p.pid)
        .collect())
}

/// The body of the integration test; the caller cleans up whatever this did.
async fn notepad_session(
    log: &CollectingLog,
    monitor: &Arc<dyn ProcessMonitor>,
    before: &HashSet<u32>,
    ours: &Mutex<Vec<u32>>,
) {
    let add = |pid: u32| {
        let mut ours = ours.lock();
        if !ours.contains(&pid) {
            ours.push(pid);
        }
    };
    let events = EventBus::default();
    let started = Arc::new(Mutex::new(Vec::<SessionStartedPayload>::new()));
    let ended = Arc::new(Mutex::new(Vec::<SessionEndedPayload>::new()));
    let _on_started = events.on(PlayOutEventName::SessionStarted, {
        let started = started.clone();
        move |event: &PlayOutEvent| {
            if let PlayOutEvent::SessionStarted(payload) = event {
                started.lock().push(payload.clone());
            }
        }
    });
    let _on_ended = events.on(PlayOutEventName::SessionEnded, {
        let ended = ended.clone();
        move |event: &PlayOutEvent| {
            if let PlayOutEvent::SessionEnded(payload) = event {
                ended.lock().push(payload.clone());
            }
        }
    });
    let mut settings = default_settings();
    settings.ui.minimize_while_playing = true;
    let window = Arc::new(RecordingWindow::default());
    let tracker = create_session_tracker(SessionTrackerDeps {
        library: Arc::new(IntegrationLibrary {
            events: events.clone(),
        }),
        settings: Arc::new(FixedSettings(settings)),
        window: window.clone(),
        monitor: monitor.clone(),
        log: log.log.clone(),
        timing: Some(PartialSessionTiming {
            poll_ms: Some(500),
            grace_ms: Some(15_000),
            linger_ms: Some(1_500),
            stub_window_ms: Some(10_000),
            max_poll_errors: Some(3),
            window_wait_ms: None,
        }),
        clock: None,
    });
    let launcher = create_game_launcher(GameLauncherDeps {
        emulation: no_emulation(),
        tracker: Arc::new(tracker.clone()),
        log: log.log.clone(),
        monitor: None,
        before_launch: None,
        events: None,
        launch_blocked: None,
        before_game_launch: None,
        io: None,
    });

    let game = make_game(json!({}));
    let result = launcher.launch(&game, None).await;
    assert!(result.ok);
    assert_eq!(
        *started.lock(),
        [SessionStartedPayload {
            game_id: game.id.clone(),
            started_at: result.started_at.clone().unwrap_or_default(),
        }]
    );
    let running = launcher.running().expect("a running game");
    assert!(running.pid.is_some());
    assert_eq!(
        running,
        RunningGame {
            game_id: game.id.clone(),
            started_at: result.started_at.clone().unwrap_or_default(),
            pid: running.pid,
            // The launch option started (the game's own launch); the default entry records no program (it may be a
            // store client), so the in-game overlay's gate judges the game's own exe.
            launch_option_id: Some("default".to_string()),
            launched_exe: None,
        }
    );

    wait_until(
        || tracker.current().is_some_and(|session| session.seen) || !ended.lock().is_empty(),
        10_000,
        "the tracker to see notepad",
    )
    .await;
    let pid = tracker.current().and_then(|session| session.pid);
    if let Some(pid) = pid {
        add(pid);
    }
    assert_eq!(*window.calls.lock(), ["minimize"]);

    // On Windows 11 System32\notepad.exe is a stub that starts the Store Notepad and exits, so the process to
    // stop may not be the spawned pid: collect every Notepad that appeared since the snapshot.
    let deadline = chrono::Utc::now().timestamp_millis() + 8_000;
    while chrono::Utc::now().timestamp_millis() < deadline {
        for id in notepad_pids(monitor).await.expect("the process list") {
            if !before.contains(&id) {
                add(id);
            }
        }
        let stub_alive = pid.is_some_and(|pid| monitor.is_pid_alive(pid));
        let other = ours.lock().iter().any(|id| Some(*id) != pid);
        if other || (!stub_alive && !ended.lock().is_empty()) {
            break;
        }
        sleep(500).await;
    }
    let pids = ours.lock().clone();
    stop_processes(&pids).await.expect("the processes stopped");

    wait_until(|| ended.lock().len() == 1, 15_000, "session:ended").await;
    let end = ended.lock()[0].clone();
    assert_eq!(end.game_id, game.id);
    assert_eq!(Some(end.started_at.clone()), result.started_at);
    assert!(end.minutes >= 0);
    assert!(parse_iso(&end.ended_at) >= parse_iso(&end.started_at));
    assert_eq!(launcher.running(), None);
    assert_eq!(tracker.current(), None);
    assert_eq!(*window.calls.lock(), ["minimize", "restore"]);
    assert!(log.matches(r"Notepad is running \("));
    assert!(log.matches("session ended for Notepad"));
    let relevant = Regex::new("spawned process|is running|session ended").expect("a pattern");
    let pid_list = if pids.is_empty() {
        "none".to_string()
    } else {
        pids.iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    };
    let lines = log
        .lines
        .lock()
        .iter()
        .filter(|line| relevant.is_match(line))
        .cloned()
        .collect::<Vec<_>>()
        .join(" | ");
    println!("[launcher] notepad pids {pid_list} (spawned {pid:?}); {lines}");
    launcher.dispose();
}

#[tokio::test]
async fn starts_a_session_sees_notepad_running_and_ends_the_session_once_notepad_is_stopped() {
    if !have_notepad() {
        return;
    }
    let log = collecting_log();
    let monitor = create_process_monitor(&log.log, None);
    let before: HashSet<u32> = notepad_pids(&monitor)
        .await
        .expect("the process list")
        .into_iter()
        .collect();
    let ours = Mutex::new(Vec::<u32>::new());
    // PORT-NOTE: TS used try/finally; the body runs as a future whose panic is caught, so the clean-up below
    // always runs and the failure is raised again after it.
    let outcome = std::panic::AssertUnwindSafe(notepad_session(&log, &monitor, &before, &ours))
        .catch_unwind()
        .await;
    // Never leave a Notepad window behind, whatever the assertions did.
    let mut leftovers = ours.lock().clone();
    for id in notepad_pids(&monitor).await.unwrap_or_default() {
        if !before.contains(&id) && !leftovers.contains(&id) {
            leftovers.push(id);
        }
    }
    if let Err(err) = stop_processes(&leftovers).await {
        eprintln!("[launcher] cleanup failed: {err}");
    }
    monitor.dispose();
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

// ---------------------------------------------------------------------------
// stop(): closing the running game (a streamed game whose viewer left)
// ---------------------------------------------------------------------------

struct StopHarness {
    tracker: Arc<FakeTracker>,
    killed: Arc<Mutex<Vec<u32>>>,
    log: CollectingLog,
    launcher: GameLauncher,
    fail_kill: Arc<Mutex<HashSet<u32>>>,
}

/// PORT-NOTE: TS replaced `Date.now()` with a clock the fake `sleep` advances; the clock is `LaunchIo::now` here.
fn stop_harness() -> StopHarness {
    let tracker = fake_tracker();
    let killed = Arc::new(Mutex::new(Vec::<u32>::new()));
    let fail_kill = Arc::new(Mutex::new(HashSet::<u32>::new()));
    let log = collecting_log();
    let clock = Arc::new(AtomicI64::new(1_000_000));
    let launcher = create_game_launcher(deps(
        &tracker,
        &log.log,
        FakeIo {
            kill_tree: Some({
                let killed = killed.clone();
                let fail_kill = fail_kill.clone();
                Box::new(move |pid| {
                    killed.lock().push(pid);
                    if fail_kill.lock().contains(&pid) {
                        anyhow::bail!("Access is denied.");
                    }
                    Ok(())
                })
            }),
            sleep: Some({
                let clock = clock.clone();
                Box::new(move |ms| {
                    clock.fetch_add(ms as i64, Ordering::SeqCst);
                })
            }),
            now: Some({
                let clock = clock.clone();
                Box::new(move || clock.load(Ordering::SeqCst))
            }),
            ..FakeIo::default()
        },
    ));
    StopHarness {
        tracker,
        killed,
        log,
        launcher,
        fail_kill,
    }
}

fn portal_game() -> Game {
    make_game(json!({
        "id": "steam:620",
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
        "tracking": { "mode": "installDir", "installDir": "C:\\Games\\Portal 2" }
    }))
}

fn portal(pid: u32) -> ProcessInfo {
    ProcessInfo {
        path: Some("C:\\Games\\Portal 2\\portal2.exe".to_string()),
        ..named_process("portal2.exe", pid)
    }
}

#[tokio::test]
async fn does_nothing_when_the_game_is_not_the_running_one() {
    let h = stop_harness();
    assert!(h.launcher.stop("steam:620").await);
    h.tracker
        .start(TrackedLaunch::new(make_game(json!({ "id": "steam:1" }))));
    h.tracker.set_processes(|| Ok(vec![portal(10)]));
    assert!(h.launcher.stop("steam:620").await);
    assert!(h.killed.lock().is_empty());
    assert_eq!(h.tracker.calls(), ["start:steam:1"]);
}

#[tokio::test]
async fn kills_every_game_process_then_ends_the_session_once_none_is_left() {
    let h = stop_harness();
    h.tracker.start(TrackedLaunch::new(portal_game()));
    let mut calls = 0;
    h.tracker.set_processes(move || {
        calls += 1;
        Ok(match calls {
            1 => vec![portal(10), portal(11)],
            2 => vec![portal(11)],
            _ => Vec::new(),
        })
    });
    assert!(h.launcher.stop("steam:620").await);
    assert_eq!(*h.killed.lock(), [10, 11]);
    assert_eq!(h.tracker.calls(), ["start:steam:620", "end:true"]);
    assert_eq!(h.launcher.running(), None);
}

#[tokio::test]
async fn never_kills_playout_the_shell_or_windows_processes_even_when_the_session_matches_them() {
    let h = stop_harness();
    h.tracker.start(TrackedLaunch::new(portal_game()));
    let mut calls = 0;
    h.tracker.set_processes(move || {
        calls += 1;
        Ok(if calls == 1 {
            vec![
                portal(10),
                named_process("PlayOut.exe", std::process::id()),
                named_process("explorer.exe", 20),
                ProcessInfo {
                    path: Some(join(&system32(), "conhost.exe")),
                    ..named_process("conhost.exe", 21)
                },
            ]
        } else {
            vec![named_process("explorer.exe", 20)]
        })
    });
    assert!(h.launcher.stop("steam:620").await);
    assert_eq!(*h.killed.lock(), [10]);
}

#[tokio::test]
async fn keeps_tracking_and_resolves_false_when_the_game_survives_an_elevated_game() {
    let h = stop_harness();
    h.tracker.start(TrackedLaunch::new(portal_game()));
    h.tracker.set_processes(|| Ok(vec![portal(10)]));
    h.fail_kill.lock().insert(10);
    assert!(!h.launcher.stop("steam:620").await);
    assert_eq!(*h.killed.lock(), [10]);
    assert_eq!(h.tracker.calls(), ["start:steam:620"]);
    assert!(h.log.includes("Access is denied."));
    assert!(h.log.includes("may still be running"));
}

#[tokio::test]
async fn falls_back_to_the_spawned_pid_when_the_process_list_fails_and_never_ends_on_a_failed_list()
{
    let h = stop_harness();
    h.tracker.start(TrackedLaunch {
        pid: Some(4242),
        ..TrackedLaunch::new(make_game(json!({ "id": "rom:snes:mario" })))
    });
    let calls = Arc::new(AtomicUsize::new(0));
    h.tracker.set_processes({
        let calls = calls.clone();
        move || {
            if calls.fetch_add(1, Ordering::SeqCst) + 1 < 4 {
                Err(anyhow::anyhow!("cim down"))
            } else {
                Ok(Vec::new())
            }
        }
    });
    assert!(h.launcher.stop("rom:snes:mario").await);
    assert_eq!(*h.killed.lock(), [4242]);
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert_eq!(h.tracker.calls(), ["start:rom:snes:mario", "end:true"]);
}

#[tokio::test]
async fn leaves_a_session_that_was_replaced_meanwhile_alone() {
    let h = stop_harness();
    h.tracker.start(TrackedLaunch::new(portal_game()));
    h.tracker.set_processes({
        let tracker = Arc::downgrade(&h.tracker);
        move || {
            if let Some(tracker) = tracker.upgrade() {
                tracker.start(TrackedLaunch::new(make_game(json!({ "id": "steam:2" }))));
            }
            Ok(vec![portal(10)])
        }
    });
    assert!(h.launcher.stop("steam:620").await);
    assert!(h.killed.lock().is_empty());
    assert_eq!(h.tracker.calls(), ["start:steam:620", "start:steam:2"]);
}

// isProtectedProcess

#[test]
fn protects_playout_low_pids_shell_names_and_anything_under_the_windows_folder() {
    assert!(is_protected_process(
        i64::from(std::process::id()),
        "x.exe",
        None
    ));
    assert!(is_protected_process(4, "System", None));
    assert!(is_protected_process(100, "Explorer.EXE", None));
    assert!(is_protected_process(100, "sunshine.exe", None));
    assert!(is_protected_process(
        100,
        "cmd.exe",
        Some(&join(&system32(), "cmd.exe"))
    ));
    assert!(!is_protected_process(
        100,
        "game.exe",
        Some("D:\\Games\\Windows Game\\game.exe")
    ));
}

// ---------------------------------------------------------------------------
// the before-launch hook
// ---------------------------------------------------------------------------

fn emulator_game(id: &str, system_id: &str) -> Game {
    let rom = system32();
    make_game(json!({
        "id": id,
        "romPath": rom,
        "launch": { "kind": "emulator", "systemId": system_id, "romPath": rom }
    }))
}

fn emulator_run(args: &[&str], emulator_id: &str) -> Arc<FakeEmulation> {
    fake_emulation(Ok(ResolvedLaunch {
        emulator_id: Some(emulator_id.to_string()),
        ..resolved(&notepad(), args)
    }))
}

#[tokio::test]
async fn runs_with_the_emulator_id_and_exe_before_an_emulator_game_is_spawned_and_never_stops_the_launch(
) {
    if !have_notepad() {
        return;
    }
    let rom = system32();
    let game = emulator_game("rom:switch:x", "switch");
    let order = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = collecting_log();
    let fail = Arc::new(AtomicBool::new(false));
    let before_launch: GameBeforeLaunchFn = {
        let order = order.clone();
        let fail = fail.clone();
        Arc::new(
            move |id: &str,
                  exe: &Path,
                  _rom: Option<&str>,
                  _context: Option<BeforeLaunchContext>| {
                order
                    .lock()
                    .push(format!("before:{id}:{}", exe.to_string_lossy()));
                let fail = fail.load(Ordering::SeqCst);
                async move {
                    if fail {
                        anyhow::bail!("no pads");
                    }
                    Ok(())
                }
                .boxed()
            },
        )
    };
    let launcher = create_game_launcher(GameLauncherDeps {
        emulation: emulator_run(&["--fullscreen", &rom], "RYUJINX"),
        before_launch: Some(before_launch),
        ..deps(
            &fake_tracker(),
            &log.log,
            FakeIo {
                spawn: Some({
                    let order = order.clone();
                    Box::new(move |_, _, _| {
                        order.lock().push("spawn".to_string());
                        fake_child(4242)
                    })
                }),
                ..FakeIo::default()
            },
        )
    });
    let expected = [format!("before:RYUJINX:{}", notepad()), "spawn".to_string()];
    assert!(launcher.launch(&game, None).await.ok);
    assert_eq!(*order.lock(), expected);

    fail.store(true, Ordering::SeqCst);
    order.lock().clear();
    assert!(launcher.launch(&game, None).await.ok);
    assert_eq!(*order.lock(), expected);
    assert!(log.includes("before-launch step for RYUJINX failed: no pads"));
}

#[tokio::test]
async fn passes_the_game_file_and_a_second_play_while_the_game_is_still_starting_starts_it_once() {
    if !have_notepad() {
        return;
    }
    let rom = system32();
    let game = emulator_game("rom:ps2:x", "ps2");
    let (release, held) = tokio::sync::oneshot::channel::<()>();
    let held = held.map(|_| ()).shared();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let spawns = Arc::new(AtomicUsize::new(0));
    let log = collecting_log();
    let before_launch: GameBeforeLaunchFn = {
        let calls = calls.clone();
        Arc::new(
            move |id: &str,
                  _exe: &Path,
                  file: Option<&str>,
                  _context: Option<BeforeLaunchContext>| {
                calls
                    .lock()
                    .push(format!("{id}:{}", file.unwrap_or("undefined")));
                let held = held.clone();
                async move {
                    held.await;
                    Ok(())
                }
                .boxed()
            },
        )
    };
    let launcher = create_game_launcher(GameLauncherDeps {
        emulation: emulator_run(&["-batch", &rom], "PCSX2"),
        before_launch: Some(before_launch),
        ..deps(
            &fake_tracker(),
            &log.log,
            FakeIo {
                spawn: Some({
                    let spawns = spawns.clone();
                    Box::new(move |_, _, _| {
                        spawns.fetch_add(1, Ordering::SeqCst);
                        fake_child(4244)
                    })
                }),
                ..FakeIo::default()
            },
        )
    });
    // Both launches are under way (each polled once) before the step is released.
    let (first, second, ()) = tokio::join!(
        launcher.launch(&game, None),
        launcher.launch(&game, None),
        async {
            let _ = release.send(());
        }
    );
    assert!(first.ok);
    assert_eq!(second, first);
    assert_eq!(*calls.lock(), [format!("PCSX2:{rom}")]);
    assert_eq!(spawns.load(Ordering::SeqCst), 1);
    // Started: the next Play is a new launch again.
    launcher.launch(&game, None).await;
    assert_eq!(spawns.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn tells_the_step_how_long_ago_the_same_emulator_last_game_ended_and_its_process() {
    if !have_notepad() {
        return;
    }
    let rom = system32();
    let game = emulator_game("rom:ps2:y", "ps2");
    let contexts = Arc::new(Mutex::new(Vec::<Option<BeforeLaunchContext>>::new()));
    let tracker = fake_tracker();
    let log = collecting_log();
    // PORT-NOTE: TS faked the bus to catch the launcher's listener; the real bus delivers the event here.
    let events = EventBus::default();
    let before_launch: GameBeforeLaunchFn = {
        let contexts = contexts.clone();
        Arc::new(
            move |_id: &str,
                  _exe: &Path,
                  _rom: Option<&str>,
                  context: Option<BeforeLaunchContext>| {
                contexts.lock().push(context);
                async { Ok(()) }.boxed()
            },
        )
    };
    let launcher = create_game_launcher(GameLauncherDeps {
        emulation: emulator_run(&["-batch", &rom], "PCSX2"),
        before_launch: Some(before_launch),
        events: Some(events.clone()),
        ..deps(
            &tracker,
            &log.log,
            FakeIo {
                spawn: Some(Box::new(|_, _, _| fake_child(4245))),
                ..FakeIo::default()
            },
        )
    });
    launcher.launch(&game, None).await;
    // TS `{}`: nothing known.
    assert_eq!(
        contexts.lock()[0].clone().unwrap_or_default(),
        BeforeLaunchContext::default()
    );
    // An emulator game: PlayOut minimizes only once the emulator's window is in front.
    assert_eq!(tracker.launch(0).wait_for_window, Some(true));
    events.emit(PlayOutEvent::SessionEnded(SessionEndedPayload {
        game_id: game.id.clone(),
        ..SessionEndedPayload::default()
    }));
    launcher.launch(&game, None).await;
    let second = contexts.lock()[1].clone().expect("a context");
    let ended_ms_ago = second.ended_ms_ago.expect("how long ago the game ended");
    assert!(ended_ms_ago >= 0);
    assert!(ended_ms_ago < 5000);
    // The ended game's own process: probed instead of a process list.
    assert_eq!(second.pid, Some(4245));
    // That launch runs a game on the emulator again: the earlier end no longer counts for the next one.
    launcher.launch(&game, None).await;
    assert_eq!(
        contexts.lock()[2].clone().unwrap_or_default(),
        BeforeLaunchContext::default()
    );
    launcher.dispose();
}

#[tokio::test]
async fn is_not_called_for_games_that_do_not_start_an_emulator() {
    if !have_notepad() {
        return;
    }
    let called = Arc::new(AtomicUsize::new(0));
    let tracker = fake_tracker();
    let log = collecting_log();
    let before_launch: GameBeforeLaunchFn = {
        let called = called.clone();
        Arc::new(
            move |_id: &str,
                  _exe: &Path,
                  _rom: Option<&str>,
                  _context: Option<BeforeLaunchContext>| {
                called.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }.boxed()
            },
        )
    };
    let launcher = create_game_launcher(GameLauncherDeps {
        before_launch: Some(before_launch),
        ..deps(
            &tracker,
            &log.log,
            FakeIo {
                spawn: Some(Box::new(|_, _, _| fake_child(4243))),
                ..FakeIo::default()
            },
        )
    });
    let game = make_game(json!({ "launch": { "kind": "exec", "file": notepad(), "args": [] } }));
    assert!(launcher.launch(&game, None).await.ok);
    assert_eq!(called.load(Ordering::SeqCst), 0);
    // Not an emulator: PlayOut minimizes as soon as the game runs, as before.
    assert_eq!(tracker.launch(0).wait_for_window, Some(false));
}

// ---------------------------------------------------------------------------
// Launch options (shared launch_options)
// ---------------------------------------------------------------------------

struct OptionFiles {
    launcher: String,
    game: String,
    geck: String,
}

#[derive(Debug, Clone, PartialEq)]
struct OptionSpawn {
    file: String,
    args: Vec<String>,
    cwd: Option<String>,
}

/// The scratch folder goes when this does (TS removed it in `dispose()`).
struct OptionsSetup {
    _scratch: tempfile::TempDir,
    dir: String,
    files: OptionFiles,
    tracker: Arc<FakeTracker>,
    spawns: Arc<Mutex<Vec<OptionSpawn>>>,
    opened: Arc<Mutex<Vec<String>>>,
    before: Arc<Mutex<Vec<String>>>,
    launcher: GameLauncher,
    game: Game,
    _log: CollectingLog,
}

impl OptionsSetup {
    fn dispose(&self) {
        self.launcher.dispose();
    }

    fn spawn_files(&self) -> Vec<String> {
        self.spawns.lock().iter().map(|s| s.file.clone()).collect()
    }

    fn with_user(&self, user: Value) -> Game {
        let mut game = self.game.clone();
        game.user = serde_json::from_value(user).expect("the user data");
        game
    }
}

/// `blocked`: what `launch_blocked` answers for every game (TS `setup({ launchBlocked })`).
fn options_setup(blocked: Option<&'static str>) -> OptionsSetup {
    let scratch = tempfile::Builder::new()
        .prefix("playout-options-")
        .tempdir()
        .expect("a scratch folder");
    let dir = scratch.path().to_string_lossy().into_owned();
    let files = OptionFiles {
        launcher: join(&dir, "FalloutNVLauncher.exe"),
        game: join(&dir, "FalloutNV.exe"),
        geck: join(&dir, "GECK.exe"),
    };
    for file in [&files.launcher, &files.game, &files.geck] {
        std::fs::write(file, "x").expect("a program file");
    }
    let tracker = fake_tracker();
    let spawns = Arc::new(Mutex::new(Vec::<OptionSpawn>::new()));
    let opened = Arc::new(Mutex::new(Vec::<String>::new()));
    let before = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = collecting_log();
    let before_game_launch: GameBeforeGameLaunchFn = {
        let before = before.clone();
        Arc::new(move |game: &Game, _context: BeforeGameLaunchOptions| {
            before.lock().push(game.id.clone());
            async { Ok(None) }.boxed()
        })
    };
    let launch_blocked = blocked.map(|reason| -> LaunchBlockedFn {
        Arc::new(move |_game: &Game| Some(reason.to_string()))
    });
    let launcher = create_game_launcher(GameLauncherDeps {
        before_game_launch: Some(before_game_launch),
        launch_blocked,
        ..deps(
            &tracker,
            &log.log,
            FakeIo {
                spawn: Some({
                    let spawns = spawns.clone();
                    Box::new(move |file, args, options| {
                        let mut spawns = spawns.lock();
                        spawns.push(OptionSpawn {
                            file: file.to_string(),
                            args: args.to_vec(),
                            cwd: options.cwd.clone(),
                        });
                        fake_child(5000 + spawns.len() as u32)
                    })
                }),
                open_external: Some(record_opened(&opened)),
                ..FakeIo::default()
            },
        )
    });
    let game = make_game(json!({
        "id": "gog:1454587428",
        "source": "gog",
        "installDir": dir,
        "exePath": files.launcher,
        "launch": { "kind": "exec", "file": files.launcher, "args": [], "cwd": dir },
        "tracking": { "mode": "installDir", "installDir": dir },
        "launchOptions": [
            {
                "id": "gog:aaaaaaaaaa",
                "name": "Game only",
                "spec": { "kind": "exec", "file": files.game, "args": ["-nolauncher"], "cwd": dir },
                "isPlay": true,
                "source": "store"
            },
            {
                "id": "gog:bbbbbbbbbb",
                "name": "G.E.C.K.",
                "spec": { "kind": "exec", "file": files.geck, "args": ["-editor"], "cwd": dir },
                "isPlay": false,
                "source": "store"
            },
            {
                "id": "xbox:NoAntiCheat",
                "name": "No AC",
                "spec": { "kind": "uwp", "aumid": "Pkg_x!NoAntiCheat" },
                "isPlay": true,
                "source": "store",
                "exePath": "C:\\XboxGames\\X\\Content\\NoAC.exe"
            }
        ]
    }));
    OptionsSetup {
        _scratch: scratch,
        dir,
        files,
        tracker,
        spawns,
        opened,
        before,
        launcher,
        game,
        _log: log,
    }
}

fn option(id: &str) -> Option<LaunchOptions> {
    Some(LaunchOptions {
        launch_option_id: Some(id.to_string()),
        ..LaunchOptions::default()
    })
}

fn streamed() -> Option<LaunchOptions> {
    Some(LaunchOptions {
        streamed: Some(true),
        ..LaunchOptions::default()
    })
}

fn default_entry() -> Option<LaunchedOption> {
    Some(LaunchedOption {
        option_id: "default".to_string(),
        exe: None,
    })
}

#[tokio::test]
async fn starts_the_chosen_option_with_its_file_arguments_and_folder_and_records_it_on_the_session()
{
    let t = options_setup(None);
    let game = t.with_user(json!({ "launch": { "args": { "gog:aaaaaaaaaa": "-windowed" } } }));
    assert!(t.launcher.launch(&game, option("gog:aaaaaaaaaa")).await.ok);
    assert_eq!(
        t.spawns.lock()[0],
        OptionSpawn {
            file: t.files.game.clone(),
            args: strings(&["-nolauncher", "-windowed"]),
            cwd: Some(t.dir.clone()),
        }
    );
    assert_eq!(
        t.tracker.launch(0).launched,
        Some(LaunchedOption {
            option_id: "gog:aaaaaaaaaa".to_string(),
            exe: Some(t.files.game.clone()),
        })
    );
    assert_eq!(t.tracker.launch(0).game.id, game.id);
    assert_eq!(*t.before.lock(), [game.id.clone()]);
    t.dispose();
}

#[tokio::test]
async fn refuses_an_unknown_option_and_starts_nothing() {
    let t = options_setup(None);
    let result = t
        .launcher
        .launch(&t.game, option("user:deadbeef-0000"))
        .await;
    assert!(!result.ok);
    assert!(message_matches(&result, "launch option is gone"));
    assert!(t.spawns.lock().is_empty());
    assert!(t.tracker.calls().is_empty());
    t.dispose();
}

#[tokio::test]
async fn starts_a_tool_without_a_session_or_the_saves_step_even_while_the_game_runs_or_is_blocked()
{
    let t = options_setup(Some("An upgrade is changing this game."));
    t.tracker
        .start(TrackedLaunch::new(make_game(json!({ "id": "steam:1" }))));
    assert_eq!(
        t.launcher.launch(&t.game, option("gog:bbbbbbbbbb")).await,
        LaunchResult {
            ok: true,
            error: None,
            started_at: None,
        }
    );
    let spawned = t.spawns.lock()[0].clone();
    assert_eq!(spawned.file, t.files.geck);
    assert_eq!(spawned.args, strings(&["-editor"]));
    assert_eq!(t.tracker.calls(), ["start:steam:1"]);
    assert!(t.before.lock().is_empty());
    // A play option is still refused while blocked.
    let play = t.launcher.launch(&t.game, option("gog:aaaaaaaaaa")).await;
    assert!(!play.ok);
    t.dispose();
}

#[tokio::test]
async fn starts_the_remembered_choice_without_an_id_a_stream_does_too_even_with_ask_every_time() {
    let t = options_setup(None);
    let game =
        t.with_user(json!({ "launch": { "defaultId": "gog:aaaaaaaaaa", "alwaysAsk": true } }));
    t.launcher.launch(&game, None).await;
    t.launcher.launch(&game, streamed()).await;
    assert_eq!(
        t.spawn_files(),
        [t.files.game.clone(), t.files.game.clone()]
    );
    t.launcher.launch(&t.game, None).await;
    assert_eq!(t.spawns.lock()[2].file, t.files.launcher);
    // The default entry records no program: it may be a store client (the gate judges the game's own exe).
    assert_eq!(t.tracker.launch(2).launched, default_entry());
    t.dispose();
}

#[tokio::test]
async fn never_records_a_store_client_started_by_the_default_entry_gog_galaxy_as_the_launched_program(
) {
    let t = options_setup(None);
    let galaxy = join(&t.dir, "GalaxyClient.exe");
    std::fs::write(&galaxy, "x").expect("the client file");
    let mut game = t.game.clone();
    game.launch = serde_json::from_value(json!({
        "kind": "exec",
        "file": galaxy,
        "args": ["/command=runGame", "/gameId=1454587428"],
        "cwd": t.dir
    }))
    .expect("a launch spec");
    assert!(t.launcher.launch(&game, None).await.ok);
    assert_eq!(t.spawns.lock()[0].file, galaxy);
    assert_eq!(t.tracker.launch(0).launched, default_entry());
    t.dispose();
}

#[tokio::test]
async fn starts_the_default_entry_not_a_tool_the_user_ordered_first_when_no_choice_is_remembered() {
    let t = options_setup(None);
    let game = t.with_user(json!({
        "launch": {
            "order": ["gog:bbbbbbbbbb", "default", "gog:aaaaaaaaaa"],
            "alwaysAsk": true
        }
    }));
    assert!(t.launcher.launch(&game, streamed()).await.ok);
    assert_eq!(t.spawn_files(), [t.files.launcher.clone()]);
    assert_eq!(t.tracker.launch(0).launched, default_entry());
    t.dispose();
}

#[tokio::test]
async fn starts_a_uwp_option_through_its_apps_folder_id_and_records_its_exe() {
    let t = options_setup(None);
    t.launcher.launch(&t.game, option("xbox:NoAntiCheat")).await;
    let spawned = t.spawns.lock()[0].clone();
    assert!(spawned.file.to_lowercase().ends_with("explorer.exe"));
    assert!(spawned
        .args
        .contains(&"shell:AppsFolder\\Pkg_x!NoAntiCheat".to_string()));
    assert_eq!(
        t.tracker.launch(0).launched,
        Some(LaunchedOption {
            option_id: "xbox:NoAntiCheat".to_string(),
            exe: Some("C:\\XboxGames\\X\\Content\\NoAC.exe".to_string()),
        })
    );
    assert_eq!(
        t.tracker.launch(0).game.tracking,
        TrackingSpec::Uwp {
            package_family_name: "Pkg_x".to_string()
        }
    );
    t.dispose();
}

#[tokio::test]
async fn opens_steams_launch_menu_when_the_game_asks_for_it_but_not_for_a_stream() {
    let t = options_setup(None);
    let steam = make_game(json!({
        "id": "steam:976730",
        "source": "steam",
        "launch": { "kind": "uri", "uri": "steam://rungameid/976730" },
        "user": { "launch": { "steamDialog": true } }
    }));
    t.launcher.launch(&steam, None).await;
    t.launcher.launch(&steam, streamed()).await;
    assert_eq!(
        *t.opened.lock(),
        ["steam://launch/976730/Dialog", "steam://rungameid/976730"]
    );
    t.dispose();
}

// Port-only: Node's bare "UNKNOWN" would not say that the program's share cannot be reached.
#[cfg(windows)]
#[test]
fn a_program_on_a_share_that_cannot_be_reached_says_what_windows_said() {
    let system = std::io::Error::from_raw_os_error(53);
    let err = SpawnError::from_io("game.exe", &system);
    assert_eq!(err.code, "UNKNOWN");
    assert_eq!(err.message, format!("spawn game.exe: {system}"));
    let gone = SpawnError::from_io("game.exe", &std::io::Error::from_raw_os_error(2));
    assert_eq!(gone.message, "spawn game.exe ENOENT");
}
