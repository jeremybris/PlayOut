use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::overlay::{OverrideStatus, OverrideStatusState};

use super::io::{HomeButtonIo, RegData, RegValue, RunCommand};
use super::overrides_store::{
    create_overrides_store, GameBarOverrideRecord, OverridesRecord, OverridesSection,
    OverridesStore, SteamClosedRecord, SteamFileRecord, SteamOverrideRecord,
};
use super::steam_guide::{
    account_id_of, create_steam_guide_override, pick_login_user, OnPending, SteamGuideDeps,
    SteamGuideOverride, STEAM_BUSY_MESSAGE,
};
use super::steam_vdf::{find_vdf_key, find_vdf_key_at};
use super::testing::{create_fake_windows, silent_log, FakeWindows, Spawned};
use crate::util::vdf::parse_vdf;

const STEAM: &str = "c:\\program files (x86)\\steam";
const CONFIG: &str = "c:\\program files (x86)\\steam\\config\\config.vdf";
const LOGINUSERS: &str = "c:\\program files (x86)\\steam\\config\\loginusers.vdf";
const LOCAL: &str = "c:\\program files (x86)\\steam\\userdata\\39734373\\config\\localconfig.vdf";
const OTHER_LOCAL: &str =
    "c:\\program files (x86)\\steam\\userdata\\39734474\\config\\localconfig.vdf";
const DATA: &str = "C:\\data\\home-button";
const EXE: &str = "c:\\program files (x86)\\steam\\steam.exe";
const MARKER_FILE: &str = "C:\\data\\home-button\\overrides.json";

const CONFIG_TEXT: &str = "\"InstallConfigStore\"\n{\n\t\"Software\"\n\t{\n\t\t\"Valve\"\n\t\t{\n\t\t\t\"Steam\"\n\t\t\t{\n\t\t\t\t\"AutoUpdateWindowEnabled\"\t\t\"0\"\n\t\t\t}\n\t\t}\n\t}\n}\n";
const LOCAL_TEXT: &str =
    "\"UserLocalConfigStore\"\n{\n\t\"system\"\n\t{\n\t\t\"EnableGameOverlay\"\t\t\"1\"\n\t}\n}\n";
const LOGIN_TEXT: &str = "\"users\"\n{\n\t\"76561198000000101\"\n\t{\n\t\t\"AccountName\"\t\t\"first\"\n\t\t\"timestamp\"\t\t\"1700000000\"\n\t}\n\t\"76561198000000202\"\n\t{\n\t\t\"AccountName\"\t\t\"second\"\n\t\t\"timestamp\"\t\t\"1600000000\"\n\t}\n}\n";

const GUIDE_OFF: &str = "\"Controller_CheckGuideButton\"\t\t\"0\"";
const GUIDE_ON: &str = "\"Controller_CheckGuideButton\"\t\t\"1\"";

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| v.to_string()).collect()
}

fn guide(w: &FakeWindows, path: &str) -> Vec<String> {
    find_vdf_key(
        &w.text(path).unwrap_or_default(),
        "Controller_CheckGuideButton",
    )
    .unwrap()
    .into_iter()
    .map(|e| e.value)
    .collect()
}

fn overlay(w: &FakeWindows, path: &str) -> Vec<String> {
    find_vdf_key(&w.text(path).unwrap_or_default(), "EnableGameOverlay")
        .unwrap()
        .into_iter()
        .map(|e| e.value)
        .collect()
}

fn reg_set(w: &FakeWindows, name: &str, r#type: &str, data: RegData) {
    w.registry.lock().insert(
        name.to_string(),
        RegValue {
            r#type: r#type.to_string(),
            data,
        },
    );
}

fn spawned(w: &FakeWindows) -> Vec<Spawned> {
    w.spawned.lock().clone()
}

/// `w.spawned.map((s) => s.args[0])`.
fn spawned_args(w: &FakeWindows) -> Vec<String> {
    w.spawned.lock().iter().map(|s| s.args[0].clone()).collect()
}

fn start(arg: &str) -> Spawned {
    Spawned {
        file: EXE.to_string(),
        args: vec![arg.to_string()],
    }
}

fn state(state: OverrideStatusState) -> OverrideStatus {
    OverrideStatus {
        state,
        message: None,
    }
}

/// `vi.fn()` passed as onPending: the callback and how often it was called.
fn pending_fn() -> (OnPending, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    (
        Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }),
        calls,
    )
}

