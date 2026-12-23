//! Steam's "Guide button focuses Steam" and "Enable the Steam Overlay while in-game" (docs/home-overlay.md, "Steam and
//! Game Bar overrides"): both off, so the Home button opens only PlayOut's overlay and Steam's never shows over a game.
//!
//! The overlay setting is `"EnableGameOverlay" "1"/"0"` in the account's localconfig.vdf, UserLocalConfigStore > system
//! (Steam's own settings table in steamui.dll maps "enable_overlay" to "system\\EnableGameOverlay"); absent means on.
//!
//! The setting is `"Controller_CheckGuideButton" "1"/"0"`; absent means on. Valve documents neither the key nor its
//! file, and sources disagree: older clients keep it in `<Steam>\config\config.vdf` (InstallConfigStore > Software >
//! Valve > Steam), newer ones per account in `userdata\<accountId>\config\localconfig.vdf` (UserLocalConfigStore). So
//! both files are edited: wherever the key is, its value changes; where it is absent, it is added in that file's
//! block.
//!
//! Steam reads these files when it starts and writes them over when it exits, so an edit while it runs is lost. When
//! Steam runs it is asked to close (`steam.exe -shutdown`, Steam's own save), the files are read again after it has
//! exited (its exit wrote them), edited, and Steam is started again with `-silent`. It is never killed: a forced kill
//! skips Steam's save of everything else.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::overlay::{OverrideStatus, OverrideStatusState};
use playout_shared::translate_vars;
use regex::Regex;

use super::combo::{date_now, ComboClock};
use super::io::{
    reg_query, running_processes, win32_join, win32_normalize, write_file_atomic, HomeButtonIo,
    RegData,
};
use super::overrides_store::{
    OverridesSection, OverridesStore, SteamClosedRecord, SteamFileRecord, SteamOverrideRecord,
};
use super::steam_vdf::{
    decode_vdf, encode_vdf, find_vdf_key, find_vdf_key_at, remove_vdf_key, remove_vdf_key_at,
    set_vdf_key, set_vdf_key_at, VdfSetResult,
};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::vdf::{parse_vdf, vdf_get, vdf_number, vdf_string, VdfObject, VdfValue};

pub const STEAM_GUIDE_KEY: &str = "Controller_CheckGuideButton";
/// Steam's "Enable the Steam Overlay while in-game" (UserLocalConfigStore > system in localconfig.vdf).
pub const STEAM_OVERLAY_KEY: &str = "EnableGameOverlay";
const STEAM_ID64_BASE: u64 = 76_561_197_960_265_728;
const CONFIG_BLOCK: [&str; 4] = ["InstallConfigStore", "Software", "Valve", "Steam"];
const LOCAL_BLOCK: [&str; 1] = ["UserLocalConfigStore"];
const LOCAL_SYSTEM_BLOCK: [&str; 2] = ["UserLocalConfigStore", "system"];

/// One key PlayOut sets to "0". `exact`: only where it sits directly in `block` (EnableGameOverlay); otherwise
/// wherever it is, added in `block` when absent (the Guide button key, whose block differs between Steam versions).
#[derive(Debug, Clone, Copy)]
struct SteamSetting {
    key: &'static str,
    block: &'static [&'static str],
    exact: bool,
}

static CONFIG_SETTINGS: [SteamSetting; 1] = [SteamSetting {
    key: STEAM_GUIDE_KEY,
    block: &CONFIG_BLOCK,
    exact: false,
}];
static LOCAL_SETTINGS: [SteamSetting; 2] = [
    SteamSetting {
        key: STEAM_GUIDE_KEY,
        block: &LOCAL_BLOCK,
        exact: false,
    },
    SteamSetting {
        key: STEAM_OVERLAY_KEY,
        block: &LOCAL_SYSTEM_BLOCK,
        exact: true,
    },
];

static LOCALCONFIG_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)localconfig\.vdf$").expect("a constant pattern"));

