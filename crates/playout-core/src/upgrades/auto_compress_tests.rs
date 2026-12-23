//! Compress games automatically: a PC game that just finished installing goes through the Upgrade menu's Compress game
//! (the upgrades service's 'compress' action), one at a time, never as a sweep of the games installed before.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::DateTime;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{Game, SourceId};
use playout_shared::upgrades::{
    CompressAlgorithm, CompressState, CompressStateState, DllUpgradeState, Dlss5State,
    OptiScalerState, ShaderState, UpgradeAction, UpgradeId, UpgradeRisk, UpgradeStatus,
};
use serde_json::{json, Value};
use tokio::time::Instant;

use super::auto_compress::{
    create_auto_compress_service, AutoCompressDeps, AutoCompressLibrary, AutoCompressService,
    AutoCompressUpgrades, FolderActivity,
};
use super::compress::DEFAULT_COMPRESS_ALGORITHM;
use super::service::UpgradeStatusOptions;
use crate::i18n::t_main;
use crate::logger::Logger;

const DIR: &str = "D:\\Games\\Portal 2";
const MINUTE: u64 = 60_000;

fn make_game(over: Value) -> Game {
    let mut game = json!({
        "id": "steam:620",
        "source": "steam",
        "externalId": "620",
        "platformId": "pc",
        "title": "Portal 2",
        "sortTitle": "portal 2",
        "installed": false,
        "owned": true,
        "launch": { "kind": "uri", "uri": "steam://run/620" },
        "tracking": { "mode": "none" },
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
    if let (Value::Object(game), Value::Object(over)) = (&mut game, over) {
        for (key, value) in over {
            game.insert(key, value);
        }
    }
    serde_json::from_value(game).expect("a valid game")
}

fn portal() -> Game {
    make_game(json!({}))
}

fn portal_installed() -> Game {
    installed(&portal())
}

/// `{ ...game, installed: true, installDir: DIR }`.
fn installed(game: &Game) -> Game {
    let mut game = game.clone();
    game.installed = true;
    game.install_dir = Some(DIR.to_string());
    game
}

fn status_of(game_id: &str) -> UpgradeStatus {
    UpgradeStatus {
        game_id: game_id.to_string(),
        gpu: None,
        risk: UpgradeRisk::default(),
        blocked: None,
        dlls: DllUpgradeState::default(),
        dlss5: Dlss5State::default(),
        shaders: ShaderState::default(),
        optiscaler: OptiScalerState::default(),
        compress: CompressState {
            state: CompressStateState::None,
            size: None,
            on_disk: None,
            estimated_saving: None,
            unavailable: None,
        },
        busy: None,
        scanning: false,
    }
}

fn with_state(game_id: &str, state: CompressStateState) -> UpgradeStatus {
    let mut status = status_of(game_id);
    status.compress.state = state;
    status
}

fn with_blocked(game_id: &str, key: &str) -> UpgradeStatus {
    let mut status = status_of(game_id);
    status.blocked = Some(t_main(key, None));
    status
}

/// What the test changes and what the service did.
#[derive(Default)]
struct World {
    games: IndexMap<String, Game>,
    disabled: bool,
    /// busy_reason (every game) and game_wait_reason / stop_reason (per game).
    wait_busy: Option<String>,
    wait_game: Option<String>,
    wait_stop: Option<String>,
    busy_calls: usize,
    runs: Vec<(String, UpgradeAction)>,
    cancels: Vec<String>,
    /// The freshMeasure option of every upgrade_status call.
    status_opts: Vec<Option<bool>>,
    busy: Vec<String>,
    statuses: HashMap<String, UpgradeStatus>,
    run_error: Option<String>,
    /// Per install folder: its files now, and when it was made (default: made just now, files old).
    activity: HashMap<String, FolderActivity>,
    created: HashMap<String, i64>,
    max_concurrent: usize,
}

type Shared = Arc<Mutex<World>>;

struct FakeLibrary(Shared);

impl AutoCompressLibrary for FakeLibrary {
    fn get_game(&self, id: &str) -> Option<Game> {
        self.0.lock().games.get(id).cloned()
    }

    fn games(&self) -> Vec<Game> {
        self.0.lock().games.values().cloned().collect()
    }
}

struct FakeUpgrades(Shared);

#[async_trait]
impl AutoCompressUpgrades for FakeUpgrades {
    async fn upgrade_status(
        &self,
        game_id: &str,
        opts: Option<UpgradeStatusOptions>,
    ) -> anyhow::Result<UpgradeStatus> {
        let mut world = self.0.lock();
        world.status_opts.push(opts.and_then(|o| o.fresh_measure));
        Ok(world
            .statuses
            .get(game_id)
            .cloned()
            .unwrap_or_else(|| status_of(game_id)))
    }

    async fn run_upgrade(
        &self,
        game_id: &str,
        action: UpgradeAction,
    ) -> anyhow::Result<UpgradeStatus> {
        let id = game_id.to_string();
        {
            let mut world = self.0.lock();
            if let Some(message) = &world.run_error {
                anyhow::bail!(message.clone());
            }
            world.runs.push((id.clone(), action));
            world.busy.push(id.clone());
            world.max_concurrent = world.max_concurrent.max(world.busy.len());
        }
        // The compress takes 10 s.
        let world = self.0.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            world.lock().busy.retain(|other| *other != id);
        });
        Ok(status_of(game_id))
    }

    fn busy_for(&self, game_id: &str) -> Option<UpgradeId> {
        let busy = self.0.lock().busy.iter().any(|id| id == game_id);
        busy.then_some(UpgradeId::Compress)
    }

    async fn cancel_upgrade(&self, game_id: &str) {
        let mut world = self.0.lock();
        world.cancels.push(game_id.to_string());
        world.busy.retain(|id| id != game_id);
    }
}