/// `vi.waitFor`: lets the background work run until `check` holds.
async fn wait_for(mut check: impl FnMut() -> bool) {
    for _ in 0..100_000 {
        if check() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the condition never held");
}

/// `vi.waitFor` with an async check.
async fn wait_for_async<F, Fut>(mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    for _ in 0..100_000 {
        if check().await {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the condition never held");
}

/// `JSON.parse(w.text(markerFile) ?? '{}').steamClosed`.
fn marker(w: &FakeWindows) -> Option<serde_json::Value> {
    let text = w.text(MARKER_FILE).unwrap_or_else(|| "{}".to_string());
    let record: serde_json::Value = serde_json::from_str(&text).unwrap();
    record.get("steamClosed").cloned()
}

type SleepFn = Arc<dyn Fn(u64) -> BoxFuture<'static, ()> + Send + Sync>;

/// The fake Windows with `sleep` replaced (TypeScript assigned `w.io.sleep`).
struct SleepIo {
    inner: Arc<dyn HomeButtonIo>,
    sleep: SleepFn,
}

#[async_trait]
impl HomeButtonIo for SleepIo {
    fn run(&self) -> RunCommand {
        self.inner.run()
    }
    async fn read_file(&self, path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
        self.inner.read_file(path).await
    }
    async fn write_file(&self, path: &Path, data: &[u8]) -> anyhow::Result<()> {
        self.inner.write_file(path, data).await
    }
    async fn rename(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        self.inner.rename(from, to).await
    }
    async fn copy_file(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        self.inner.copy_file(from, to).await
    }
    async fn mkdir(&self, path: &Path) -> anyhow::Result<()> {
        self.inner.mkdir(path).await
    }
    async fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path).await
    }
    fn spawn_detached(&self, file: &str, args: &[String]) {
        self.inner.spawn_detached(file, args)
    }
    async fn sleep(&self, ms: u64) {
        (self.sleep)(ms).await
    }
    fn env(&self, name: &str) -> Option<String> {
        self.inner.env(name)
    }
}

struct Ctx {
    w: FakeWindows,
    steam: Arc<dyn SteamGuideOverride>,
    store: OverridesStore,
}

fn fake_steam() -> FakeWindows {
    let w = create_fake_windows();
    reg_set(
        &w,
        "hkcu\\software\\valve\\steam|steampath",
        "REG_SZ",
        RegData::Text("c:/program files (x86)/steam".to_string()),
    );
    reg_set(
        &w,
        "hkcu\\software\\valve\\steam\\activeprocess|activeuser",
        "REG_DWORD",
        RegData::Number(0),
    );
    w.set_text(EXE, "MZ");
    w.set_text(CONFIG, CONFIG_TEXT);
    w.set_text(LOGINUSERS, LOGIN_TEXT);
    w.set_text(LOCAL, LOCAL_TEXT);
    w.set_text(OTHER_LOCAL, LOCAL_TEXT);
    w
}

/// The override over `io` (the fake Windows itself, or a wrapper of it).
fn steam_over(io: Arc<dyn HomeButtonIo>, store: &OverridesStore) -> Arc<dyn SteamGuideOverride> {
    let mut deps = SteamGuideDeps::new(io, store.clone(), DATA, silent_log());
    deps.poll_ms = Some(500);
    create_steam_guide_override(deps)
}

fn setup() -> Ctx {
    let w = fake_steam();
    let store = create_overrides_store(Arc::clone(&w.io), DATA);
    let steam = steam_over(Arc::clone(&w.io), &store);
    Ctx { w, steam, store }
}

/// setup() with `io.sleep` replaced by what `sleep` builds from the fake Windows.
fn setup_with_sleep(sleep: impl FnOnce(&FakeWindows) -> SleepFn) -> Ctx {
    let w = fake_steam();
    let io: Arc<dyn HomeButtonIo> = Arc::new(SleepIo {
        inner: Arc::clone(&w.io),
        sleep: sleep(&w),
    });
    let store = create_overrides_store(Arc::clone(&io), DATA);
    let steam = steam_over(io, &store);
    Ctx { w, steam, store }
}

async fn read(store: &OverridesStore) -> OverridesRecord {
    store.read().await.unwrap()
}

async fn steam_files(store: &OverridesStore) -> Vec<SteamFileRecord> {
    read(store).await.steam.expect("a Steam record").files
}

fn originals(entries: &[(&str, Option<&str>)]) -> Option<IndexMap<String, Option<String>>> {
    Some(
        entries
            .iter()
            .map(|(key, value)| (key.to_string(), value.map(str::to_string)))
            .collect(),
    )
}

// --- accountIdOf / pickLoginUser -------------------------------------------------------------------------------------

#[test]
fn converts_a_steam_id64_to_the_userdata_folder_name() {
    assert_eq!(
        account_id_of("76561198000000101"),
        Some("39734373".to_string())
    );
    assert_eq!(account_id_of("76561197960265728"), None);
    assert_eq!(account_id_of("123"), None);
    assert_eq!(account_id_of("7656119798422827x"), None);
}

#[test]
fn prefers_most_recent_then_auto_login_user_then_the_latest_timestamp() {
    let login = parse_vdf(LOGIN_TEXT).unwrap();
    assert_eq!(pick_login_user(&login, None), Some("39734373".to_string()));
    assert_eq!(
        pick_login_user(&login, Some("SECOND")),
        Some("39734474".to_string())
    );
    let recent =
        parse_vdf(&LOGIN_TEXT.replacen("\"second\"", "\"second\"\n\t\t\"mostrecent\"\t\t\"1\"", 1))
            .unwrap();
    assert_eq!(
        pick_login_user(&recent, Some("first")),
        Some("39734474".to_string())
    );
    assert_eq!(
        pick_login_user(&parse_vdf("\"users\"\n{\n}\n").unwrap(), None),
        None
    );
    assert_eq!(
        pick_login_user(&parse_vdf("\"other\"\n{\n}\n").unwrap(), None),
        None
    );
}

// --- Steam Guide override ----------------------------------------------------------------------------------------------

#[tokio::test]
async fn is_missing_without_a_steam_install() {
    let ctx = setup();
    ctx.w.registry.lock().clear();
    assert_eq!(
        ctx.steam.apply(None).await,
        state(OverrideStatusState::Missing)
    );
    let w2 = setup();
    w2.w.files.lock().shift_remove(EXE);
    assert_eq!(
        w2.steam.apply(None).await,
        state(OverrideStatusState::Missing)
    );
}

#[tokio::test]
async fn adds_the_key_to_both_files_when_steam_is_closed_without_touching_steam() {
    let ctx = setup();
    let (pending, calls) = pending_fn();
    assert_eq!(
        ctx.steam.apply(Some(pending)).await,
        state(OverrideStatusState::Applied)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(spawned(&ctx.w), vec![]);
    assert_eq!(guide(&ctx.w, CONFIG), strings(&["0"]));
    assert_eq!(guide(&ctx.w, LOCAL), strings(&["0"]));
    // The other account is left alone.
    assert_eq!(guide(&ctx.w, OTHER_LOCAL), strings(&[]));
    let files: Vec<(String, Option<String>)> = steam_files(&ctx.store)
        .await
        .into_iter()
        .map(|f| (f.path, f.original))
        .collect();
    assert_eq!(
        files,
        vec![(CONFIG.to_string(), None), (LOCAL.to_string(), None)]
    );
    // Backups hold the files as they were.
    assert_eq!(
        ctx.w.text(&format!("{DATA}\\steam-backup\\config.vdf")),
        Some(CONFIG_TEXT.to_string())
    );
    assert_eq!(
        ctx.w
            .text(&format!("{DATA}\\steam-backup\\localconfig-39734373.vdf")),
        Some(LOCAL_TEXT.to_string())
    );
    // No temp file left behind.
    assert!(!ctx
        .w
        .files
        .lock()
        .keys()
        .any(|k| k.ends_with(".playout-tmp")));
}

#[tokio::test]
async fn uses_active_user_before_loginusers_vdf() {
    let ctx = setup();
    reg_set(
        &ctx.w,
        "hkcu\\software\\valve\\steam\\activeprocess|activeuser",
        "REG_DWORD",
        RegData::Number(39734474),
    );
    ctx.steam.apply(None).await;
    assert_eq!(guide(&ctx.w, OTHER_LOCAL), strings(&["0"]));
    assert_eq!(guide(&ctx.w, LOCAL), strings(&[]));
}

#[tokio::test]
async fn reports_already_when_every_file_has_it_off_and_applied_once_play_out_did_it() {
    let ctx = setup();
    ctx.w.set_text(
        CONFIG,
        &CONFIG_TEXT.replacen(
            "\"AutoUpdateWindowEnabled\"",
            "\"Controller_CheckGuideButton\"\t\t\"0\"\n\t\t\t\t\"AutoUpdateWindowEnabled\"",
            1,
        ),
    );
    ctx.w.set_text(
        LOCAL,
        &LOCAL_TEXT
            .replacen(
                "\"system\"",
                "\"Controller_CheckGuideButton\"\t\t\"0\"\n\t\"system\"",
                1,
            )
            .replacen(
                "\"EnableGameOverlay\"\t\t\"1\"",
                "\"EnableGameOverlay\"\t\t\"0\"",
                1,
            ),
    );
    assert_eq!(
        ctx.steam.apply(None).await,
        state(OverrideStatusState::Already)
    );
    assert_eq!(read(&ctx.store).await.steam, None);

    let fresh = setup();
    assert_eq!(
        fresh.steam.apply(None).await,
        state(OverrideStatusState::Applied)
    );
    let commands_before = fresh.w.commands.lock().len();
    assert_eq!(
        fresh.steam.apply(None).await,
        state(OverrideStatusState::Applied)
    );
    // A second apply only reads.
    assert!(!fresh.w.commands.lock()[commands_before..]
        .iter()
        .any(|c| c.contains(&"add".to_string())));
}

#[tokio::test]
async fn closes_a_running_steam_edits_what_it_wrote_on_exit_and_starts_it_again() {
    let ctx = setup();
    ctx.w.processes.lock().insert("steam.exe".to_string());
    ctx.w.set_steam_exit_after(3.0);
    // Steam's exit writes the key as "1" into localconfig.vdf.
    let w = ctx.w.clone();
    ctx.w.set_on_steam_exit(move || {
        w.set_text(
            LOCAL,
            &LOCAL_TEXT.replacen(
                "\"system\"",
                "\"Controller_CheckGuideButton\"\t\t\"1\"\n\t\"system\"",
                1,
            ),
        )
    });
    let (pending, calls) = pending_fn();
    assert_eq!(
        ctx.steam.apply(Some(pending)).await,
        state(OverrideStatusState::Applied)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(spawned(&ctx.w), vec![start("-shutdown"), start("-silent")]);
    assert_eq!(ctx.w.sleep_count(), 3);
    assert_eq!(guide(&ctx.w, LOCAL), strings(&["0"]));
    let files = steam_files(&ctx.store).await;
    assert_eq!(
        files
            .iter()
            .find(|f| f.path == LOCAL)
            .and_then(|f| f.original.clone()),
        Some("1".to_string())
    );
}

#[tokio::test]
async fn never_closes_steam_while_it_runs_a_game_waiting_instead_and_changing_nothing() {
    let ctx = setup();
    ctx.w.processes.lock().insert("steam.exe".to_string());
    reg_set(
        &ctx.w,
        "hkcu\\software\\valve\\steam|runningappid",
        "REG_DWORD",
        RegData::Number(1145360),
    );
    let status = ctx.steam.apply(None).await;
    assert_eq!(
        status,
        OverrideStatus {
            state: OverrideStatusState::Pending,
            message: Some(STEAM_BUSY_MESSAGE.clone()),
        }
    );
    assert_eq!(spawned(&ctx.w), vec![]);
    assert_eq!(guide(&ctx.w, CONFIG), strings(&[]));
    assert_eq!(read(&ctx.store).await.steam, None);
}

#[tokio::test]
async fn never_closes_steam_while_a_play_out_game_runs() {
    let ctx = setup();
    ctx.w.processes.lock().insert("steam.exe".to_string());
    let store = create_overrides_store(Arc::clone(&ctx.w.io), DATA);
    let mut deps = SteamGuideDeps::new(Arc::clone(&ctx.w.io), store, DATA, silent_log());
    deps.game_running = Some(Arc::new(|| true));
    let steam = create_steam_guide_override(deps);
    assert_eq!(steam.apply(None).await.state, OverrideStatusState::Pending);
    assert_eq!(spawned(&ctx.w), vec![]);
}

#[tokio::test]
async fn gives_up_when_steam_does_not_close_in_time_changing_nothing_and_not_starting_it() {
    let ctx = setup();
    ctx.w.processes.lock().insert("steam.exe".to_string());
    ctx.w.set_steam_exit_after(f64::INFINITY);
    let status = ctx.steam.apply(None).await;
    assert_eq!(status.state, OverrideStatusState::Error);
    let message = status.message.unwrap_or_default();
    assert!(message.contains("slow to close (still running after 30 seconds)"));
    assert!(message.contains("not changed"));
    assert!(ctx.w.sleep_count() >= 60);
    // The background watch gives up after 5 more minutes of 2 s polls (150) without starting anything.
    wait_for_async(|| async { read(&ctx.store).await.steam_closed.is_none() }).await;
    assert_eq!(ctx.w.sleep_count(), 60 + 150);
    assert_eq!(guide(&ctx.w, CONFIG), strings(&[]));
    assert_eq!(spawned_args(&ctx.w), strings(&["-shutdown"]));
    assert_eq!(read(&ctx.store).await.steam, None);
}

#[tokio::test]
async fn reports_an_unreadable_config_file_as_an_error_leaving_it_as_it_is() {
    let ctx = setup();
    ctx.w
        .set_text(CONFIG, "\"InstallConfigStore\"\n{\n\t\"Software\"\n");
    let status = ctx.steam.apply(None).await;
    assert_eq!(status.state, OverrideStatusState::Error);
    assert_eq!(
        ctx.w.text(CONFIG),
        Some("\"InstallConfigStore\"\n{\n\t\"Software\"\n".to_string())
    );
}

#[tokio::test]
async fn keeps_the_first_originals_when_the_user_turned_it_back_on_in_steam() {
    let ctx = setup();
    ctx.steam.apply(None).await;
    ctx.w.set_text(
        LOCAL,
        &ctx.w
            .text(LOCAL)
            .unwrap_or_default()
            .replacen(GUIDE_OFF, GUIDE_ON, 1),
    );
    assert_eq!(
        ctx.steam.apply(None).await,
        state(OverrideStatusState::Applied)
    );
    assert_eq!(guide(&ctx.w, LOCAL), strings(&["0"]));
    let originals: Vec<Option<String>> = steam_files(&ctx.store)
        .await
        .into_iter()
        .map(|f| f.original)
        .collect();
    assert_eq!(originals, vec![None, None]);
}

#[tokio::test]
async fn turns_steams_in_game_overlay_off_in_the_accounts_localconfig_vdf_only_and_records_it() {
    let ctx = setup();
    assert_eq!(
        ctx.steam.apply(None).await,
        state(OverrideStatusState::Applied)
    );
    assert_eq!(overlay(&ctx.w, LOCAL), strings(&["0"]));
    assert_eq!(overlay(&ctx.w, CONFIG), strings(&[]));
    assert_eq!(overlay(&ctx.w, OTHER_LOCAL), strings(&["1"]));
    let files = steam_files(&ctx.store).await;
    let local = files.iter().find(|f| f.path == LOCAL).unwrap();
    assert_eq!(
        local.originals,
        originals(&[
            ("Controller_CheckGuideButton", None),
            ("EnableGameOverlay", Some("1")),
        ])
    );
}

#[tokio::test]
async fn adds_the_overlay_key_to_the_system_block_when_steam_has_none_and_removes_it_on_restore() {
    let ctx = setup();
    let bare = "\"UserLocalConfigStore\"\n{\n\t\"friends\"\n\t{\n\t}\n}\n";
    ctx.w.set_text(LOCAL, bare);
    ctx.steam.apply(None).await;
    let system = ["UserLocalConfigStore", "system"];
    let values: Vec<String> = find_vdf_key_at(
        &ctx.w.text(LOCAL).unwrap_or_default(),
        &system,
        "EnableGameOverlay",
    )
    .unwrap()
    .into_iter()
    .map(|e| e.value)
    .collect();
    assert_eq!(values, strings(&["0"]));
    ctx.steam.restore(None).await;
    assert_eq!(overlay(&ctx.w, LOCAL), strings(&[]));
    assert_eq!(guide(&ctx.w, LOCAL), strings(&[]));
}

#[tokio::test]
async fn turns_the_overlay_off_too_where_an_older_play_out_only_changed_the_guide_button_keeping_that_original(
) {
    let ctx = setup();
    // What PlayOut before 0.9.49 left: the Guide key off, recorded with `original` only.
    ctx.w.set_text(
        CONFIG,
        &CONFIG_TEXT.replacen(
            "\"AutoUpdateWindowEnabled\"",
            "\"Controller_CheckGuideButton\"\t\t\"0\"\n\t\t\t\t\"AutoUpdateWindowEnabled\"",
            1,
        ),
    );
    ctx.w.set_text(
        LOCAL,
        &LOCAL_TEXT.replacen(
            "\"system\"",
            "\"Controller_CheckGuideButton\"\t\t\"0\"\n\t\"system\"",
            1,
        ),
    );
    ctx.store
        .set(OverridesSection::Steam(Some(SteamOverrideRecord {
            steam_path: STEAM.to_string(),
            files: vec![
                SteamFileRecord {
                    path: CONFIG.to_string(),
                    original: Some("1".to_string()),
                    originals: None,
                    backup: None,
                },
                SteamFileRecord {
                    path: LOCAL.to_string(),
                    original: None,
                    originals: None,
                    backup: None,
                },
            ],
        })))
        .await
        .unwrap();
    assert_eq!(
        ctx.steam.apply(None).await,
        state(OverrideStatusState::Applied)
    );
    assert_eq!(overlay(&ctx.w, LOCAL), strings(&["0"]));
    let files = steam_files(&ctx.store).await;
    assert_eq!(
        files.iter().find(|f| f.path == LOCAL).unwrap().originals,
        originals(&[
            ("Controller_CheckGuideButton", None),
            ("EnableGameOverlay", Some("1")),
        ])
    );
    assert_eq!(
        ctx.steam.restore(None).await,
        state(OverrideStatusState::Off)
    );
    assert_eq!(guide(&ctx.w, CONFIG), strings(&["1"]));
    assert_eq!(ctx.w.text(LOCAL), Some(LOCAL_TEXT.to_string()));
}

// --- restore -----------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn is_off_with_nothing_recorded() {
    let ctx = setup();
    assert_eq!(
        ctx.steam.restore(None).await,
        state(OverrideStatusState::Off)
    );
    assert!(!ctx.w.commands.lock().iter().any(|c| c[0] == "tasklist.exe"));
}

#[tokio::test]
async fn gives_the_files_back_exactly_as_they_were() {
    let ctx = setup();
    ctx.w.set_text(
        CONFIG,
        &CONFIG_TEXT.replacen(
            "\"AutoUpdateWindowEnabled\"",
            "\"Controller_CheckGuideButton\"\t\t\"1\"\n\t\t\t\t\"AutoUpdateWindowEnabled\"",
            1,
        ),
    );
    let config_before = ctx.w.text(CONFIG);
    ctx.steam.apply(None).await;
    assert_eq!(
        ctx.steam.restore(None).await,
        state(OverrideStatusState::Off)
    );
    assert_eq!(ctx.w.text(CONFIG), config_before);
    assert_eq!(ctx.w.text(LOCAL), Some(LOCAL_TEXT.to_string()));
    assert_eq!(read(&ctx.store).await.steam, None);
}

#[tokio::test]
async fn closes_and_restarts_a_running_steam() {
    let ctx = setup();
    ctx.steam.apply(None).await;
    ctx.w.processes.lock().insert("steam.exe".to_string());
    let (pending, calls) = pending_fn();
    assert_eq!(
        ctx.steam.restore(Some(pending)).await,
        state(OverrideStatusState::Off)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(spawned_args(&ctx.w), strings(&["-shutdown", "-silent"]));
    assert_eq!(ctx.w.text(LOCAL), Some(LOCAL_TEXT.to_string()));
}

#[tokio::test]
async fn leaves_a_value_the_user_changed_since_without_closing_steam() {
    let ctx = setup();
    ctx.steam.apply(None).await;
    ctx.w.processes.lock().insert("steam.exe".to_string());
    for p in [CONFIG, LOCAL] {
        ctx.w.set_text(
            p,
            &ctx.w
                .text(p)
                .unwrap_or_default()
                .replacen(GUIDE_OFF, GUIDE_ON, 1)
                .replacen(
                    "\"EnableGameOverlay\"\t\t\"0\"",
                    "\"EnableGameOverlay\"\t\t\"1\"",
                    1,
                ),
        );
    }
    let changed = ctx.w.text(LOCAL);
    assert_eq!(
        ctx.steam.restore(None).await,
        state(OverrideStatusState::Off)
    );
    assert_eq!(spawned(&ctx.w), vec![]);
    assert_eq!(ctx.w.text(LOCAL), changed);
    assert_eq!(read(&ctx.store).await.steam, None);
}

#[tokio::test]
async fn keeps_the_record_when_steam_does_not_close() {
    let ctx = setup();
    ctx.steam.apply(None).await;
    ctx.w.processes.lock().insert("steam.exe".to_string());
    ctx.w.set_steam_exit_after(f64::INFINITY);
    assert_eq!(
        ctx.steam.restore(None).await.state,
        OverrideStatusState::Error
    );
    assert!(read(&ctx.store).await.steam.is_some());
    assert_eq!(guide(&ctx.w, LOCAL), strings(&["0"]));
}

// --- Steam left closed -------------------------------------------------------------------------------------------------

#[tokio::test]
async fn records_that_steam_was_closed_before_shutdown_and_clears_it_once_steam_is_started_again() {
    let ctx = setup();
    ctx.w.processes.lock().insert("steam.exe".to_string());
    let seen: Arc<Mutex<Option<serde_json::Value>>> = Arc::new(Mutex::new(None));
    let (w, seen_at_exit) = (ctx.w.clone(), Arc::clone(&seen));
    ctx.w
        .set_on_steam_exit(move || *seen_at_exit.lock() = marker(&w));
    assert_eq!(
        ctx.steam.apply(None).await,
        state(OverrideStatusState::Applied)
    );
    let seen = seen.lock().clone().expect("the marker at Steam's exit");
    assert_eq!(seen.get("exe"), Some(&serde_json::json!(EXE)));
    assert!(seen.get("steamClosedAt").is_some_and(|at| at.is_number()));
    assert_eq!(marker(&ctx.w), None);
}

#[tokio::test]
async fn starts_steam_once_it_has_exited_after_a_slow_shutdown_still_reporting_the_error() {
    let ctx = setup();
    ctx.w.processes.lock().insert("steam.exe".to_string());
    // 60 polls of 500 ms time out; Steam exits 5 polls (10 s) into the background watch.
    ctx.w.set_steam_exit_after(65.0);
    let status = ctx.steam.apply(None).await;
    assert_eq!(status.state, OverrideStatusState::Error);
    assert!(status.message.unwrap_or_default().contains("slow to close"));
    assert_eq!(guide(&ctx.w, CONFIG), strings(&[]));
    wait_for(|| spawned_args(&ctx.w) == strings(&["-shutdown", "-silent"])).await;
    assert!(ctx.w.processes.lock().contains("steam.exe"));
    wait_for(|| marker(&ctx.w).is_none()).await;
    assert_eq!(ctx.w.sleep_count(), 65);
    // Nothing was changed and nothing recorded.
    assert_eq!(read(&ctx.store).await.steam, None);
}

#[tokio::test]
async fn changes_nothing_while_it_still_waits_for_a_slow_steam_to_close() {
    // Hold the background watch at its first poll until released.
    let (release, gate) = tokio::sync::watch::channel(false);
    let ctx = setup_with_sleep(|w| {
        let w = w.clone();
        Arc::new(move |ms| -> BoxFuture<'static, ()> {
            let (w, mut gate) = (w.clone(), gate.clone());
            Box::pin(async move {
                if w.sleep_count() >= 60 {
                    let _ = gate.wait_for(|open| *open).await;
                }
                w.io.sleep(ms).await
            })
        })
    });
    ctx.w.processes.lock().insert("steam.exe".to_string());
    ctx.w.set_steam_exit_after(65.0);
    assert_eq!(
        ctx.steam.apply(None).await.state,
        OverrideStatusState::Error
    );
    let second = ctx.steam.apply(None).await;
    assert_eq!(second.state, OverrideStatusState::Error);
    assert!(second
        .message
        .unwrap_or_default()
        .contains("not running again yet"));
    // No second -shutdown, no edit.
    assert_eq!(spawned_args(&ctx.w), strings(&["-shutdown"]));
    assert_eq!(guide(&ctx.w, CONFIG), strings(&[]));
    release.send(true).unwrap();
    wait_for(|| spawned_args(&ctx.w) == strings(&["-shutdown", "-silent"])).await;
    // Once Steam is back, a change goes through again.
    wait_for(|| marker(&ctx.w).is_none()).await;
    // The watch has ended once its task ran on (TypeScript: the promise's `finally`).
    tokio::task::yield_now().await;
    ctx.w.set_steam_exit_after(2.0);
    assert_eq!(
        ctx.steam.apply(None).await,
        state(OverrideStatusState::Applied)
    );
}

#[tokio::test]
async fn at_start_starts_a_steam_that_play_out_closed_and_never_started_again() {
    let ctx = setup();
    ctx.store
        .set(OverridesSection::SteamClosed(Some(SteamClosedRecord {
            steam_closed_at: 1,
            exe: EXE.to_string(),
        })))
        .await
        .unwrap();
    ctx.steam.recover().await;
    assert_eq!(spawned(&ctx.w), vec![start("-silent")]);
    assert_eq!(read(&ctx.store).await.steam_closed, None);
}

#[tokio::test]
async fn at_start_leaves_a_running_steam_alone_and_drops_the_marker() {
    let ctx = setup();
    ctx.w.processes.lock().insert("steam.exe".to_string());
    ctx.store
        .set(OverridesSection::SteamClosed(Some(SteamClosedRecord {
            steam_closed_at: 1,
            exe: EXE.to_string(),
        })))
        .await
        .unwrap();
    ctx.steam.recover().await;
    assert_eq!(spawned(&ctx.w), vec![]);
    assert_eq!(read(&ctx.store).await.steam_closed, None);
}

#[tokio::test]
async fn at_start_does_nothing_without_a_marker() {
    let ctx = setup();
    ctx.steam.recover().await;
    assert_eq!(spawned(&ctx.w), vec![]);
    assert!(ctx.w.commands.lock().is_empty());
}

#[tokio::test]
async fn a_crash_after_shutdown_leaves_the_marker_for_the_next_start() {
    // PlayOut stops while Steam closes: apply never gets to start it.
    let ctx = setup_with_sleep(|_| {
        Arc::new(|_| -> BoxFuture<'static, ()> { Box::pin(std::future::pending::<()>()) })
    });
    ctx.w.processes.lock().insert("steam.exe".to_string());
    let steam = Arc::clone(&ctx.steam);
    let stopped = tokio::spawn(async move {
        steam.apply(None).await;
    });
    wait_for(|| spawned_args(&ctx.w) == strings(&["-shutdown"])).await;
    assert!(marker(&ctx.w).is_some());
    // Steam exits; the next PlayOut finds it closed and starts it.
    ctx.w.processes.lock().shift_remove("steam.exe");
    let instant: Arc<dyn HomeButtonIo> = Arc::new(SleepIo {
        inner: Arc::clone(&ctx.w.io),
        sleep: Arc::new(|_| -> BoxFuture<'static, ()> { Box::pin(async {}) }),
    });
    let next = create_steam_guide_override(SteamGuideDeps::new(
        instant,
        create_overrides_store(Arc::clone(&ctx.w.io), DATA),
        DATA,
        silent_log(),
    ));
    next.recover().await;
    assert_eq!(spawned_args(&ctx.w), strings(&["-shutdown", "-silent"]));
    assert_eq!(marker(&ctx.w), None);
    stopped.abort();
}

// --- overrides store -----------------------------------------------------------------------------------------------------

#[tokio::test]
async fn sets_aside_an_unreadable_record_instead_of_losing_it() {
    let w = create_fake_windows();
    w.set_text(MARKER_FILE, "{not json");
    let store = create_overrides_store(Arc::clone(&w.io), DATA);
    assert_eq!(read(&store).await, OverridesRecord::default());
    assert_eq!(
        w.text(&format!("{MARKER_FILE}.bad")),
        Some("{not json".to_string())
    );
    store
        .set(OverridesSection::GameBar(Some(GameBarOverrideRecord {
            values: IndexMap::from([("A".to_string(), Some(1))]),
            links: None,
        })))
        .await
        .unwrap();
    store
        .set(OverridesSection::Steam(Some(SteamOverrideRecord {
            steam_path: "x".to_string(),
            files: vec![],
        })))
        .await
        .unwrap();
    store.set(OverridesSection::GameBar(None)).await.unwrap();
    let written: serde_json::Value =
        serde_json::from_str(&w.text(MARKER_FILE).unwrap_or_default()).unwrap();
    assert_eq!(
        written,
        serde_json::json!({ "version": 1, "steam": { "steamPath": "x", "files": [] } })
    );
}