fn settings_of_path(path: &str) -> &'static [SteamSetting] {
    if LOCALCONFIG_PATH.is_match(path) {
        &LOCAL_SETTINGS
    } else {
        &CONFIG_SETTINGS
    }
}

fn values_of(text: &str, s: &SteamSetting) -> anyhow::Result<Vec<String>> {
    let entries = if s.exact {
        find_vdf_key_at(text, s.block, s.key)?
    } else {
        find_vdf_key(text, s.key)?
    };
    Ok(entries.into_iter().map(|e| e.value).collect())
}

fn set_setting(text: &str, s: &SteamSetting, value: &str) -> anyhow::Result<VdfSetResult> {
    Ok(if s.exact {
        set_vdf_key_at(text, s.block, s.key, value)?
    } else {
        set_vdf_key(text, s.key, value, s.block)?
    })
}

fn remove_setting(text: &str, s: &SteamSetting) -> anyhow::Result<String> {
    Ok(if s.exact {
        remove_vdf_key_at(text, s.block, s.key)?.text
    } else {
        remove_vdf_key(text, s.key)?.text
    })
}

/// What a file entry of the record says PlayOut found before its edits, per key (older records: the Guide key only).
fn originals_of(file: &SteamFileRecord) -> IndexMap<String, Option<String>> {
    match &file.originals {
        Some(originals) => originals.clone(),
        None => IndexMap::from([(STEAM_GUIDE_KEY.to_string(), file.original.clone())]),
    }
}

const STEAM_KEY: &str = "HKCU\\Software\\Valve\\Steam";

/// Called when Steam has to close first.
pub type OnPending = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct SteamGuideDeps {
    pub io: Arc<dyn HomeButtonIo>,
    pub store: OverridesStore,
    /// Backups of the files go in `<dataDir>\steam-backup`.
    pub data_dir: String,
    pub log: Logger,
    /// How long Steam gets to close (default 30 s).
    pub shutdown_timeout_ms: Option<u64>,
    /// A PlayOut game is running: Steam is not closed then (it could take the game with it).
    pub game_running: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub poll_ms: Option<u64>,
    /// After a timed-out close: how often to look whether Steam has exited (default 2 s)...
    pub slow_exit_poll_ms: Option<u64>,
    /// ...and for how long (default 5 minutes), to start it again once it has.
    pub slow_exit_watch_ms: Option<u64>,
    pub now: Option<ComboClock>,
}

impl SteamGuideDeps {
    /// The required dependencies, everything else at its default.
    pub fn new(
        io: Arc<dyn HomeButtonIo>,
        store: OverridesStore,
        data_dir: &str,
        log: Logger,
    ) -> Self {
        SteamGuideDeps {
            io,
            store,
            data_dir: data_dir.to_string(),
            log,
            shutdown_timeout_ms: None,
            game_running: None,
            poll_ms: None,
            slow_exit_poll_ms: None,
            slow_exit_watch_ms: None,
            now: None,
        }
    }
}

// PORT-NOTE: a trait, not a struct of closures: the service takes a replacement (its tests pass a fake).
#[async_trait]
pub trait SteamGuideOverride: Send + Sync {
    /// Turn the setting off. `on_pending` is called when Steam has to close first (that can take a while).
    async fn apply(&self, on_pending: Option<OnPending>) -> OverrideStatus;
    /// Put back what PlayOut changed, where the value is still PlayOut's. 'off' when done.
    async fn restore(&self, on_pending: Option<OnPending>) -> OverrideStatus;
    /// At start, before apply/restore: when PlayOut quit or crashed after asking Steam to close and before starting
    /// it again (the store still holds the steamClosed marker), start Steam if it is not running. Never fails.
    async fn recover(&self);
}

static STEAM_ID64: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{17}$").expect("a constant pattern"));