struct Harness {
    world: Shared,
    service: AutoCompressService,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

fn ms_of(date: &str) -> i64 {
    DateTime::parse_from_rfc3339(date)
        .unwrap()
        .timestamp_millis()
}

fn harness(initial: Vec<Game>) -> Harness {
    harness_with(initial, |_| {})
}

fn harness_with(initial: Vec<Game>, opts: impl FnOnce(&mut AutoCompressDeps)) -> Harness {
    let world: Shared = Arc::default();
    world.lock().games = initial.into_iter().map(|g| (g.id.clone(), g)).collect();
    // The clock follows tokio's (paused) one.
    let start = Instant::now();
    let base = ms_of("2026-11-27T12:00:00Z");
    let now: Arc<dyn Fn() -> i64 + Send + Sync> =
        Arc::new(move || base + start.elapsed().as_millis() as i64);
    let w = || world.clone();
    let (enabled, busy, wait, stop, activity, created) = (w(), w(), w(), w(), w(), w());
    let clock = now.clone();
    let mut deps = AutoCompressDeps {
        enabled: Arc::new(move || !enabled.lock().disabled),
        library: Arc::new(FakeLibrary(w())),
        upgrades: Arc::new(FakeUpgrades(w())),
        busy_reason: Arc::new(move || {
            let mut world = busy.lock();
            world.busy_calls += 1;
            let reason = world.wait_busy.clone();
            async move { reason }.boxed()
        }),
        game_wait_reason: Arc::new(move |_: &Game| {
            let reason = wait.lock().wait_game.clone();
            async move { reason }.boxed()
        }),
        stop_reason: Arc::new(move |_: &Game| {
            let reason = stop.lock().wait_stop.clone();
            async move { reason }.boxed()
        }),
        folder_activity: Arc::new(move |dir: &Path| {
            let known = activity
                .lock()
                .activity
                .get(&*dir.to_string_lossy())
                .copied();
            let answer = known.unwrap_or(FolderActivity {
                files: 10,
                bytes: 1000,
                newest: 0.0,
            });
            async move { Some(answer) }.boxed()
        }),
        folder_created_at: Arc::new(move |dir: &Path| {
            let known = created.lock().created.get(&*dir.to_string_lossy()).copied();
            let answer = known.unwrap_or_else(|| clock());
            async move { Some(answer) }.boxed()
        }),
        log: Logger::silent(),
        now: Some(now.clone()),
        retry_ms: Some(MINUTE),
        max_wait_ms: None,
        poll_ms: Some(1_000),
        settle_ms: Some(0),
    };
    opts(&mut deps);
    Harness {
        service: create_auto_compress_service(deps),
        world,
        now,
    }
}

impl Harness {
    fn world(&self) -> parking_lot::MutexGuard<'_, World> {
        self.world.lock()
    }

