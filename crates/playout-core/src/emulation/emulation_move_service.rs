use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, LazyLock};

use anyhow::anyhow;
use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::emulation_move::{
    EmulationFolderOffer, EmulationMoveMode, EmulationMovePlan, EmulationMoveProgress,
    EmulationMoveProgressPhase, EmulationMoveRequest, EmulationMoveRequestKind,
    EmulationMoveResult,
};
use playout_shared::translate_vars;
use playout_shared::types::{LibrarySettingsPatch, Settings, SettingsPatch};
use regex::Regex;
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use crate::emulation::emulation_dir::emulation_dir_of;
use crate::emulation::emulation_location::{
    comparable, documents_emulation_dir, forbidden_kind_of, forbidden_kind_of_sync, has_content,
    is_same_or_inside, looks_like_emulation_folder, real_path_of, root_of, target_for_pick,
    ForbiddenKind, ForbiddenRoot, TargetForPickKind,
};
use crate::emulation::emulation_move::{
    copied_to, fs_hooks, measure_tree, move_emulation_folder, relink_tree, remove_copied_tree,
    remove_tree, rename_over, staging_dir, CommitFn, CopyTotals, JournalPhase, MoveFolderMode,
    MoveFolderOptions, MoveJournal, MoveProgressTick, ProgressFn, RollbackUnfinished, StrandedMove,
    WarnFn, CUT_NAME,
};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::main_process::{catch_panic_async, spawn_awaited};
use crate::store::settings_store::SettingsStore;
use crate::util::fs::{rename_retry, RenameFn, RenameRetryOptions, Stats, StatsExt};
use crate::util::real_fs::{rm, RmOptions};

/// Room kept free on the new place's drive beyond what the move brings.
pub const SPACE_HEADROOM: i64 = 1024 * 1024 * 1024;

pub const JOURNAL_FILE: &str = "emulation-move.json";
/// Written once the "move it out of the install folder?" question was answered.
pub const OFFER_ANSWERED_FILE: &str = "emulation-folder-offer.json";

// The move under way, recorded for the next start (a PlayOut closed or crashed mid-move): the journal file is one
// JSON object,
//   from, to: the folders;
//   mode: 'move' | 'merge';
//   phase: a JournalPhase;
//   copy (phase 'copied'): what the complete copy held (recovery switches to it only while it still does);
//   adopted (phase 'copied'): recovery switched to the copy but could not write settings.json; the copy was in use
//     that session (it may hold files the old folder does not), so the next start switches to it again, never
//     removes it;
//   replaced (phase 'merging'): files of the new place a merge renamed to a backup to replace them (recovery puts
//     them back), as { path, backup };
//   since: when the move began (Date.now()): recovery trusts an equal size and time only for files older than that.
// PORT-NOTE: the TS interface JournalRecord is not a struct here: it is written as a JSON object built key by key
// (the same keys in the same order), and recovery reads it with the leniency `JSON.parse(text) as JournalRecord`
// had (a field of another type is as good as absent).

/// The settings as the move reads and writes them: the settings store, or a test's own.
#[async_trait]
pub trait EmulationMoveSettings: Send + Sync {
    fn get(&self) -> Settings;
    fn update(&self, patch: SettingsPatch);
    /// Writes settings.json now; false when the write failed (SettingsStore::try_flush).
    async fn try_flush(&self) -> bool;
}

#[async_trait]
impl EmulationMoveSettings for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }

    fn update(&self, patch: SettingsPatch) {
        SettingsStore::update(self, patch);
    }

    async fn try_flush(&self) -> bool {
        SettingsStore::try_flush(self).await
    }
}

/// `(from, to) => Promise<void>`: what runs around the switch of the setting.
pub type SwitchFn =
    Arc<dyn Fn(&Path, &Path) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// `(dir) => Promise<number | null>`: the free bytes on a folder's drive.
pub type FreeBytesFn = Arc<dyn Fn(&Path) -> BoxFuture<'static, Option<i64>> + Send + Sync>;
/// `(a, b) => Promise<boolean>`: whether two folders are on one drive.
pub type SameDriveFn = Arc<dyn Fn(&Path, &Path) -> BoxFuture<'static, bool> + Send + Sync>;

pub struct EmulationMoveServiceDeps {
    pub settings: Arc<dyn EmulationMoveSettings>,
    pub user_data: PathBuf,
    /// Documents (the host's documents folder): the default Emulation folder is Documents\Emulation.
    pub documents: PathBuf,
    /// PlayOut's install and data folders (emulation_location.rs forbidden_roots).
    pub forbidden: Arc<dyn Fn() -> Vec<ForbiddenRoot> + Send + Sync>,
    /// Why nothing may move now (a game or an emulator running…), translated; None when it may.
    pub busy: Arc<dyn Fn(&Path) -> BoxFuture<'static, Option<String>> + Send + Sync>,
    /// Pauses the Emulation folder sync for the move; returns the function that resumes it.
    pub hold_sync: Option<Arc<dyn Fn() -> Unsubscribe + Send + Sync>>,
    /// Right before the setting switches (the files stand at the new place).
    pub before_switch: Option<SwitchFn>,
    /// After the switch: missing folders made, other settings paths under the old folder rebased. Never fails the
    /// move.
    pub after_switch: Option<SwitchFn>,
    pub emit: Arc<dyn Fn(EmulationMoveProgress) + Send + Sync>,
    pub log: Logger,
    /// Tests: another drive acted out by a rename that fails with EXDEV, the free space and drive check.
    pub rename: Option<RenameFn>,
    pub free_bytes: Option<FreeBytesFn>,
    pub same_drive: Option<SameDriveFn>,
    /// Progress events at most this often (ms).
    pub progress_every_ms: Option<u64>,
}

fn blocked_text(kind: ForbiddenKind) -> String {
    match kind {
        ForbiddenKind::Install => t_main("mainEmulationMove.blocked.install", None),
        ForbiddenKind::Data => t_main("mainEmulationMove.blocked.data", None),
    }
}

/// `${(n / 1024 ** 3).toFixed(1)} GB` (toFixed rounds a tie up, where Rust's formatting rounds it to even).
fn gb(n: i64) -> String {
    let tenths = (i128::from(n) * 10 + (1 << 29)) >> 30;
    format!("{}.{} GB", tenths / 10, tenths % 10)
}