/// The account id (userdata folder name) of a SteamID64; None when it is not one.
pub fn account_id_of(steam_id64: &str) -> Option<String> {
    if !STEAM_ID64.is_match(steam_id64) {
        return None;
    }
    let id = steam_id64
        .parse::<u64>()
        .ok()?
        .checked_sub(STEAM_ID64_BASE)?;
    (id > 0 && id < (1u64 << 32)).then(|| id.to_string())
}

/// `String(vdfGet(u, key) ?? '')`.
fn text_of(user: &VdfValue, key: &str) -> String {
    vdf_get(user, &[key])
        .and_then(|value| vdf_string(value))
        .unwrap_or_default()
}

/// `Number(vdfGet(u, 'timestamp') ?? 0)`.
fn timestamp_of(user: &VdfValue) -> f64 {
    match vdf_get(user, &["timestamp"]) {
        None => 0.0,
        Some(value) => vdf_number(value).unwrap_or(f64::NAN),
    }
}

/// The signed-in account from loginusers.vdf: the user marked MostRecent, else the one Steam signs in automatically
/// (AutoLoginUser = its AccountName), else the most recent timestamp. Keys compare without case (some Steam versions
/// write "mostrecent").
pub fn pick_login_user(login_users: &VdfObject, auto_login_user: Option<&str>) -> Option<String> {
    let users = vdf_get(login_users, &["users"])?.as_object()?;
    // `typeof value === 'object'` is also true of null.
    let entries: Vec<(&String, &VdfValue)> = users
        .iter()
        .filter(|(id, user)| {
            matches!(user, VdfValue::Object(_) | VdfValue::Null) && account_id_of(id).is_some()
        })
        .collect();
    let most_recent = entries
        .iter()
        .copied()
        .find(|(_, user)| text_of(user, "MostRecent") == "1");
    let auto_login = || {
        let auto = auto_login_user.filter(|auto| !auto.is_empty())?;
        entries
            .iter()
            .copied()
            .find(|(_, user)| text_of(user, "AccountName").to_lowercase() == auto.to_lowercase())
    };
    let latest = || {
        // A stable sort, latest first; a timestamp that is no number compares as equal (JavaScript's NaN).
        let mut sorted: Vec<(&String, &VdfValue)> = Vec::with_capacity(entries.len());
        for entry in &entries {
            let ts = timestamp_of(entry.1);
            let at = sorted
                .iter()
                .position(|other| ts - timestamp_of(other.1) > 0.0)
                .unwrap_or(sorted.len());
            sorted.insert(at, *entry);
        }
        sorted.first().copied()
    };
    let pick = most_recent.or_else(auto_login).or_else(latest)?;
    account_id_of(pick.0)
}

struct SteamInstall {
    steam_path: String,
    exe: String,
    account_id: Option<String>,
}

#[derive(Debug, Clone)]
struct Target {
    path: String,
    settings: &'static [SteamSetting],
    /// Name of its backup copy.
    backup_name: String,
}

struct TargetRead {
    target: Target,
    text: String,
    bom: bool,
    /// Per key of target.settings: its values in the file.
    values: IndexMap<String, Vec<String>>,
}

fn is_play_out_value(values: Option<&Vec<String>>) -> bool {
    values.is_some_and(|values| !values.is_empty() && values.iter().all(|v| v == "0"))
}

/// Every key PlayOut sets in this file holds PlayOut's value.
fn is_play_out_file(r: &TargetRead) -> bool {
    r.target
        .settings
        .iter()
        .all(|s| is_play_out_value(r.values.get(s.key)))
}