    fn set_game(&self, game: Game) {
        self.world().games.insert(game.id.clone(), game);
    }

    fn set_status(&self, status: UpgradeStatus) {
        self.world().statuses.insert(status.game_id.clone(), status);
    }

    fn set_activity(&self, files: i64, bytes: i64) {
        let newest = self.now() as f64;
        self.world().activity.insert(
            DIR.to_string(),
            FolderActivity {
                files,
                bytes,
                newest,
            },
        );
    }

    fn set_created(&self, dir: &str, ms: i64) {
        self.world().created.insert(dir.to_string(), ms);
    }

    fn now(&self) -> i64 {
        (self.now)()
    }

    fn run_ids(&self) -> Vec<String> {
        self.world().runs.iter().map(|(id, _)| id.clone()).collect()
    }
}

/// `vi.advanceTimersByTimeAsync(ms)`: every timer due by then fires in turn, and what they started settles.
async fn advance(ms: u64) {
    if ms > 0 {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn compresses_a_game_that_just_finished_installing_with_the_existing_compress_action() {
    let h = harness(vec![portal()]);
    h.set_game(portal_installed());
    h.service.install_finished("steam:620");
    advance(0).await;
    assert_eq!(
        h.world().runs,
        [(
            "steam:620".to_string(),
            UpgradeAction::Compress {
                algorithm: DEFAULT_COMPRESS_ALGORITHM
            }
        )]
    );
    assert_eq!(DEFAULT_COMPRESS_ALGORITHM, CompressAlgorithm::Xpress8k);
    // The compression state comes from a measure of the folder now, never a kept one (a reinstall).
    assert_eq!(h.world().status_opts, [Some(true)]);
}

#[tokio::test(start_paused = true)]
async fn compresses_a_library_game_that_goes_from_not_installed_to_installed_in_a_store_scanned_before(
) {
    let h = harness(vec![portal()]);
    h.service.source_scanned(SourceId::Steam);
    advance(MINUTE).await;
    h.set_game(portal_installed());
    h.service.library_changed();
    advance(0).await;
    assert_eq!(h.run_ids(), ["steam:620"]);
}

#[tokio::test(start_paused = true)]
async fn a_stores_first_scan_of_the_run_is_not_an_install() {
    let h = harness(Vec::new());
    // The owned list arrives first: a record that is not installed.
    h.set_game(portal());
    h.service.library_changed();
    // The store's first installed scan of the run marks it installed (installed long ago).
    h.set_game(portal_installed());
    h.service.library_changed();
    h.service.source_scanned(SourceId::Steam);
    advance(2 * MINUTE).await;
    assert!(h.run_ids().is_empty());
    assert!(h.service.pending().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_game_that_only_briefly_looked_uninstalled_is_not_a_new_install_a_reinstall_is() {
    let h = harness(vec![portal_installed()]);
    h.service.source_scanned(SourceId::Steam);
    // Its folder was made long ago.
    h.set_created(DIR, ms_of("2025-01-01T00:00:00Z"));
    advance(MINUTE).await;
    h.service.library_changed();
    // A repair hides it for a moment.
    let hidden = make_game(json!({ "installDir": DIR }));
    h.set_game(hidden.clone());
    h.service.library_changed();
    h.set_game(portal_installed());
    h.service.library_changed();
    advance(0).await;
    assert!(h.run_ids().is_empty());
    // Uninstalled and installed again: a new folder.
    h.set_game(hidden);
    h.service.library_changed();
    advance(MINUTE).await;
    h.set_created(DIR, h.now());
    h.set_game(portal_installed());
    h.service.library_changed();
    advance(0).await;
    assert_eq!(h.run_ids(), ["steam:620"]);
}

#[tokio::test(start_paused = true)]
async fn never_sweeps_the_games_already_installed_also_when_switched_on_later() {
    let h = harness(vec![portal_installed()]);
    h.service.source_scanned(SourceId::Steam);
    h.world().disabled = true;
    h.service.library_changed();
    h.world().disabled = false;
    h.service.library_changed();
    advance(2 * MINUTE).await;
    assert!(h.run_ids().is_empty());
}

#[tokio::test(start_paused = true)]
async fn does_nothing_while_it_is_off_an_install_finished_then_is_not_compressed_later() {
    let h = harness(vec![portal()]);
    h.service.source_scanned(SourceId::Steam);
    h.world().disabled = true;
    h.set_game(portal_installed());
    h.service.install_finished("steam:620");
    h.service.library_changed();
    h.world().disabled = false;
    advance(2 * MINUTE).await;
    assert!(h.run_ids().is_empty());
}

#[tokio::test(start_paused = true)]
async fn new_installed_games_count_only_after_the_store_was_scanned_once_in_this_run() {
    let h = harness(Vec::new());
    let epic = |id: &str, dir: &str| {
        make_game(json!({ "id": id, "source": "epic", "installed": true, "installDir": dir }))
    };
    h.set_game(epic("epic:a", "D:\\A"));
    h.service.library_changed();
    h.service.new_games(SourceId::Epic, &["epic:a".to_string()]);
    h.service.source_scanned(SourceId::Epic);
    advance(MINUTE).await;
    assert!(h.run_ids().is_empty());
    h.set_game(epic("epic:b", "D:\\B"));
    h.service.library_changed();
    h.service.new_games(SourceId::Epic, &["epic:b".to_string()]);
    advance(0).await;
    assert_eq!(h.run_ids(), ["epic:b"]);
}

#[tokio::test(start_paused = true)]
async fn old_games_found_on_a_drive_plugged_in_later_are_not_new_installs() {
    let h = harness(Vec::new());
    h.service.source_scanned(SourceId::Steam);
    advance(MINUTE).await;
    let dir = "E:\\SteamLibrary\\Old";
    h.set_created(dir, ms_of("2024-05-01T00:00:00Z"));
    h.set_game(make_game(
        json!({ "id": "steam:old", "installed": true, "installDir": dir }),
    ));
    h.service.library_changed();
    h.service
        .new_games(SourceId::Steam, &["steam:old".to_string()]);
    advance(2 * MINUTE).await;
    assert!(h.run_ids().is_empty());
    assert!(h.service.pending().is_empty());
}

#[tokio::test(start_paused = true)]
async fn skips_rom_games_games_of_another_pc_and_what_compress_refuses_or_already_did() {
    let rom = make_game(json!({ "id": "rom:ps2:1", "source": "rom" }));
    let remote = make_game(json!({
        "id": "steam:1",
        "remote": {
            "hostId": "h",
            "hostName": "Host",
            "hostGameId": "steam:1",
            "streamable": true,
            "downloadable": false
        }
    }));
    let mut games = vec![rom.clone(), remote.clone()];
    games.extend((2..=5).map(|n| make_game(json!({ "id": format!("steam:{n}") }))));
    let h = harness(games.clone());
    h.service.source_scanned(SourceId::Steam);
    h.service.source_scanned(SourceId::Rom);
    for g in &games {
        h.set_game(installed(g));
    }
    h.set_status(with_blocked("steam:2", "mainUpgrades.blocked.notPcGame"));
    let mut ntfs = status_of("steam:3");
    ntfs.compress.unavailable = Some("Not an NTFS drive".to_string());
    h.set_status(ntfs);
    h.set_status(with_state("steam:4", CompressStateState::Compressed));
    h.set_status(with_state("steam:5", CompressStateState::Partial));
    h.service.library_changed();
    for g in [&rom, &remote] {
        h.service.install_finished(&g.id);
    }
    advance(2 * MINUTE).await;
    // The four others were looked at, and left as they are.
    assert_eq!(h.world().status_opts.len(), 4);
    assert!(h.run_ids().is_empty());
    assert!(h.service.pending().is_empty());
}

#[tokio::test(start_paused = true)]
async fn leaves_games_with_anti_cheat_tags_or_files_alone_the_upgrade_menu_warns_first() {
    let a = make_game(json!({ "id": "steam:a" }));
    let b = make_game(json!({ "id": "steam:b" }));
    let h = harness(vec![a.clone(), b.clone()]);
    let mut tagged = status_of("steam:a");
    tagged.risk.tags = vec!["PvP".to_string()];
    h.set_status(tagged);
    let mut protected = status_of("steam:b");
    protected.risk.anti_cheat = vec!["EasyAntiCheat".to_string()];
    h.set_status(protected);
    h.set_game(installed(&a));
    h.set_game(installed(&b));
    h.service.install_finished("steam:a");
    h.service.install_finished("steam:b");
    advance(2 * MINUTE).await;
    assert!(h.run_ids().is_empty());
    assert!(h.service.pending().is_empty());
}

#[tokio::test(start_paused = true)]
async fn waits_while_a_game_runs_or_the_store_still_updates_it_then_compresses() {
    let h = harness(vec![portal()]);
    h.world().wait_busy = Some("a game is running".to_string());
    h.set_game(portal_installed());
    h.service.install_finished("steam:620");
    advance(0).await;
    assert!(h.run_ids().is_empty());
    h.world().wait_busy = None;
    h.world().wait_game = Some("Steam is downloading or updating it".to_string());
    advance(MINUTE).await;
    assert!(h.run_ids().is_empty());
    assert_eq!(h.service.pending(), ["steam:620"]);
    h.world().wait_game = None;
    advance(MINUTE).await;
    assert_eq!(h.run_ids(), ["steam:620"]);
}

#[tokio::test(start_paused = true)]
async fn a_game_started_between_the_checks_and_the_compress_waits_instead_of_being_dropped() {
    let h = harness(vec![portal()]);
    h.set_game(portal_installed());
    // The status already sees the game running.
    h.set_status(with_blocked("steam:620", "mainUpgrades.blocked.closeGame"));
    h.service.install_finished("steam:620");
    advance(0).await;
    assert_eq!(h.service.pending(), ["steam:620"]);
    // Then run_upgrade itself sees it running.
    h.world().statuses.clear();
    h.world().run_error = Some(t_main("mainUpgrades.blocked.closeGame", None));
    advance(MINUTE).await;
    assert_eq!(h.service.pending(), ["steam:620"]);
    h.world().run_error = None;
    advance(MINUTE).await;
    assert_eq!(h.run_ids(), ["steam:620"]);
}

#[tokio::test(start_paused = true)]
async fn waits_until_the_folder_has_stopped_changing_stores_with_no_still_writing_signal() {
    let h = harness_with(vec![portal()], |d| d.settle_ms = Some(5 * 60_000));
    h.set_game(make_game(
        json!({ "installed": true, "installDir": DIR, "source": "battlenet" }),
    ));
    h.set_activity(10, 1000);
    h.service.install_finished("steam:620");
    advance(3 * MINUTE).await;
    // Still writing.
    h.set_activity(12, 5000);
    advance(4 * MINUTE).await;
    assert!(h.run_ids().is_empty());
    // Five minutes without a change.
    advance(2 * MINUTE).await;
    assert_eq!(h.run_ids(), ["steam:620"]);
}

#[tokio::test(start_paused = true)]
async fn gives_a_waiting_game_up_after_the_longest_wait_bounded() {
    let h = harness_with(vec![portal()], |d| d.max_wait_ms = Some(5 * 60_000));
    h.world().wait_busy = Some("a game is running".to_string());
    h.set_game(portal_installed());
    h.service.install_finished("steam:620");
    advance(6 * MINUTE).await;
    assert!(h.service.pending().is_empty());
    h.world().wait_busy = None;
    advance(5 * MINUTE).await;
    assert!(h.run_ids().is_empty());
}

#[tokio::test(start_paused = true)]
async fn asks_what_holds_every_game_back_once_per_look_not_once_per_game() {
    let games: Vec<Game> = ["a", "b", "c"]
        .iter()
        .map(|id| make_game(json!({ "id": format!("steam:{id}") })))
        .collect();
    let h = harness(games.clone());
    h.world().wait_busy = Some("a Convert run is under way".to_string());
    for g in &games {
        h.set_game(installed(g));
        h.service.install_finished(&g.id);
    }
    advance(0).await;
    assert_eq!(h.world().busy_calls, 1);
}

#[tokio::test(start_paused = true)]
async fn compresses_one_game_at_a_time_a_game_queued_meanwhile_goes_right_after() {
    let a = make_game(json!({ "id": "steam:a" }));
    let b = make_game(json!({ "id": "steam:b" }));
    let h = harness(vec![a.clone(), b.clone()]);
    h.set_game(installed(&a));
    h.service.install_finished("steam:a");
    advance(0).await;
    assert_eq!(h.run_ids(), ["steam:a"]);
    assert!(h.service.compressing("steam:a"));
    h.set_game(installed(&b));
    h.service.install_finished("steam:b");
    advance(5_000).await;
    assert_eq!(h.run_ids(), ["steam:a"]);
    // a ends at 10 s; b starts then, not a retry period later.
    advance(7_000).await;
    assert_eq!(h.run_ids(), ["steam:a", "steam:b"]);
    assert!(!h.service.compressing("steam:a"));
    assert_eq!(h.world().max_concurrent, 1);
}

#[tokio::test(start_paused = true)]
async fn stops_a_running_compress_when_a_game_starts_or_steam_writes_into_it_and_goes_on_later() {
    let h = harness(vec![portal()]);
    h.set_game(portal_installed());
    h.service.install_finished("steam:620");
    advance(0).await;
    assert_eq!(h.run_ids().len(), 1);
    h.world().wait_stop = Some("a game is running".to_string());
    advance(2_000).await;
    assert_eq!(h.world().cancels, ["steam:620"]);
    assert_eq!(h.service.pending(), ["steam:620"]);
    // The stopped compress left it partly compressed: this run's own, so it goes on.
    h.set_status(with_state("steam:620", CompressStateState::Partial));
    h.world().wait_stop = None;
    advance(MINUTE).await;
    assert_eq!(h.run_ids().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_game_queued_twice_is_compressed_once() {
    let h = harness(vec![portal()]);
    h.service.source_scanned(SourceId::Steam);
    advance(1_000).await;
    h.set_game(portal_installed());
    h.service.library_changed();
    h.service.install_finished("steam:620");
    advance(30_000).await;
    h.service.library_changed();
    advance(2 * MINUTE).await;
    assert_eq!(h.run_ids().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn switching_it_off_drops_the_games_still_waiting() {
    let h = harness(vec![portal()]);
    h.world().wait_busy = Some("a game is running".to_string());
    h.set_game(portal_installed());
    h.service.install_finished("steam:620");
    advance(0).await;
    h.world().disabled = true;
    h.world().wait_busy = None;
    advance(MINUTE).await;
    assert!(h.run_ids().is_empty());
    assert!(h.service.pending().is_empty());
}