/// A path as the settings file, the journal and the renderer hold it.
fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Node's `path.dirname`: the folder holding `path`; a root is its own.
fn dirname(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        Some(_) => PathBuf::from("."),
        None => path.to_path_buf(),
    }
}

/// `${path}${suffix}`.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut out = path.as_os_str().to_os_string();
    out.push(suffix);
    PathBuf::from(out)
}

/// `fs.statfs(dir)`'s `bavail * bsize`: the bytes free to this user on the folder's drive; None when it cannot be
/// asked (the folder is missing).
#[cfg(windows)]
fn available_bytes(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            directory_name: *const u16,
            free_bytes_available_to_caller: *mut u64,
            total_number_of_bytes: *mut u64,
            total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }

    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut available: u64 = 0;
    // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the call, `available` is a valid u64 to write
    // to, and the two other out-parameters may be null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(available)
}

#[cfg(unix)]
fn available_bytes(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;

    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: `path` is a NUL-terminated string that outlives the call, and `st` is a zeroed statvfs the call fills.
    let st = unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &mut st) != 0 {
            return None;
        }
        st
    };
    Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

#[cfg(not(any(windows, unix)))]
fn available_bytes(_dir: &Path) -> Option<u64> {
    None
}

async fn default_free_bytes(dir: PathBuf) -> Option<i64> {
    let mut probe = dir;
    loop {
        let asked = probe.clone();
        let free = crate::main_process::spawn_blocking(move || available_bytes(&asked))
            .await
            .ok()
            .flatten();
        if let Some(free) = free {
            return Some(i64::try_from(free).unwrap_or(i64::MAX));
        }
        match probe.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => probe = parent.to_path_buf(),
            _ => return None,
        }
    }
}

async fn default_same_drive(a: PathBuf, b: PathBuf) -> bool {
    let (ra, rb) = futures::join!(real_path_of(&a), real_path_of(&b));
    root_of(&ra).to_string_lossy().to_lowercase() == root_of(&rb).to_string_lossy().to_lowercase()
}

/// `renameRetry(from, to)`, its rename going through the move's file hooks.
async fn rename_retry_hooked(from: &Path, to: &Path) -> std::io::Result<()> {
    let rename: RenameFn = Arc::new(
        |a: &Path, b: &Path| -> BoxFuture<'static, std::io::Result<()>> {
            let (a, b) = (a.to_path_buf(), b.to_path_buf());
            async move { fs_hooks::rename(&a, &b).await }.boxed()
        },
    );
    rename_retry(
        from,
        to,
        RenameRetryOptions {
            rename: Some(rename),
            ..Default::default()
        },
    )
    .await
}

/// `fs.rm(path, { force: true })`.
async fn rm_force(path: &Path) -> std::io::Result<()> {
    rm(
        path,
        RmOptions {
            force: true,
            ..Default::default()
        },
    )
    .await
}

/// `fs.lstat(path).catch(() => null)`.
async fn lstat_or_none(path: &Path) -> Option<Stats> {
    fs_hooks::lstat(path).await.ok()
}

/// A JSON value as a JS condition takes it.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