fn same_path(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Steam is not closed while a game runs; the change waits (the service tries again later).
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct SteamBusyError {
    pub message: String,
}

impl SteamBusyError {
    pub fn new() -> Self {
        SteamBusyError {
            message: t_main("mainApp.steamGuide.waiting", None),
        }
    }
}

impl Default for SteamBusyError {
    fn default() -> Self {
        Self::new()
    }
}

/// The pending message of an override that waits for the game to end (the service retries it).
pub static STEAM_BUSY_MESSAGE: LazyLock<String> = LazyLock::new(|| SteamBusyError::new().message);

/// Whether a pending status's message is the one of a change that waits for the game to end.
// PORT-NOTE: added. TypeScript compared with STEAM_BUSY_MESSAGE alone, which is the text in the language PlayOut
// had when the module loaded (English), while the status carries the text in the language of now: in any other
// language the service never saw the wait and never tried again. The text of now is recognised too.
pub fn is_steam_busy_message(message: &str) -> bool {
    message == STEAM_BUSY_MESSAGE.as_str() || message == SteamBusyError::new().message
}

fn status(state: OverrideStatusState) -> OverrideStatus {
    OverrideStatus {
        state,
        message: None,
    }
}

fn failed(err: &anyhow::Error) -> OverrideStatus {
    match err.downcast_ref::<SteamBusyError>() {
        Some(busy) => OverrideStatus {
            state: OverrideStatusState::Pending,
            message: Some(busy.message.clone()),
        },
        None => OverrideStatus {
            state: OverrideStatusState::Error,
            message: Some(err.to_string()),
        },
    }
}

/// `Math.max(1, Math.ceil(total / step))`.
fn polls_of(total_ms: u64, step_ms: u64) -> u64 {
    ((total_ms as f64 / step_ms as f64).ceil() as u64).max(1)
}

/// What apply answers when every file already holds PlayOut's values, else None.
fn settled(reads: &[TargetRead], recorded: bool) -> Option<OverrideStatus> {
    reads.iter().all(is_play_out_file).then(|| {
        status(if recorded {
            OverrideStatusState::Applied
        } else {
            OverrideStatusState::Already
        })
    })
}

fn file_of<'a>(record: &'a SteamOverrideRecord, r: &TargetRead) -> Option<&'a SteamFileRecord> {
    record
        .files
        .iter()
        .find(|f| same_path(&f.path, &r.target.path))
}

/// The keys PlayOut changed that still hold its value: anything else was changed since (in Steam's own settings).
fn owed_keys(record: &SteamOverrideRecord, r: &TargetRead) -> Vec<SteamSetting> {
    let originals = file_of(record, r).map(originals_of).unwrap_or_default();
    r.target
        .settings
        .iter()
        .filter(|s| originals.contains_key(s.key) && is_play_out_value(r.values.get(s.key)))
        .copied()
        .collect()
}

struct SteamGuide {
    io: Arc<dyn HomeButtonIo>,
    store: OverridesStore,
    data_dir: String,
    log: Logger,
    shutdown_timeout_ms: u64,
    game_running: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    poll_ms: u64,
    slow_exit_poll_ms: u64,
    slow_exit_watch_ms: u64,
    now: ComboClock,
    /// Watching a Steam that was slow to close, to start it again once it has (false: not watching).
    slow_exit: AtomicBool,
}

/// What [`create_steam_guide_override`] gives back.
struct SteamGuideHandle(Arc<SteamGuide>);

pub fn create_steam_guide_override(deps: SteamGuideDeps) -> Arc<dyn SteamGuideOverride> {
    Arc::new(SteamGuideHandle(Arc::new(SteamGuide {
        io: deps.io,
        store: deps.store,
        data_dir: deps.data_dir,
        log: deps.log,
        shutdown_timeout_ms: deps.shutdown_timeout_ms.unwrap_or(30_000),
        game_running: deps.game_running,
        poll_ms: deps.poll_ms.unwrap_or(500),
        slow_exit_poll_ms: deps.slow_exit_poll_ms.unwrap_or(2_000),
        slow_exit_watch_ms: deps.slow_exit_watch_ms.unwrap_or(5 * 60_000),
        now: deps.now.unwrap_or_else(|| Arc::new(date_now)),
        slow_exit: AtomicBool::new(false),
    })))
}

impl SteamGuide {
    async fn locate(&self) -> anyhow::Result<Option<SteamInstall>> {
        let run = self.io.run();
        let path = match reg_query(&run, STEAM_KEY, "SteamPath").await? {
            Some(value) => match value.data {
                RegData::Text(text) if !text.is_empty() => text,
                _ => return Ok(None),
            },
            None => return Ok(None),
        };
        let steam_path = win32_normalize(&path.replace('/', "\\"));
        let exe = win32_join(&[&steam_path, "steam.exe"]);
        if !self.io.exists(Path::new(&exe)).await {
            return Ok(None);
        }

        // ActiveUser is only set while Steam runs (and may drop to 0 when it exits), so it is read before any
        // shutdown.
        let mut account_id: Option<String> = None;
        let active = reg_query(&run, &format!("{STEAM_KEY}\\ActiveProcess"), "ActiveUser")
            .await
            .ok()
            .flatten();
        if let Some(RegData::Number(n)) = active.map(|v| v.data) {
            if n > 0 {
                account_id = Some(n.to_string());
            }
        }
        if account_id.is_none() {
            let login_users = win32_join(&[&steam_path, "config", "loginusers.vdf"]);
            if let Some(data) = self.io.read_file(Path::new(&login_users)).await? {
                let auto = reg_query(&run, STEAM_KEY, "AutoLoginUser")
                    .await
                    .ok()
                    .flatten();
                let auto = match auto.map(|v| v.data) {
                    Some(RegData::Text(text)) => Some(text),
                    _ => None,
                };
                match parse_vdf(&decode_vdf(&data).text) {
                    Ok(parsed) => account_id = pick_login_user(&parsed, auto.as_deref()),
                    Err(err) => self.log.warn_with("loginusers.vdf unreadable", &err),
                }
            }
        }
        Ok(Some(SteamInstall {
            steam_path,
            exe,
            account_id,
        }))
    }

    async fn targets_of(&self, install: &SteamInstall) -> Vec<Target> {
        let mut all = vec![Target {
            path: win32_join(&[&install.steam_path, "config", "config.vdf"]),
            settings: &CONFIG_SETTINGS,
            backup_name: "config.vdf".to_string(),
        }];
        if let Some(account_id) = &install.account_id {
            all.push(Target {
                path: win32_join(&[
                    &install.steam_path,
                    "userdata",
                    account_id,
                    "config",
                    "localconfig.vdf",
                ]),
                settings: &LOCAL_SETTINGS,
                backup_name: format!("localconfig-{account_id}.vdf"),
            });
        }
        let mut present = Vec::new();
        for t in all {
            if self.io.exists(Path::new(&t.path)).await {
                present.push(t);
            }
        }
        present
    }

    async fn read_target(&self, target: &Target) -> anyhow::Result<Option<TargetRead>> {
        let Some(data) = self.io.read_file(Path::new(&target.path)).await? else {
            return Ok(None);
        };
        let decoded = decode_vdf(&data);
        let mut values = IndexMap::new();
        for s in target.settings {
            values.insert(s.key.to_string(), values_of(&decoded.text, s)?);
        }
        Ok(Some(TargetRead {
            target: target.clone(),
            text: decoded.text,
            bom: decoded.bom,
            values,
        }))
    }

    async fn read_all(&self, targets: &[Target]) -> anyhow::Result<Vec<TargetRead>> {
        let mut reads = Vec::new();
        for t in targets {
            if let Some(r) = self.read_target(t).await? {
                reads.push(r);
            }
        }
        Ok(reads)
    }

    async fn steam_running(&self) -> anyhow::Result<bool> {
        let running = running_processes(&self.io.run(), &["steam.exe".to_string()]).await?;
        Ok(!running.is_empty())
    }