fn library_patch(emulation_dir: Option<String>) -> SettingsPatch {
    SettingsPatch {
        library: Some(LibrarySettingsPatch {
            emulation_dir: Some(emulation_dir),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn progress_phase(tick: &MoveProgressTick) -> EmulationMoveProgressPhase {
    tick.phase
        .as_str()
        .parse()
        .unwrap_or(EmulationMoveProgressPhase::Moving)
}

fn result(dir: &Path, moved: bool, left_in_old: i64, kept_older: i64) -> EmulationMoveResult {
    EmulationMoveResult {
        dir: text(dir),
        moved,
        left_in_old,
        kept_older,
    }
}

/// JS: `/^(.*)\.playout-old(?:-(\d+))?$/i`.
static OLD_BACKUP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(.*)\.playout-old(?:-([0-9]+))?$").expect("valid regex"));

/// A task under way, as whoever waits for it sees it: true when it ran to its end.
type Settled = Shared<BoxFuture<'static, bool>>;

#[derive(Default)]
struct State {
    running: Option<CancellationToken>,
    /// The move under way (start), settled when it ends.
    running_task: Option<Settled>,
    /// Startup recovery under way: a move, the offer and launches wait (or refuse) until it is done.
    recovering: Option<Settled>,
}

struct Inner {
    deps: EmulationMoveServiceDeps,
    journal_file: PathBuf,
    offer_file: PathBuf,
    state: Mutex<State>,
}

/// What [`create_emulation_move_service`] makes.
pub struct EmulationMoveService {
    inner: Arc<Inner>,
}

pub fn create_emulation_move_service(deps: EmulationMoveServiceDeps) -> EmulationMoveService {
    let journal_file = deps.user_data.join(JOURNAL_FILE);
    let offer_file = deps.user_data.join(OFFER_ANSWERED_FILE);
    EmulationMoveService {
        inner: Arc::new(Inner {
            deps,
            journal_file,
            offer_file,
            state: Mutex::new(State::default()),
        }),
    }
}

impl EmulationMoveService {
    /// The Emulation folder in use.
    pub fn current(&self) -> PathBuf {
        self.inner.current()
    }

    pub async fn plan(&self, request: EmulationMoveRequest) -> anyhow::Result<EmulationMovePlan> {
        let from = self.inner.current();
        let to = match request.kind {
            EmulationMoveRequestKind::Default => {
                documents_emulation_dir(&self.inner.deps.documents)
            }
            kind => {
                let picked = request
                    .picked
                    .as_deref()
                    .filter(|picked| !picked.is_empty())
                    .ok_or_else(|| anyhow!("no folder picked"))?;
                let kind = if kind == EmulationMoveRequestKind::Generate {
                    TargetForPickKind::Generate
                } else {
                    TargetForPickKind::Choose
                };
                target_for_pick(kind, picked).await
            }
        };
        self.inner.plan_for(&from, &to).await
    }

    /// Moves (or switches) to `to` (a plan's `to`). Fails with a translated message; Cancel fails too.
    ///
    /// PORT-NOTE: the move is its own task, as a JS promise is: it goes on to its end when the caller stops waiting.
    pub async fn start(
        &self,
        to: impl AsRef<Path>,
        mode: EmulationMoveMode,
    ) -> anyhow::Result<EmulationMoveResult> {
        let to = to.as_ref().to_path_buf();
        let handle = {
            let mut state = self.inner.state.lock();
            if state.running.is_some() {
                return Err(anyhow!(t_main("mainEmulationMove.alreadyRunning", None)));
            }
            let controller = CancellationToken::new();
            state.running = Some(controller.clone());
            let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
            let inner = self.inner.clone();
            let handle = spawn_awaited(async move {
                let outcome = inner.run_move(to, mode, controller).await;
                let _ = done_tx.send(());
                outcome
            });
            state.running_task = Some(async move { done_rx.await.is_ok() }.boxed().shared());
            handle
        };
        match handle.await {
            Ok(outcome) => outcome,
            Err(err) => Err(anyhow!("the Emulation folder move stopped: {err}")),
        }
    }

    pub fn cancel(&self) {
        let running = self.inner.state.lock().running.clone();
        if let Some(running) = running {
            running.cancel();
        }
    }

    /// A move is under way: whatever writes into the Emulation folder (a game or emulator launch, emulator setup and
    /// updates, conversions, recompilation installs and save syncs, ROM downloads, the favourites file) waits or
    /// refuses.
    pub fn moving(&self) -> bool {
        let state = self.inner.state.lock();
        state.running.is_some() || state.recovering.is_some()
    }

    /// Finishes or undoes a move a closed PlayOut left half done (startup, before the Emulation folder is used).
    /// While it runs, moving() is true and start() and offer() wait for it.
    ///
    /// PORT-NOTE: the recovery starts when this is called (not when its future is first polled), as in the TS; an
    /// error only tells that the recovery's task died (the recovery itself never fails: what it could not finish is
    /// left to the next start).
    pub fn recover(&self) -> BoxFuture<'static, anyhow::Result<()>> {
        let recovering = {
            let mut state = self.inner.state.lock();
            match &state.recovering {
                Some(recovering) => recovering.clone(),
                None => {
                    let inner = self.inner.clone();
                    let handle = spawn_awaited(async move {
                        inner.run_recovery().await;
                        inner.state.lock().recovering = None;
                    });
                    let inner = self.inner.clone();
                    let recovering: Settled = async move {
                        let finished = handle.await.is_ok();
                        if !finished {
                            // `.finally(() => { recovering = null })`, when the task died before it got there.
                            inner.state.lock().recovering = None;
                        }
                        finished
                    }
                    .boxed()
                    .shared();
                    state.recovering = Some(recovering.clone());
                    recovering
                }
            }
        };
        async move {
            if recovering.await {
                Ok(())
            } else {
                Err(anyhow!("the Emulation folder move recovery stopped"))
            }
        }
        .boxed()
    }

    /// Resolves once no move (and no recovery) is under way (closing PlayOut waits for it after cancel()).
    pub async fn idle(&self) {
        self.inner.recovered().await;
        let running_task = self.inner.state.lock().running_task.clone();
        if let Some(running_task) = running_task {
            running_task.await;
        }
    }

    /// The folder in use is inside PlayOut's install folder and the user was not asked yet: the offer to move it.
    pub async fn offer(&self) -> Option<EmulationFolderOffer> {
        // Asked only once a move PlayOut closed during is finished or undone (it may target the same folder).
        self.inner.recovered().await;
        let dir = self.inner.current();
        if forbidden_kind_of(&dir, &(self.inner.deps.forbidden)()).await
            != Some(ForbiddenKind::Install)
        {
            return None;
        }
        if fs_hooks::stat(&self.inner.offer_file).await.is_ok() {
            return None;
        }
        Some(EmulationFolderOffer {
            current: text(&dir),
            suggested: text(&documents_emulation_dir(&self.inner.deps.documents)),
        })
    }

    /// The offer was answered (moved or declined): not asked again.
    pub async fn answer_offer(&self) -> anyhow::Result<()> {
        tokio::fs::create_dir_all(&self.inner.deps.user_data).await?;
        let answered_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut answer = Map::new();
        answer.insert("answeredAt".to_string(), Value::String(answered_at));
        fs_hooks::write_file(
            &self.inner.offer_file,
            Value::Object(answer).to_string().as_bytes(),
        )
        .await?;
        Ok(())
    }

    /// Fails (translated) when `dir` may not be the Emulation folder (settings patches from the renderer).
    pub fn validate(&self, dir: Option<&str>) -> anyhow::Result<()> {
        let Some(dir) = dir.filter(|dir| !dir.is_empty()) else {
            return Ok(());
        };
        // The folder in use may stay (an older setup's, until it is moved); a new one may not be there.
        if comparable(dir) == comparable(self.inner.current()) {
            return Ok(());
        }
        match forbidden_kind_of_sync(dir, &(self.inner.deps.forbidden)()) {
            Some(kind) => Err(anyhow!(blocked_text(kind))),
            None => Ok(()),
        }
    }
}

/// The journal of one move: every record names the same folders, mode and start.
struct ServiceJournal {
    inner: Arc<Inner>,
    from: PathBuf,
    to: PathBuf,
    mode: MoveFolderMode,
    since: i64,
    /// Files of the new place a merge renamed to a backup to replace them: (path, backup).
    replaced: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl MoveJournal for ServiceJournal {
    async fn write(&self, phase: JournalPhase, copy: Option<CopyTotals>) -> anyhow::Result<()> {
        let mut record = Map::new();
        record.insert("from".to_string(), Value::String(text(&self.from)));
        record.insert("to".to_string(), Value::String(text(&self.to)));
        record.insert(
            "mode".to_string(),
            Value::String(self.mode.as_str().to_string()),
        );
        record.insert(
            "phase".to_string(),
            Value::String(phase.as_str().to_string()),
        );
        record.insert("since".to_string(), Value::from(self.since));
        if let Some(copy) = copy {
            record.insert("copy".to_string(), serde_json::to_value(copy)?);
        }
        if phase == JournalPhase::Merging {
            let replaced = self.replaced.lock().clone();
            if !replaced.is_empty() {
                let list = replaced
                    .into_iter()
                    .map(|(path, backup)| {
                        let mut entry = Map::new();
                        entry.insert("path".to_string(), Value::String(path));
                        entry.insert("backup".to_string(), Value::String(backup));
                        Value::Object(entry)
                    })
                    .collect();
                record.insert("replaced".to_string(), Value::Array(list));
            }
        }
        self.inner.write_journal(Some(&Value::Object(record))).await
    }

    async fn replacing(&self, path: &Path, backup: &Path) -> anyhow::Result<()> {
        self.replaced.lock().push((text(path), text(backup)));
        self.write(JournalPhase::Merging, None).await
    }
}

/// repair_merge's count of what went back, and of the steps that failed: the rest is still done, then the repair
/// fails (the journal stays for the next start).
#[derive(Default)]
struct Repair {
    repaired: i64,
    failed: i64,
}

impl Inner {
    fn current(&self) -> PathBuf {
        emulation_dir_of(&self.deps.settings.get(), &self.deps.user_data)
    }

    fn warn_fn(&self) -> WarnFn {
        let log = self.deps.log.clone();
        Arc::new(move |message: &str| log.warn(message))
    }

    /// `await recovering`: the startup recovery under way, if any, is over.
    async fn recovered(&self) {
        let recovering = self.state.lock().recovering.clone();
        if let Some(recovering) = recovering {
            recovering.await;
        }
    }

    async fn free_bytes(&self, dir: &Path) -> Option<i64> {
        match &self.deps.free_bytes {
            Some(free_bytes) => free_bytes(dir).await,
            None => default_free_bytes(dir.to_path_buf()).await,
        }
    }

    async fn same_drive(&self, a: &Path, b: &Path) -> bool {
        match &self.deps.same_drive {
            Some(same_drive) => same_drive(a, b).await,
            None => default_same_drive(a.to_path_buf(), b.to_path_buf()).await,
        }
    }

    /// `deps.afterSwitch?.(from, to).catch((err) => log.warn('after the switch', err))`.
    async fn after_switch(&self, from: &Path, to: &Path) {
        if let Some(after_switch) = &self.deps.after_switch {
            if let Err(err) = after_switch(from, to).await {
                self.deps
                    .log
                    .warn_with("after the switch", format!("{err:#}"));
            }
        }
    }

    /// Written whole or not at all (a temporary file renamed over it): a PlayOut closed mid-write leaves the
    /// previous record, never an empty or cut file.
    async fn write_journal(&self, record: Option<&Value>) -> anyhow::Result<()> {
        let tmp = with_suffix(&self.journal_file, ".tmp");
        let Some(record) = record else {
            let _ = rm_force(&self.journal_file).await;
            let _ = rm_force(&tmp).await;
            return Ok(());
        };
        tokio::fs::create_dir_all(&self.deps.user_data).await?;
        let written: anyhow::Result<()> = async {
            // `JSON.stringify(record, null, 2)`.
            let json = serde_json::to_string_pretty(record)?;
            fs_hooks::write_file(&tmp, json.as_bytes()).await?;
            rename_retry_hooked(&tmp, &self.journal_file).await?;
            Ok(())
        }
        .await;
        if written.is_err() {
            let _ = rm_force(&tmp).await;
        }
        written
    }

    /// Sets the Emulation folder setting and writes settings.json; put back as it was (and failed) when that fails.
    async fn set_saved(&self, dir: Option<String>, fail_text: String) -> anyhow::Result<()> {
        let settings = &self.deps.settings;
        let before = settings.get().library.emulation_dir;
        settings.update(library_patch(dir));
        if settings.try_flush().await {
            return Ok(());
        }
        settings.update(library_patch(before));
        settings.try_flush().await;
        Err(anyhow!(fail_text))
    }

    /// The move's commit: the setting switched to `to` and saved, or (any failure) left as it was. Nothing of the
    /// old folder is touched before this succeeds.
    async fn switch_to(&self, to: &Path, from: &Path) -> anyhow::Result<()> {
        if let Some(before_switch) = &self.deps.before_switch {
            before_switch(from, to).await?;
        }
        if let Err(err) = self
            .set_saved(Some(text(to)), t_main("mainEmulationMove.saveFailed", None))
            .await
        {
            // What before_switch noted follows the folder back.
            if let Some(before_switch) = &self.deps.before_switch {
                let _ = before_switch(to, from).await;
            }
            return Err(err);
        }
        Ok(())
    }

    /// The same, after the files were moved: first a last check that nothing started meanwhile (a game, a setup).
    async fn commit_move(&self, to: &Path, from: &Path) -> anyhow::Result<()> {
        if let Some(busy) = (self.deps.busy)(from).await.filter(|busy| !busy.is_empty()) {
            return Err(anyhow!(busy));
        }
        self.switch_to(to, from).await
    }

    /// The files stand at `to` and cannot go back (a move on one drive whose rename back failed, or a recovery): the
    /// setting follows them, whatever is busy. The in-memory setting names `to` even when settings.json cannot be
    /// written (false then; the journal stays for the next start).
    async fn adopt(&self, from: &Path, to: &Path) -> bool {
        if let Some(before_switch) = &self.deps.before_switch {
            if let Err(err) = before_switch(from, to).await {
                self.deps
                    .log
                    .warn_with("before the switch", format!("{err:#}"));
            }
        }
        self.deps.settings.update(library_patch(Some(text(to))));
        let saved = self.deps.settings.try_flush().await;
        self.after_switch(from, to).await;
        saved
    }

    async fn files_in(&self, dir: &Path) -> i64 {
        if lstat_or_none(dir).await.is_none() {
            return 0;
        }
        measure_tree(dir, None).await.map_or(0, |size| size.files)
    }

    async fn plan_for(&self, from: &Path, to: &Path) -> anyhow::Result<EmulationMovePlan> {
        let same = comparable(from) == comparable(to);
        let mut blocked: Option<String> = None;
        // The folder in use itself is never refused (an older setup's may still be in a place a new one may not be).
        let kind = if same {
            None
        } else {
            forbidden_kind_of(to, &(self.deps.forbidden)()).await
        };
        // Inside or around the folder in use, also through junctions on the way (never a move into itself).
        let (real_from, real_to) = if same {
            (from.to_path_buf(), to.to_path_buf())
        } else {
            futures::join!(real_path_of(from), real_path_of(to))
        };
        let inside = |parent: [&Path; 2], child: [&Path; 2]| -> bool {
            parent
                .iter()
                .any(|p| child.iter().any(|c| is_same_or_inside(p, c)))
        };
        // A folder in use that is itself a link (Documents\Emulation -> E:\Emulation) would move only the link while
        // the files stay where it points: refused, with the way out (choose the real folder first).
        let from_is_link = !same
            && lstat_or_none(from)
                .await
                .is_some_and(|st| st.is_symbolic_link());
        if let Some(kind) = kind {
            blocked = Some(blocked_text(kind));
        } else if from_is_link {
            blocked = Some(t_main("mainEmulationMove.blocked.currentIsLink", None));
        } else if !same && inside([from, &real_from], [to, &real_to]) {
            blocked = Some(t_main("mainEmulationMove.blocked.insideCurrent", None));
        } else if !same && inside([to, &real_to], [from, &real_from]) {
            blocked = Some(t_main("mainEmulationMove.blocked.containsCurrent", None));
        } else if let Some(st) = lstat_or_none(to).await {
            if !st.is_directory() || st.is_symbolic_link() {
                blocked = Some(t_main("mainEmulationMove.blocked.notFolder", None));
            }
        }
        let from_has = !same && has_content(from).await;
        let size = if from_has {
            measure_tree(from, None).await?
        } else {
            CopyTotals { bytes: 0, files: 0 }
        };
        let target_has = !same && has_content(to).await;
        let target_is_emulation = target_has && looks_like_emulation_folder(to).await;
        let target_parent = dirname(to);
        let drive = same || self.same_drive(from, &target_parent).await;
        // A merge copies every file; a move to another drive copies them all; a rename needs no room.
        let needed_bytes = if from_has && (target_has || !drive) {
            size.bytes
        } else {
            0
        };
        let free = if same {
            None
        } else {
            self.free_bytes(&target_parent).await
        };
        if blocked.is_none() && needed_bytes > 0 {
            if let Some(free) = free {
                if needed_bytes.saturating_add(SPACE_HEADROOM) > free {
                    blocked = Some(t_main(
                        "mainEmulationMove.blocked.noSpace",
                        Some(&translate_vars! { "size" => gb(needed_bytes), "free" => gb(free) }),
                    ));
                }
            }
        }
        if blocked.is_none() && !same && from_has {
            blocked = (self.deps.busy)(from).await;
        }
        Ok(EmulationMovePlan {
            from: text(from),
            to: text(to),
            // A reason that is '' blocks nothing (`if (plan.blocked)`), but is told as it is.
            blocked,
            same,
            has_content: from_has,
            bytes: size.bytes,
            files: size.files,
            same_drive: drive,
            free_bytes: free,
            needed_bytes,
            target_has_content: target_has,
            target_is_emulation,
        })
    }

    async fn run_move(
        self: &Arc<Self>,
        to: PathBuf,
        mode: EmulationMoveMode,
        controller: CancellationToken,
    ) -> anyhow::Result<EmulationMoveResult> {
        // A move started while startup recovery runs waits for it: recovery decides on the folders as they are.
        self.recovered().await;
        let from = self.current();
        let release = self.deps.hold_sync.as_ref().map(|hold_sync| hold_sync());
        // The setting names `to` (the commit succeeded): from then on the move counts as done.
        let switched = Arc::new(AtomicBool::new(false));
        // Caught, so that what follows runs whatever happened (`finally`): a move that died would otherwise count as
        // under way, and hold the sync, until PlayOut closes. Its journal stays: the next start finishes or undoes it.
        let caught = catch_panic_async(async {
            match self
                .try_move(&from, &to, mode, &controller, &switched)
                .await
            {
                Ok(done) => Ok(done),
                Err(err) => {
                    self.move_failed(&from, &to, &controller, &switched, err)
                        .await
                }
            }
        })
        .await;
        let outcome = caught
            .unwrap_or_else(|_| Err(anyhow!("the Emulation folder move stopped unexpectedly")));
        {
            let mut state = self.state.lock();
            state.running = None;
            state.running_task = None;
        }
        if let Some(release) = release {
            release();
        }
        (self.deps.emit)(EmulationMoveProgress {
            phase: EmulationMoveProgressPhase::Done,
            bytes_done: 0,
            bytes_total: 0,
            files_done: 0,
            files_total: 0,
            current: None,
        });
        outcome
    }

    /// run_move's `try`.
    async fn try_move(
        self: &Arc<Self>,
        from: &Path,
        to: &Path,
        mode: EmulationMoveMode,
        controller: &CancellationToken,
        switched: &Arc<AtomicBool>,
    ) -> anyhow::Result<EmulationMoveResult> {
        let log = &self.deps.log;
        let every = i64::try_from(self.deps.progress_every_ms.unwrap_or(250)).unwrap_or(i64::MAX);
        let plan = self.plan_for(from, to).await?;
        if let Some(blocked) = plan
            .blocked
            .as_deref()
            .filter(|blocked| !blocked.is_empty())
        {
            return Err(anyhow!(blocked.to_string()));
        }
        if plan.same {
            return Ok(result(to, false, 0, 0));
        }
        if mode == EmulationMoveMode::Switch || !plan.has_content {
            tokio::fs::create_dir_all(to).await?;
            self.switch_to(to, from).await?;
            self.after_switch(from, to).await;
            log.info(format!(
                "Emulation folder switched from {} to {} (nothing moved)",
                from.display(),
                to.display()
            ));
            return Ok(result(to, false, 0, 0));
        }
        let effective = if plan.target_has_content || mode == EmulationMoveMode::Merge {
            MoveFolderMode::Merge
        } else {
            MoveFolderMode::Move
        };
        if effective == MoveFolderMode::Move && plan.target_has_content {
            return Err(anyhow!(t_main("mainEmulationMove.blocked.notEmpty", None)));
        }
        let (bytes_total, files_total) = (plan.bytes, plan.files);
        let on_progress: ProgressFn = {
            let emit = self.deps.emit.clone();
            let last = AtomicI64::new(0);
            Arc::new(move |tick: MoveProgressTick| {
                // Every tick but a copy's is told at once.
                let force = progress_phase(&tick) != EmulationMoveProgressPhase::Copying;
                let now = now_ms();
                if !force && now - last.load(Ordering::SeqCst) < every {
                    return;
                }
                last.store(now, Ordering::SeqCst);
                emit(EmulationMoveProgress {
                    phase: progress_phase(&tick),
                    bytes_done: tick.bytes_done,
                    bytes_total,
                    files_done: tick.files_done,
                    files_total,
                    current: tick.current,
                });
            })
        };
        (self.deps.emit)(EmulationMoveProgress {
            phase: EmulationMoveProgressPhase::Measuring,
            bytes_done: 0,
            bytes_total,
            files_done: 0,
            files_total,
            current: None,
        });
        let since = now_ms();
        let journal = Arc::new(ServiceJournal {
            inner: self.clone(),
            from: from.to_path_buf(),
            to: to.to_path_buf(),
            mode: effective,
            since,
            replaced: Mutex::new(Vec::new()),
        });
        log.info(format!(
            "Emulation folder: {} {} -> {} ({} files, {} bytes)",
            effective.as_str(),
            from.display(),
            to.display(),
            plan.files,
            plan.bytes
        ));
        let commit: CommitFn = {
            let inner = self.clone();
            let (from, to) = (from.to_path_buf(), to.to_path_buf());
            let switched = switched.clone();
            Arc::new(move || -> BoxFuture<'static, anyhow::Result<()>> {
                let inner = inner.clone();
                let (from, to) = (from.clone(), to.clone());
                let switched = switched.clone();
                async move {
                    inner.commit_move(&to, &from).await?;
                    switched.store(true, Ordering::SeqCst);
                    Ok(())
                }
                .boxed()
            })
        };
        let outcome = move_emulation_folder(
            from,
            to,
            MoveFolderOptions {
                mode: effective,
                since: Some(since),
                signal: Some(controller.clone()),
                on_progress: Some(on_progress),
                commit,
                journal: Some(journal),
                rename: self.deps.rename.clone(),
                warn: Some(self.warn_fn()),
                lenient_relink: None,
            },
        )
        .await?;
        // Removing the old folder did not finish: the journal ('cleaning') lets the next start finish it.
        if outcome.cleanup_unfinished != Some(true) {
            self.write_journal(None).await?;
        }
        self.after_switch(from, to).await;
        log.info(format!(
            "Emulation folder moved to {}{}; left in the old folder: {}, older files kept: {}",
            to.display(),
            if outcome.renamed { " (renamed)" } else { "" },
            outcome.left_in_old,
            outcome.kept_older
        ));
        Ok(result(to, true, outcome.left_in_old, outcome.kept_older))
    }

    /// run_move's `catch`.
    async fn move_failed(
        &self,
        from: &Path,
        to: &Path,
        controller: &CancellationToken,
        switched: &AtomicBool,
        err: anyhow::Error,
    ) -> anyhow::Result<EmulationMoveResult> {
        let log = &self.deps.log;
        let err = match err.downcast::<StrandedMove>() {
            Ok(stranded) => return self.stranded_at(from, stranded).await,
            Err(err) => err,
        };
        if switched.load(Ordering::SeqCst) {
            // Failed after the switch (never expected: emulation_move.rs treats that part as best effort). The
            // setting names the new folder, which holds every file: the move is done, and the journal stays so the
            // next start finishes emptying the old folder.
            log.warn(format!(
                "Emulation folder move to {}: after the switch: {err}",
                to.display()
            ));
            self.after_switch(from, to).await;
            return Ok(result(to, true, self.files_in(from).await, 0));
        }
        // A failure before the switch left the old folder and the setting as they were (emulation_move.rs). When its
        // undo did not finish (a file of the new place not put back, a link not pointed back), the journal stays and
        // the next start finishes it.
        let cause = match err.downcast::<RollbackUnfinished>() {
            Ok(unfinished) => {
                log.warn(format!(
                    "Emulation folder move to {}: putting it back did not finish; the next start finishes it",
                    to.display()
                ));
                unfinished.original
            }
            Err(err) => {
                self.write_journal(None).await?;
                err
            }
        };
        if controller.is_cancelled() {
            return Err(cause.context(t_main("mainEmulationMove.cancelled", None)));
        }
        log.warn(format!(
            "Emulation folder move to {} failed: {cause}",
            to.display()
        ));
        Err(cause)
    }

    /// A move on one drive whose switch failed and whose folder could not be renamed back: every file stands at the
    /// new place, so the setting follows it (the old place may hold a few files written meanwhile: left there).
    async fn stranded_at(
        &self,
        from: &Path,
        err: StrandedMove,
    ) -> anyhow::Result<EmulationMoveResult> {
        let log = &self.deps.log;
        let to = err.dir.clone();
        log.warn(format!(
            "Emulation folder move to {to}: the switch failed ({}) and the folder could not be put back ({}): {to} is used now",
            err.original,
            err.put_back,
            to = to.display()
        ));
        let linked = match relink_tree(&to, from, &to, Some(self.warn_fn()), Some(true)).await {
            Ok(_) => true,
            Err(e) => {
                log.warn_with("links in the moved folder", format!("{e:#}"));
                false
            }
        };
        // settings.json not written: the journal ('renamed') stays, and the next start switches it again. A link not
        // pointed at the new place: it stays too, and the next start points it.
        if !self.adopt(from, &to).await {
            return Err(err.original);
        }
        if linked {
            self.write_journal(None).await?;
        }
        let left_in_old = self.files_in(from).await;
        log.info(format!(
            "Emulation folder moved to {} (renamed); left in the old folder: {left_in_old}",
            to.display()
        ));
        Ok(result(&to, true, left_in_old, 0))
    }

    /// Old files (not links) the copy at `to` does not hold as they are: written after the copy, or missing there.
    async fn changed_since_copy(
        &self,
        from: &Path,
        to: &Path,
        since: Option<i64>,
    ) -> anyhow::Result<i64> {
        let is_copied = copied_to(from, to, since);
        let mut changed: i64 = 0;
        // The walk, without recursion: a folder's entries are visited in its listing's order, depth first.
        let mut pending: Vec<PathBuf> = vec![from.to_path_buf()];
        while let Some(path) = pending.pop() {
            let Some(st) = lstat_or_none(&path).await else {
                continue;
            };
            if st.is_symbolic_link() {
                continue;
            }
            if st.is_directory() {
                let names = fs_hooks::readdir(&path).await?;
                pending.extend(names.into_iter().rev().map(|name| path.join(name)));
            } else if st.is_file() && !is_copied(path.clone(), st, None).await? {
                changed += 1;
            }
        }
        Ok(changed)
    }

    /// One step of repair_merge: a failure is counted and warned about, and the rest still done.
    async fn repair_step(
        &self,
        repair: &mut Repair,
        what: String,
        run: impl std::future::Future<Output = anyhow::Result<()>>,
    ) -> bool {
        match run.await {
            Ok(()) => true,
            Err(err) => {
                repair.failed += 1;
                self.deps
                    .log
                    .warn(format!("Emulation folder merge repair: {what}: {err}"));
                false
            }
        }
    }

    fn repair_visit<'a>(&'a self, repair: &'a mut Repair, dir: PathBuf) -> BoxFuture<'a, ()> {
        async move {
            let names: Vec<String> = fs_hooks::readdir(&dir)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|name| name.to_string_lossy().into_owned())
                .collect();
            let lower: HashSet<String> = names.iter().map(|n| n.to_lowercase()).collect();
            // base name -> its newest backup (the highest -N).
            let mut backups: IndexMap<String, (String, f64)> = IndexMap::new();
            for name in &names {
                let path = dir.join(name);
                let Some(st) = lstat_or_none(&path).await else {
                    continue;
                };
                if st.is_directory() && !st.is_symbolic_link() {
                    self.repair_visit(repair, path).await;
                    continue;
                }
                if !st.is_file() {
                    continue;
                }
                if name.to_lowercase().ends_with(".playout-new") {
                    let what = format!("{} not removed", path.display());
                    self.repair_step(repair, what, async {
                        rm_force(&path).await?;
                        Ok(())
                    })
                    .await;
                    continue;
                }
                let Some(m) = OLD_BACKUP.captures(name) else {
                    continue;
                };
                let base = &m[1];
                // A cut name (a very long one) cannot be mapped back: left as it is.
                if CUT_NAME.is_match(base) || lower.contains(&base.to_lowercase()) {
                    continue;
                }
                let n: f64 = match m.get(2) {
                    Some(number) => number.as_str().parse().unwrap_or(f64::NAN),
                    None => 1.0,
                };
                if backups.get(base).is_none_or(|(_, was)| n > *was) {
                    backups.insert(base.to_string(), (name.clone(), n));
                }
            }
            for (base, (name, _)) in backups {
                let (backup, path) = (dir.join(&name), dir.join(&base));
                let what = format!("{} not put back", backup.display());
                if self
                    .repair_step(repair, what, async {
                        rename_retry_hooked(&backup, &path).await?;
                        Ok(())
                    })
                    .await
                {
                    repair.repaired += 1;
                }
            }
        }
        .boxed()
    }

    /// A merge cut short before its switch: a file of the new place that was being replaced comes back under its own
    /// name (from its *.playout-old backup), and copies not put in place yet (*.playout-new) go. Every file is still
    /// in the old folder.
    async fn repair_merge(&self, to: &Path, replaced: &[Value]) -> anyhow::Result<i64> {
        let mut repair = Repair::default();
        // Recorded replacements first (newest first): a backup still there goes back over whatever stands at its
        // name (the old folder's copy, which is still in the old folder; made writable first, as Windows refuses to
        // rename over a read-only file).
        for entry in replaced.iter().rev() {
            let (Some(path), Some(backup)) = (
                entry.get("path").and_then(Value::as_str),
                entry.get("backup").and_then(Value::as_str),
            ) else {
                continue;
            };
            if !is_same_or_inside(to, path) || !is_same_or_inside(to, backup) {
                continue;
            }
            if !lstat_or_none(Path::new(backup))
                .await
                .is_some_and(|st| st.is_file())
            {
                continue;
            }
            let what = format!("{backup} not put back");
            if self
                .repair_step(&mut repair, what, rename_over(backup, path, None))
                .await
            {
                repair.repaired += 1;
            }
        }
        self.repair_visit(&mut repair, to.to_path_buf()).await;
        if repair.failed != 0 {
            return Err(anyhow!(
                "{} files of {} could not be put back",
                repair.failed,
                to.display()
            ));
        }
        Ok(repair.repaired)
    }

    async fn run_recovery(&self) {
        let log = &self.deps.log;
        let journal_file = &self.journal_file;
        let text_of_journal = match tokio::fs::read(journal_file).await {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => return, // no move was under way
        };
        let record: Value = match serde_json::from_str(&text_of_journal) {
            Ok(record) => record,
            Err(_) => {
                // Cannot be read (it is written whole, so this is damage from outside PlayOut): what it held is
                // unknown, so nothing is touched, and it is kept aside (never deleted) for a look.
                log.warn(format!(
                    "Emulation folder move journal {0} cannot be read: kept as {0}.unreadable",
                    journal_file.display()
                ));
                let _ =
                    rename_retry_hooked(journal_file, &with_suffix(journal_file, ".unreadable"))
                        .await;
                return;
            }
        };
        let (Some(from), Some(to)) = (
            record.get("from").and_then(Value::as_str),
            record.get("to").and_then(Value::as_str),
        ) else {
            let _ = self.write_journal(None).await;
            return;
        };
        let (from, to) = (PathBuf::from(from), PathBuf::from(to));
        let mode = record.get("mode").and_then(Value::as_str).unwrap_or("");
        let phase = record.get("phase").and_then(Value::as_str).unwrap_or("");
        let since: Option<i64> = record
            .get("since")
            .and_then(Value::as_f64)
            .map(|since| since as i64);
        // The journal stays for the next start (this one could not finish).
        let mut keep = false;
        if let Err(err) = self
            .recover_record(&record, &from, &to, mode, phase, since, &mut keep)
            .await
        {
            // Tried again at the next start.
            keep = true;
            log.warn(format!("Emulation folder move recovery failed: {err}"));
        }
        if !keep {
            let _ = self.write_journal(None).await;
        }
    }

    /// run_recovery's `try`: what the journal's record calls for.
    #[allow(clippy::too_many_arguments)]
    async fn recover_record(
        &self,
        record: &Value,
        from: &Path,
        to: &Path,
        mode: &str,
        phase: &str,
        since: Option<i64>,
        keep: &mut bool,
    ) -> anyhow::Result<()> {
        let log = &self.deps.log;
        // The folder in use, read again right before anything is removed (never decided once for the whole
        // recovery).
        let in_use = || comparable(self.current());
        let (from_key, to_key) = (comparable(from), comparable(to));
        let (from_text, to_text) = (from.display(), to.display());
        if mode == "move" && phase == "renamed" {
            if in_use() == from_key && has_content(to).await {
                // The rename went through and the setting did not follow: every file stands at `to`, which is used
                // now. (A link not pointed there keeps the journal: the next start points it, see below.)
                let linked = relink_tree(to, from, to, Some(self.warn_fn()), Some(true))
                    .await
                    .is_ok();
                if !self.adopt(from, to).await || !linked {
                    *keep = true;
                }
                let left = self.files_in(from).await;
                log.warn(format!(
                    "Emulation folder move to {to_text} was cut short after the rename: {to_text} is used now{}",
                    if left != 0 {
                        format!(" ({left} files written meanwhile stay in {from_text})")
                    } else {
                        String::new()
                    }
                ));
            } else if in_use() == from_key && lstat_or_none(from).await.is_some() {
                // Never renamed, or renamed back: links that were pointed at `to` point back (one that fails: next
                // start).
                relink_tree(from, to, from, Some(self.warn_fn()), Some(true)).await?;
            } else if in_use() == to_key && lstat_or_none(to).await.is_some() {
                // Switched (by a stranded move or an earlier start) with links left pointing at `from`: pointed now.
                relink_tree(to, from, to, Some(self.warn_fn()), Some(true)).await?;
            }
        } else if mode == "move" && phase == "copying" {
            // Cut short mid-copy: the old folder is whole and still in use; the partial copy goes.
            remove_tree(staging_dir(to)).await?;
            log.info(format!(
                "Emulation folder move to {to_text} was cut short: the partial copy was removed"
            ));
        } else if mode == "move" && phase == "rolling-back" {
            // The switch failed and the copy was being removed: the old folder is whole and in use; the rest goes.
            if in_use() != to_key && lstat_or_none(from).await.is_some() {
                remove_tree(to).await?;
                log.info(format!(
                    "Emulation folder move to {to_text} was undone: the copy was removed"
                ));
            }
        } else if mode == "move" && (phase == "copied" || phase == "cleaning") {
            let mut finish = true;
            if phase == "copied" && in_use() == from_key && truthy(record.get("adopted")) {
                // Switched to at an earlier start whose settings.json could not be written: the copy was in use
                // since.
                if !self.adopt(from, to).await {
                    finish = false;
                    *keep = true;
                }
            } else if phase == "copied" && in_use() == from_key {
                // The copy was complete and checked when recorded: switched to only while it still holds all of it
                // (an undo cut short may have removed part of it), and while the old folder, still in use while
                // PlayOut was closed, has nothing newer (a save played meanwhile).
                // `record.copy ?? (await measureTree(from))`: the record's totals as they are, numbers or not.
                let expected: (Option<f64>, Option<f64>) = match record.get("copy") {
                    None | Some(Value::Null) => {
                        let measured = measure_tree(from, None).await?;
                        (Some(measured.files as f64), Some(measured.bytes as f64))
                    }
                    Some(copy) => (
                        copy.get("files").and_then(Value::as_f64),
                        copy.get("bytes").and_then(Value::as_f64),
                    ),
                };
                let copy = measure_tree(to, None).await?;
                let whole =
                    expected.0 == Some(copy.files as f64) && expected.1 == Some(copy.bytes as f64);
                let changed = if whole {
                    self.changed_since_copy(from, to, since).await?
                } else {
                    -1
                };
                if changed != 0 {
                    finish = false;
                    // Only what the old folder holds as it is goes (copies); anything else at the new place stays.
                    let left = if in_use() != to_key {
                        remove_copied_tree(to, copied_to(to, from, since)).await?
                    } else {
                        0
                    };
                    let what = if changed < 0 {
                        format!(
                            "Emulation folder move to {to_text} was cut short and its copy was not whole ({} of {} files)",
                            copy.files,
                            match expected.0 {
                                Some(files) => files.to_string(),
                                None => "undefined".to_string(),
                            }
                        )
                    } else {
                        format!(
                            "Emulation folder move to {to_text} was cut short and {changed} files of {from_text} changed since the copy"
                        )
                    };
                    log.warn(format!(
                        "{what}: the copy was removed{}, {from_text} stays in use",
                        if left != 0 {
                            format!(" ({left} files not in {from_text} stay in {to_text})")
                        } else {
                            String::new()
                        }
                    ));
                } else if !self.adopt(from, to).await {
                    finish = false;
                    *keep = true;
                    // `{ ...record, adopted: true }`.
                    let mut adopted = record.clone();
                    if let Value::Object(fields) = &mut adopted {
                        fields.insert("adopted".to_string(), Value::Bool(true));
                    }
                    self.write_journal(Some(&adopted)).await?;
                }
            } else if phase == "cleaning" && in_use() == to_key {
                // Closed while the old folder was being emptied: what follows the switch may not have run either.
                self.after_switch(from, to).await;
            }
            if finish && in_use() == to_key && from_key != to_key {
                // Only old files the new place holds as they are (and links made there); anything else stays.
                let left = remove_copied_tree(from, copied_to(from, to, since)).await?;
                log.info(format!(
                    "Emulation folder move to {to_text} finished{}",
                    if left != 0 {
                        format!(" ({left} files left in {from_text})")
                    } else {
                        String::new()
                    }
                ));
            }
        } else if mode == "merge" {
            // Before the switch every file is still in the old folder (merges copy); after it, what was copied is in
            // the new one. Either way nothing is lost; the old folder is left for the user. A file of the new place
            // that was being replaced comes back under its own name.
            let repaired = if phase == "merging" && in_use() != to_key {
                let replaced: &[Value] = record
                    .get("replaced")
                    .and_then(Value::as_array)
                    .map_or(&[], Vec::as_slice);
                self.repair_merge(to, replaced).await?
            } else {
                0
            };
            log.warn(format!(
                "Emulation folder merge into {to_text} was cut short ({phase}); {from_text} is left as it is{}",
                if repaired != 0 {
                    format!(" ({repaired} files of {to_text} put back)")
                } else {
                    String::new()
                }
            ));
        }
        Ok(())
    }
}