    /// Close Steam when it runs; true when it was running (the caller then starts it again with `restart_steam`).
    /// Fails when it does not close in time; Steam is then watched in the background and started again once it
    /// exits.
    async fn close_steam(
        self: &Arc<Self>,
        exe: &str,
        on_pending: Option<&OnPending>,
    ) -> anyhow::Result<bool> {
        // A Steam that was slow to close is about to be started again: no change until then.
        if self.slow_exit.load(Ordering::SeqCst) {
            anyhow::bail!(t_main("mainApp.steamGuide.slowRestart", None));
        }
        if !self.steam_running().await? {
            return Ok(false);
        }
        // Never while a game runs: closing Steam would close a Steam game, or pull the overlay and controller
        // support from under any other. Steam names the game it runs in RunningAppID (0 when none).
        let app_id = reg_query(&self.io.run(), STEAM_KEY, "RunningAppID")
            .await
            .ok()
            .flatten();
        let game_running = self.game_running.as_ref().is_some_and(|running| running());
        if game_running || matches!(app_id.map(|v| v.data), Some(RegData::Number(n)) if n != 0) {
            return Err(SteamBusyError::new().into());
        }
        if let Some(on_pending) = on_pending {
            on_pending();
        }
        self.log
            .info("closing Steam to change its settings (Guide button, in-game overlay)");
        // Recorded first, so a PlayOut that quits or crashes before Steam is started again does it at its next
        // start.
        self.store
            .set(OverridesSection::SteamClosed(Some(SteamClosedRecord {
                steam_closed_at: (self.now)(),
                exe: exe.to_string(),
            })))
            .await?;
        self.io.spawn_detached(exe, &["-shutdown".to_string()]);
        let polls = polls_of(self.shutdown_timeout_ms, self.poll_ms);
        for _ in 0..polls {
            self.io.sleep(self.poll_ms).await;
            if !self.steam_running().await? {
                return Ok(true);
            }
        }
        // Steam was told to close and may still do so (a cloud sync or an update on exit): start it again once it
        // has.
        self.slow_exit.store(true, Ordering::SeqCst);
        let watcher = Arc::clone(self);
        let watched = exe.to_string();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    watcher.watch_slow_exit(&watched).await;
                    watcher.slow_exit.store(false, Ordering::SeqCst);
                });
            }
            Err(err) => {
                self.slow_exit.store(false, Ordering::SeqCst);
                self.log
                    .warn_with("watching a slow Steam shutdown failed", err);
            }
        }
        // Math.round of a positive number.
        let seconds = (self.shutdown_timeout_ms as f64 / 1000.0 + 0.5).floor() as i64;
        anyhow::bail!(t_main(
            "mainApp.steamGuide.slowClose",
            Some(&translate_vars! { "seconds" => seconds }),
        ))
    }

    async fn watch_slow_exit(&self, exe: &str) {
        let watch = async {
            let polls = polls_of(self.slow_exit_watch_ms, self.slow_exit_poll_ms);
            for _ in 0..polls {
                self.io.sleep(self.slow_exit_poll_ms).await;
                if !self.steam_running().await? {
                    self.log.info("Steam closed late; starting it again");
                    self.restart_steam(exe).await;
                    return Ok(());
                }
            }
            // Still running: it never closed, so there is nothing to start.
            self.log
                .warn("Steam did not close after -shutdown; leaving it running");
            self.store.set(OverridesSection::SteamClosed(None)).await
        };
        // Caught: `slow_exit` is cleared after this, and nothing else would.
        let result: anyhow::Result<()> = crate::main_process::caught(watch).await;
        if let Err(err) = result {
            self.log
                .warn_with("watching a slow Steam shutdown failed", &err);
        }
    }

    // PORT-NOTE: TypeScript caught what spawnDetached threw ("could not start Steam again"); here it cannot fail (a
    // program that does not start is ignored by the io itself).
    fn start_steam(&self, exe: &str) {
        self.io.spawn_detached(exe, &["-silent".to_string()]);
    }

    /// Start Steam again after close_steam closed it, and drop the steamClosed marker.
    async fn restart_steam(&self, exe: &str) {
        self.start_steam(exe);
        if let Err(err) = self.store.set(OverridesSection::SteamClosed(None)).await {
            self.log
                .warn_with("could not clear the Steam closed marker", &err);
        }
    }

    async fn backup(&self, target: &Target) -> Option<String> {
        let dir = win32_join(&[&self.data_dir, "steam-backup"]);
        let to = win32_join(&[&dir, &target.backup_name]);
        let copy = async {
            self.io.mkdir(Path::new(&dir)).await?;
            self.io
                .copy_file(Path::new(&target.path), Path::new(&to))
                .await
        };
        let result: anyhow::Result<()> = copy.await;
        match result {
            Ok(()) => Some(to),
            Err(err) => {
                self.log.warn_with("Steam config backup failed", &err);
                None
            }
        }
    }

    async fn try_apply(
        self: &Arc<Self>,
        on_pending: Option<&OnPending>,
    ) -> anyhow::Result<OverrideStatus> {
        let Some(install) = self.locate().await? else {
            return Ok(status(OverrideStatusState::Missing));
        };
        let targets = self.targets_of(&install).await;
        if targets.is_empty() {
            return Ok(OverrideStatus {
                state: OverrideStatusState::Error,
                message: Some(t_main("mainApp.steamGuide.noFiles", None)),
            });
        }
        let record = self.store.read().await?.steam;
        let recorded = record.as_ref().is_some_and(|r| !r.files.is_empty());

        if let Some(before) = settled(&self.read_all(&targets).await?, recorded) {
            return Ok(before);
        }

        let was_running = self.close_steam(&install.exe, on_pending).await?;
        let result = self.edit_files(&install, &targets, record, recorded).await;
        // TypeScript's `finally`.
        if was_running {
            self.restart_steam(&install.exe).await;
        }
        result
    }

    /// The part of apply that runs with Steam closed.
    async fn edit_files(
        &self,
        install: &SteamInstall,
        targets: &[Target],
        record: Option<SteamOverrideRecord>,
        recorded: bool,
    ) -> anyhow::Result<OverrideStatus> {
        // Read again: Steam wrote its files as it exited.
        let reads = self.read_all(targets).await?;
        if let Some(after) = settled(&reads, recorded) {
            return Ok(after);
        }
        let mut files: Vec<SteamFileRecord> = record.map(|r| r.files).unwrap_or_default();
        let mut writes: Vec<(String, Vec<u8>)> = Vec::new();
        for r in &reads {
            if is_play_out_file(r) {
                continue;
            }
            let mut text = r.text.clone();
            let mut found: IndexMap<String, Option<String>> = IndexMap::new();
            for s in r.target.settings {
                if is_play_out_value(r.values.get(s.key)) {
                    continue;
                }
                let edit = set_setting(&text, s, "0")?;
                if !edit.changed {
                    continue;
                }
                found.insert(s.key.to_string(), edit.previous);
                text = edit.text;
            }
            if found.is_empty() {
                continue;
            }
            // An original already recorded (an earlier apply) is kept: the value now may be one Steam wrote since.
            match files
                .iter()
                .position(|f| same_path(&f.path, &r.target.path))
            {
                None => {
                    let backup = self.backup(&r.target).await;
                    files.push(SteamFileRecord {
                        path: r.target.path.clone(),
                        original: found.get(STEAM_GUIDE_KEY).cloned().flatten(),
                        originals: Some(found),
                        backup,
                    });
                }
                Some(at) => {
                    // `{ ...found, ...originalsOf(was) }`.
                    let mut originals = found;
                    for (key, value) in originals_of(&files[at]) {
                        originals.insert(key, value);
                    }
                    files[at].originals = Some(originals);
                }
            }
            writes.push((r.target.path.clone(), encode_vdf(&text, r.bom)));
        }
        self.store
            .set(OverridesSection::Steam(Some(SteamOverrideRecord {
                steam_path: install.steam_path.clone(),
                files,
            })))
            .await?;
        for (path, data) in &writes {
            write_file_atomic(self.io.as_ref(), Path::new(path), data).await?;
        }
        self.log.info(format!(
            "Steam's Guide button and in-game overlay settings turned off in {} file(s)",
            writes.len()
        ));
        Ok(status(OverrideStatusState::Applied))
    }

    /// The files that still hold a value PlayOut owes back.
    async fn owed(
        &self,
        record: &SteamOverrideRecord,
        targets: &[Target],
    ) -> anyhow::Result<Vec<TargetRead>> {
        Ok(self
            .read_all(targets)
            .await?
            .into_iter()
            .filter(|r| !owed_keys(record, r).is_empty())
            .collect())
    }

    async fn try_restore(
        self: &Arc<Self>,
        on_pending: Option<&OnPending>,
    ) -> anyhow::Result<OverrideStatus> {
        let Some(record) = self.store.read().await?.steam else {
            return Ok(status(OverrideStatusState::Off));
        };
        let targets: Vec<Target> = record
            .files
            .iter()
            .map(|f| Target {
                path: f.path.clone(),
                settings: settings_of_path(&f.path),
                backup_name: String::new(),
            })
            .collect();
        if self.owed(&record, &targets).await?.is_empty() {
            self.store.set(OverridesSection::Steam(None)).await?;
            return Ok(status(OverrideStatusState::Off));
        }

        let exe = win32_join(&[&record.steam_path, "steam.exe"]);
        let was_running = self.close_steam(&exe, on_pending).await?;
        let result = self.put_back(&record, &targets).await;
        // TypeScript's `finally`.
        if was_running {
            self.restart_steam(&exe).await;
        }
        result
    }

    /// The part of restore that runs with Steam closed.
    async fn put_back(
        &self,
        record: &SteamOverrideRecord,
        targets: &[Target],
    ) -> anyhow::Result<OverrideStatus> {
        for r in self.owed(record, targets).await? {
            let originals = file_of(record, &r).map(originals_of).unwrap_or_default();
            let mut text = r.text.clone();
            for s in owed_keys(record, &r) {
                text = match originals.get(s.key).cloned().flatten() {
                    None => remove_setting(&text, &s)?,
                    Some(original) => set_setting(&text, &s, &original)?.text,
                };
            }
            write_file_atomic(
                self.io.as_ref(),
                Path::new(&r.target.path),
                &encode_vdf(&text, r.bom),
            )
            .await?;
        }
        self.store.set(OverridesSection::Steam(None)).await?;
        self.log
            .info("Steam's Guide button and in-game overlay settings put back");
        Ok(status(OverrideStatusState::Off))
    }

    async fn try_recover(&self) -> anyhow::Result<()> {
        let Some(marker) = self.store.read().await?.steam_closed else {
            return Ok(());
        };
        if !self.steam_running().await? {
            self.log
                .info("PlayOut stopped while Steam was closed for a change; starting Steam again");
            self.start_steam(&marker.exe);
        }
        self.store.set(OverridesSection::SteamClosed(None)).await
    }
}

#[async_trait]
impl SteamGuideOverride for SteamGuideHandle {
    async fn apply(&self, on_pending: Option<OnPending>) -> OverrideStatus {
        match self.0.try_apply(on_pending.as_ref()).await {
            Ok(status) => status,
            Err(err) => {
                self.0.log.warn_with("Steam Guide override failed", &err);
                failed(&err)
            }
        }
    }

    async fn restore(&self, on_pending: Option<OnPending>) -> OverrideStatus {
        match self.0.try_restore(on_pending.as_ref()).await {
            Ok(status) => status,
            Err(err) => {
                self.0.log.warn_with("Steam Guide restore failed", &err);
                failed(&err)
            }
        }
    }

    async fn recover(&self) {
        if let Err(err) = self.0.try_recover().await {
            self.0.log.warn_with("Steam restart check failed", &err);
        }
    }
}
