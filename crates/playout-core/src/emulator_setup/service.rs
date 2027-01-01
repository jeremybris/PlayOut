//! The emulator setup: downloads, unpacks and sets up the catalog's emulators (docs/emulator-setup.md).
//!
//! PORT-NOTE: the TypeScript service was one closure over mutable variables, run on Node's single thread. Here the
//! variables are the fields of `State` behind one mutex (never held across an `.await`), promise chains
//! (`exclusiveChain`, `pcsx2Step`) are `Chain`s of signals, and timers are tasks that check their slot before they
//! fire. What ran "at once" in TypeScript (the first part of `setup`, `update` and `dispose`) still runs before the
//! returned future is polled.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf, MAIN_SEPARATOR};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use anyhow::anyhow;
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::{IndexMap, IndexSet};
use parking_lot::{Mutex, MutexGuard};
use playout_shared::api::Unsubscribe;
use playout_shared::translate_vars;
use playout_shared::types::{
    EmulatorSetupItem, EmulatorSetupItemState, EmulatorSetupProgress, EmulatorSetupProgressStage,
    EmulatorSetupStatus, EmulatorUpdateItem, EmulatorUpdateItemResult, EmulatorUpdateReport,
    EmulatorsSettingsPatch, Settings, SettingsPatch,
};
use regex::Regex;
use serde_json::{json, Map, Value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::archive::{
    extract_archive as real_extract_archive, ExtractArchiveDeps, ExtractArchiveOptions, SevenZipFn,
};
use super::bios::{sync_bios as real_sync_bios, BiosContext};
use super::catalog::EMULATOR_CATALOG;
use super::configure::{
    add_model2_rom_dir, configure_emulator as real_configure_emulator, configure_version_of,
    localize_rpcs3_vfs,
};
use super::download::{download_file as real_download_file, Fetch, HttpDeps};
use super::drive_folder::{
    download_drive_folder as real_download_drive_folder, DownloadDriveFolderResult,
    DriveFolderProgress, DriveFolderSource, DRIVE_MARKER,
};
use super::overlay::{journal_of, keep_rule, overlay_folder, recover_overlay};
use super::overlay::{OverlayOptions, RecoverOverlayResult};
use super::pcsx2_game_list::{
    ensure_pcsx2_game_listed, list_pcsx2_games, pcsx2_games_needing_work, pcsx2_restore_pending,
    pcsx2_scannable, restore_after_scan, GameListResult, GamesNeedingWork, IsRunning,
    ListPcsx2GamesOptions, OthersRunning, Pcsx2GameListDeps, ReadDeps, ShouldStop, SleepFn,
    BACKGROUND_SCAN_TIMEOUT_MS,
};
use super::pcsx2_memory_cards::{fix_shared_memory_card, FixSharedMemoryCardOptions};
use super::presets::ryujinx::{
    refresh_ryujinx_controllers as real_refresh_ryujinx_controllers,
    RefreshRyujinxControllersOptions,
};
use super::presets::types::{PresetContext, PresetDeferredError, StartHidden, StartHiddenOptions};
use super::presets::{PRESETS, PRESETS_VERSION};
use super::run::{
    run_elevated as real_run_elevated, run_process, start_hidden as real_start_hidden,
    RunElevatedOptions,
};
use super::runtimes::{
    ensure_runtimes as real_ensure_runtimes, runtimes_missing as real_runtimes_missing,
    DownloadFileFn, EnsureRuntimesFn, OnRuntimeBytes, RuntimeDeps, RuntimesMissingFn,
};
use super::sevenzip::ensure_seven_zip as real_ensure_seven_zip;
use super::sources::resolve_source as real_resolve_source;
use super::types::{
    ConfigureContext, EmulatorSpec, InstalledEmulator, InstalledEmulatorSource, ResolvedDownload,
    Runner, RunnerOptions, RuntimeId, SetupManifest, SourceSpec,
};
use crate::emulation::emulation_dir::emulation_dir_of;
use crate::emulation::ps3_installed::installed_ps3_paths;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::store::settings_store::SettingsStore;
use crate::system::registry::{registry_value, RegistryHive};
use crate::util::fs::{
    is_file, is_missing, path_exists, rename_retry, RenameRetryOptions, RM_RETRY,
};
use crate::util::paths::resolve;
use crate::util::real_fs::{rm, RmOptions};
use crate::util::text::js_trim;

/// `typeof resolveSource`.
pub type ResolveSourceFn = Arc<
    dyn Fn(SourceSpec, HttpDeps) -> BoxFuture<'static, anyhow::Result<Vec<ResolvedDownload>>>
        + Send
        + Sync,
>;
/// `typeof downloadDriveFolder`'s `onProgress`.
pub type OnDriveProgress = Arc<dyn Fn(DriveFolderProgress) + Send + Sync>;
/// `typeof downloadDriveFolder`: `(source, dest, deps, onProgress)`.
pub type DownloadDriveFolderFn = Arc<
    dyn Fn(
            DriveFolderSource,
            PathBuf,
            HttpDeps,
            Option<OnDriveProgress>,
        ) -> BoxFuture<'static, anyhow::Result<DownloadDriveFolderResult>>
        + Send
        + Sync,
>;
/// `typeof ensureSevenZip`: `(workDir, deps)`.
pub type EnsureSevenZipFn =
    Arc<dyn Fn(PathBuf, HttpDeps) -> BoxFuture<'static, anyhow::Result<PathBuf>> + Send + Sync>;
/// `typeof extractArchive`: `(file, destDir, deps, options)`.
pub type ExtractArchiveFn = Arc<
    dyn Fn(
            PathBuf,
            PathBuf,
            ExtractArchiveDeps,
            Option<ExtractArchiveOptions>,
        ) -> BoxFuture<'static, anyhow::Result<()>>
        + Send
        + Sync,
>;
/// `typeof configureEmulator`: `(id, ctx)`.
pub type ConfigureEmulatorFn =
    Arc<dyn Fn(String, ConfigureContext) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// `typeof syncBios`.
///
/// PORT-NOTE: the real BIOS sync never fails; the result keeps the seam the TypeScript test used (a sync that
/// throws).
pub type SyncBiosFn =
    Arc<dyn Fn(BiosContext) -> BoxFuture<'static, anyhow::Result<Vec<String>>> + Send + Sync>;

/// The module functions the service drives (injectable for tests).
///
/// PORT-NOTE: TypeScript's `Partial<EmulatorSetupModules>` laid over the real functions: a field left `None` is the
/// real function. The functions take owned arguments, so a test's closure can keep them.
#[derive(Clone, Default)]
pub struct EmulatorSetupModules {
    pub resolve_source: Option<ResolveSourceFn>,
    pub download_file: Option<DownloadFileFn>,
    /// Downloads a 'drive-folder' source (an unpacked emulator folder) file by file.
    pub download_drive_folder: Option<DownloadDriveFolderFn>,
    pub ensure_seven_zip: Option<EnsureSevenZipFn>,
    pub extract_archive: Option<ExtractArchiveFn>,
    pub configure_emulator: Option<ConfigureEmulatorFn>,
    pub sync_bios: Option<SyncBiosFn>,
    pub ensure_runtimes: Option<EnsureRuntimesFn>,
    pub runtimes_missing: Option<RuntimesMissingFn>,
}

impl EmulatorSetupModules {
    async fn resolve_source(
        &self,
        spec: &SourceSpec,
        deps: &HttpDeps,
    ) -> anyhow::Result<Vec<ResolvedDownload>> {
        match &self.resolve_source {
            Some(resolve) => resolve(spec.clone(), deps.clone()).await,
            None => real_resolve_source(spec, deps).await,
        }
    }

    async fn download_file(
        &self,
        d: &ResolvedDownload,
        dir: &Path,
        deps: &HttpDeps,
        on_bytes: Option<OnRuntimeBytes>,
    ) -> anyhow::Result<PathBuf> {
        match &self.download_file {
            Some(download) => download(d.clone(), dir.to_path_buf(), deps.clone(), on_bytes).await,
            None => real_download_file(d, dir, deps, on_bytes.as_deref()).await,
        }
    }

    async fn download_drive_folder(
        &self,
        source: &DriveFolderSource,
        dest: &Path,
        deps: &HttpDeps,
        on_progress: Option<OnDriveProgress>,
    ) -> anyhow::Result<DownloadDriveFolderResult> {
        match &self.download_drive_folder {
            Some(download) => {
                download(
                    source.clone(),
                    dest.to_path_buf(),
                    deps.clone(),
                    on_progress,
                )
                .await
            }
            None => {
                real_download_drive_folder(source, dest, deps, on_progress.as_deref(), None).await
            }
        }
    }

    async fn ensure_seven_zip(&self, work_dir: &Path, deps: &HttpDeps) -> anyhow::Result<PathBuf> {
        match &self.ensure_seven_zip {
            Some(ensure) => ensure(work_dir.to_path_buf(), deps.clone()).await,
            None => real_ensure_seven_zip(work_dir, deps).await,
        }
    }

    async fn extract_archive(
        &self,
        file: &Path,
        dest_dir: &Path,
        deps: &ExtractArchiveDeps,
        options: Option<ExtractArchiveOptions>,
    ) -> anyhow::Result<()> {
        match &self.extract_archive {
            Some(extract) => {
                extract(
                    file.to_path_buf(),
                    dest_dir.to_path_buf(),
                    deps.clone(),
                    options,
                )
                .await
            }
            None => real_extract_archive(file, dest_dir, deps, options).await,
        }
    }

    async fn configure_emulator(&self, id: &str, ctx: &ConfigureContext) -> anyhow::Result<()> {
        match &self.configure_emulator {
            Some(configure) => configure(id.to_string(), ctx.clone()).await,
            None => real_configure_emulator(id, ctx).await,
        }
    }

    async fn sync_bios(&self, ctx: &BiosContext) -> anyhow::Result<Vec<String>> {
        match &self.sync_bios {
            Some(sync) => sync(ctx.clone()).await,
            None => Ok(real_sync_bios(ctx).await),
        }
    }

    async fn ensure_runtimes(&self, needs: &[RuntimeId], deps: &RuntimeDeps) -> Vec<String> {
        match &self.ensure_runtimes {
            Some(ensure) => ensure(needs.to_vec(), deps.clone()).await,
            None => real_ensure_runtimes(needs, deps).await,
        }
    }

    async fn runtimes_missing(&self, needs: &[RuntimeId], deps: &RuntimeDeps) -> Vec<RuntimeId> {
        match &self.runtimes_missing {
            Some(missing) => missing(needs.to_vec(), deps.clone()).await,
            None => real_runtimes_missing(needs, deps).await,
        }
    }
}

/// How long a PCSX2 launch waits for a PCSX2 that is still closing.
pub const PCSX2_CLOSE_WAIT_MS: i64 = 15_000;

/// The settings as the service reads and writes them (`{ get(); update(patch); onChange?(listener) }`): the
/// settings store, or a test's own.
pub trait EmulatorSetupSettings: Send + Sync {
    fn get(&self) -> Settings;
    fn update(&self, patch: SettingsPatch);
    /// `None`: these settings have no change listeners (TypeScript's optional `onChange`).
    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Option<Unsubscribe> {
        let _ = listener;
        None
    }
}

impl EmulatorSetupSettings for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }

    fn update(&self, patch: SettingsPatch) {
        SettingsStore::update(self, patch);
    }

    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Option<Unsubscribe> {
        Some(SettingsStore::on_change(
            self,
            move |settings: &Settings| listener(settings),
        ))
    }
}

/// `runElevated(file, args)`: the exit code (1223 = UAC declined), `None` when it could not run.
pub type RunElevatedFn = super::runtimes::RunElevated;
/// `readRegistry(hive, key, valueName)`: one registry value as text, `None` when it is missing.
pub type ReadRegistryFn = super::runtimes::ReadRegistry;
/// One emulator's presets as the service holds them.
///
/// PORT-NOTE: `presets::ApplyPresets` is a plain function pointer; the service's seam is a closure, so a test's
/// presets can record their calls.
pub type PresetFn =
    Arc<dyn for<'a> Fn(&'a PresetContext) -> BoxFuture<'a, anyhow::Result<()>> + Send + Sync>;
/// `refreshRyujinxControllers(ctx)`.
pub type RefreshRyujinxFn = Arc<
    dyn Fn(RefreshRyujinxControllersOptions) -> BoxFuture<'static, anyhow::Result<()>>
        + Send
        + Sync,
>;

pub struct EmulatorSetupDeps {
    pub settings: Arc<dyn EmulatorSetupSettings>,
    pub user_data: PathBuf,
    /// The folder of PlayOut.exe: PORTABLE_EXECUTABLE_DIR || dirname(process.execPath).
    pub exe_dir: PathBuf,
    /// The folders PlayOut ran from before, when it moved since (util/install_move.rs): emulator paths saved inside
    /// their Emulators folder (Browse, RetroArch cores) follow to this one.
    pub previous_exe_dirs: Option<Vec<PathBuf>>,
    pub emit: Arc<dyn Fn(EmulatorSetupProgress) + Send + Sync>,
    pub log: Logger,
    /// Called after a run installed at least one emulator (the emulator resolver drops its cache).
    pub on_installed: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Called after configuring RPCS3 moved its hard drive or brought games into it (the library lists them by path).
    pub on_ps3_games_moved: Option<Arc<dyn Fn() + Send + Sync>>,
    /// The emulators to set up (tests); defaults to EMULATOR_CATALOG.
    pub catalog: Option<Vec<EmulatorSpec>>,
    pub fetch: Option<Fetch>,
    pub run: Option<Runner>,
    pub run_elevated: Option<RunElevatedFn>,
    pub read_registry: Option<ReadRegistryFn>,
    pub modules: Option<EmulatorSetupModules>,
    /// Emulators set up at once (default 3).
    pub concurrency: Option<usize>,
    /// The fullscreen and controller presets per id (tests); defaults to presets/mod.rs PRESETS.
    pub presets: Option<IndexMap<String, PresetFn>>,
    /// The presets version recorded in the manifest (tests); defaults to PRESETS_VERSION.
    pub presets_version: Option<u32>,
    /// Tests: the current configure version of an emulator (configure.rs configure_version_of).
    pub configure_version_of: Option<Arc<dyn Fn(&str) -> u32 + Send + Sync>>,
    pub start_hidden: Option<StartHidden>,
    pub refresh_ryujinx_controllers: Option<RefreshRyujinxFn>,
    /// How long before_launch may hold a launch (default 5000 ms).
    pub before_launch_timeout_ms: Option<u64>,
    /// Waits between checks while a PCSX2 still closes (tests).
    pub sleep: Option<SleepFn>,
    /// Delay before reconfiguring after the data folder changes (default 1500 ms).
    pub debounce_ms: Option<u64>,
    /// Minimum gap between progress events (default 250 ms: at most 4 per second).
    pub progress_interval_ms: Option<u64>,
    /// The wall clock in milliseconds since the epoch.
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    /// The Program Files folders no root may be under (tests); defaults to %ProgramFiles%, %ProgramW6432%,
    /// %ProgramFiles(x86)%.
    pub program_files_dirs: Option<Vec<PathBuf>>,
    /// Whether a game session runs (the launcher's); the PCSX2 pre-warm waits while one does.
    pub is_game_running: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// The PS2 game files of the library, for the PCSX2 pre-warm.
    pub pcsx2_roms: Option<Arc<dyn Fn() -> Vec<String> + Send + Sync>>,
    /// Whether a process lives (default: a signal-0 probe; "not permitted" counts as alive).
    pub is_pid_alive: Option<Arc<dyn Fn(u32) -> bool + Send + Sync>>,
    /// Delay before a pre-warm pass (default 5000 ms; debounces its triggers).
    pub prewarm_delay_ms: Option<u64>,
    /// Time limit of a pre-warm's hidden scan, closing included (default BACKGROUND_SCAN_TIMEOUT_MS).
    pub prewarm_scan_timeout_ms: Option<u64>,
    /// How often, after a background scan stopped by another PCSX2, PlayOut checks whether PCSX2 is closed to put
    /// the scan's settings back (default RESTORE_CHECK_MS).
    pub restore_check_ms: Option<u64>,
}

impl EmulatorSetupDeps {
    /// The required dependencies, everything else at its default.
    pub fn new(
        settings: Arc<dyn EmulatorSetupSettings>,
        user_data: impl Into<PathBuf>,
        exe_dir: impl Into<PathBuf>,
        emit: Arc<dyn Fn(EmulatorSetupProgress) + Send + Sync>,
        log: Logger,
    ) -> Self {
        EmulatorSetupDeps {
            settings,
            user_data: user_data.into(),
            exe_dir: exe_dir.into(),
            previous_exe_dirs: None,
            emit,
            log,
            on_installed: None,
            on_ps3_games_moved: None,
            catalog: None,
            fetch: None,
            run: None,
            run_elevated: None,
            read_registry: None,
            modules: None,
            concurrency: None,
            presets: None,
            presets_version: None,
            configure_version_of: None,
            start_hidden: None,
            refresh_ryujinx_controllers: None,
            before_launch_timeout_ms: None,
            sleep: None,
            debounce_ms: None,
            progress_interval_ms: None,
            now: None,
            program_files_dirs: None,
            is_game_running: None,
            pcsx2_roms: None,
            is_pid_alive: None,
            prewarm_delay_ms: None,
            prewarm_scan_timeout_ms: None,
            restore_check_ms: None,
        }
    }
}

/// No pre-warm scan starts this long after a launch began (its emulator may not show up as a session yet).
pub const PREWARM_QUIET_MS: i64 = 30_000;
/// At most this many games go into one pre-warm scan (the rest wait for the next pass).
pub const PREWARM_BATCH: usize = 300;
/// Update all emulators leaves an emulator alone when PlayOut began launching it this recently (the launch may not
/// show in the process list yet).
pub const LAUNCH_QUIET_MS: i64 = 15_000;
/// dispose waits at most this long for a background PCSX2 scan to close and put its settings back.
pub const DISPOSE_WAIT_MS: u64 = 5_000;
/// After a background scan another PCSX2 stopped: how often to check that PCSX2 is closed to put its settings back.
pub const RESTORE_CHECK_MS: u64 = 60_000;

/// What the launcher knows when it starts an emulator game (`before_launch`'s `context`).
pub use crate::launcher::launcher::BeforeLaunchContext;

/// `before_launch`'s optional `exe`: a path, or `None` (also `Option<&Path>`).
pub trait LaunchExe {
    fn launch_exe(&self) -> Option<&Path>;
}

impl LaunchExe for Option<&Path> {
    fn launch_exe(&self) -> Option<&Path> {
        *self
    }
}

impl LaunchExe for &Path {
    fn launch_exe(&self) -> Option<&Path> {
        Some(self)
    }
}

impl LaunchExe for &PathBuf {
    fn launch_exe(&self) -> Option<&Path> {
        Some(self.as_path())
    }
}

/// `process.kill(pid, 0)`: true when the process lives, or may not be asked (EPERM).
fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signal 0 sends nothing; it only checks that the process exists.
        if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
            return true;
        }
        io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        win_process::alive(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

/// What Node's `process.kill(pid, 0)` does on Windows (libuv uv_kill): open the process and read its exit code.
#[cfg(windows)]
mod win_process {
    use std::ffi::c_void;

    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const STILL_ACTIVE: u32 = 259;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn GetExitCodeProcess(handle: *mut c_void, code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    pub(super) fn alive(pid: u32) -> bool {
        // SAFETY: plain Win32 calls; the handle is closed before returning and `code` outlives the call.
        unsafe {
            let handle = OpenProcess(
                PROCESS_TERMINATE | PROCESS_QUERY_INFORMATION | SYNCHRONIZE,
                0,
                pid,
            );
            if handle.is_null() {
                // No such process is "invalid parameter" (ESRCH); only "access denied" (EPERM) counts as alive.
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut code);
            let denied = ok == 0 && GetLastError() == ERROR_ACCESS_DENIED;
            CloseHandle(handle);
            if ok == 0 {
                return denied;
            }
            code == STILL_ACTIVE
        }
    }
}

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// Node's `basename(path).toLowerCase()`.
fn base_lower(path: impl AsRef<Path>) -> String {
    base_name(path).to_lowercase()
}

fn base_name(path: impl AsRef<Path>) -> String {
    path.as_ref()
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Node's `dirname(path)`.
fn dir_name(path: impl AsRef<Path>) -> PathBuf {
    match path.as_ref().parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        Some(_) => PathBuf::from("."),
        None => path.as_ref().to_path_buf(),
    }
}

/// `path` with `suffix` added to its last part (`${path}${suffix}`).
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

/// `new Date(ms).toISOString()`.
fn iso(ms: i64) -> String {
    match chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms) {
        Some(date) => date.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        None => String::new(),
    }
}

/// `err.message`.
fn message(err: &anyhow::Error) -> String {
    err.to_string()
}

const RM_FORCE: RmOptions = RmOptions {
    recursive: false,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};

fn empty_manifest_value() -> Value {
    json!({
        "version": 1,
        "installed": {},
        "configuredFor": null,
        "configured": {},
        "completed": false,
        "presets": {}
    })
}

fn empty_manifest() -> SetupManifest {
    serde_json::from_value(empty_manifest_value()).expect("the empty manifest is a manifest")
}

/// One `installed` entry of the manifest schema: `{ version, exe (not empty), installedAt, source?, channel?,
/// updatedAt? }`, other keys dropped. `None` when it does not fit.
fn installed_entry_of(value: &Value) -> Option<Value> {
    let entry = value.as_object()?;
    let mut out = Map::new();
    out.insert(
        "version".into(),
        Value::String(entry.get("version")?.as_str()?.to_string()),
    );
    let exe = entry.get("exe")?.as_str()?;
    if exe.is_empty() {
        return None;
    }
    out.insert("exe".into(), Value::String(exe.to_string()));
    out.insert(
        "installedAt".into(),
        Value::String(entry.get("installedAt")?.as_str()?.to_string()),
    );
    if let Some(source) = entry.get("source") {
        if source.as_str()? != "drive-folder" {
            return None;
        }
        out.insert("source".into(), source.clone());
    }
    if let Some(channel) = entry.get("channel") {
        // `z.string().max(40)`: JS string length (UTF-16 units).
        if channel.as_str()?.encode_utf16().count() > 40 {
            return None;
        }
        out.insert("channel".into(), channel.clone());
    }
    if let Some(updated_at) = entry.get("updatedAt") {
        updated_at.as_str()?;
        out.insert("updatedAt".into(), updated_at.clone());
    }
    Some(Value::Object(out))
}

/// `z.record(z.string(), z.number()).default({})`: absent is `{}`; anything but an object of numbers does not fit.
fn number_record_of(value: Option<&Value>) -> Option<Value> {
    let Some(value) = value else {
        return Some(json!({}));
    };
    let mut out = Map::new();
    for (id, version) in value.as_object()? {
        // PORT-NOTE: the typed manifest holds whole numbers. One written as 2.0 or 1.5 (by hand) is rounded down,
        // which compares with a version number as the TypeScript's own value did, instead of losing the manifest.
        let whole = match version.as_i64() {
            Some(whole) => whole,
            None => version.as_f64()?.floor() as i64,
        };
        out.insert(id.clone(), Value::from(whole));
    }
    Some(Value::Object(out))
}

/// The manifest schema (the TypeScript zod `manifestSchema`), with its defaults: manifests written before configure
/// versions have every emulator at version 1 (`configured` {}); before the `completed` flag, not completed (startup's
/// setup run then finds nothing missing); before the presets, none applied (startup applies them).
fn manifest_value_of(parsed: &Value) -> Option<Value> {
    let root = parsed.as_object()?;
    if root.get("version")?.as_f64()? != 1.0 {
        return None;
    }
    let mut installed = Map::new();
    for (id, entry) in root.get("installed")?.as_object()? {
        installed.insert(id.clone(), installed_entry_of(entry)?);
    }
    let configured_for = match root.get("configuredFor")? {
        Value::Null => Value::Null,
        Value::String(dir) => Value::String(dir.clone()),
        _ => return None,
    };
    let completed = match root.get("completed") {
        None => false,
        Some(Value::Bool(completed)) => *completed,
        Some(_) => return None,
    };
    Some(json!({
        "version": 1,
        "installed": installed,
        "configuredFor": configured_for,
        "configured": number_record_of(root.get("configured"))?,
        "completed": completed,
        "presets": number_record_of(root.get("presets"))?,
    }))
}

fn parse_manifest(text: &str) -> SetupManifest {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|parsed| manifest_value_of(&parsed))
        .and_then(|value| serde_json::from_value::<SetupManifest>(value).ok())
        .unwrap_or_else(empty_manifest)
}

/// A manifest entry (`{ version, exe, installedAt, source? }`).
fn installed_emulator(
    version: &str,
    exe: &Path,
    installed_at: &str,
    drive_folder: bool,
) -> InstalledEmulator {
    InstalledEmulator {
        version: version.to_string(),
        exe: text(exe),
        installed_at: installed_at.to_string(),
        source: drive_folder.then_some(InstalledEmulatorSource::DriveFolder),
        channel: None,
        updated_at: None,
    }
}

/// `entry.source === 'drive-folder'`.
fn is_drive_install(entry: &InstalledEmulator) -> bool {
    entry.source == Some(InstalledEmulatorSource::DriveFolder)
}

/// <root>\.playout: PlayOut's own files under the emulators root.
fn playout_dir(root: &Path) -> PathBuf {
    root.join(".playout")
}

fn manifest_path(root: &Path) -> PathBuf {
    playout_dir(root).join("emulators.json")
}

/// The two places the emulators root can be: next to PlayOut.exe, else in the settings folder.
pub fn emulator_root_candidates(
    exe_dir: impl AsRef<Path>,
    user_data: impl AsRef<Path>,
) -> [PathBuf; 2] {
    [
        exe_dir.as_ref().join("Emulators"),
        user_data.as_ref().join("Emulators"),
    ]
}

/// Where PlayOut 0.1.81 put the emulators: <PlayOut.exe folder>\Emulation.
pub fn legacy_emulator_root(exe_dir: impl AsRef<Path>) -> PathBuf {
    exe_dir.as_ref().join("Emulation")
}

/// `path` moved from under `from` to under `to` (case-insensitive prefix), or `None` when it is not under `from`.
pub fn rebase_path(
    path: impl AsRef<Path>,
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
) -> Option<PathBuf> {
    let a = text(resolve(path));
    let b = text(resolve(from));
    if a.to_lowercase() == b.to_lowercase() {
        return Some(resolve(to));
    }
    if !a
        .to_lowercase()
        .starts_with(&format!("{b}{MAIN_SEPARATOR}").to_lowercase())
    {
        return None;
    }
    // `a.slice(b.length + 1)`: JS lengths are UTF-16 units.
    let units: Vec<u16> = a.encode_utf16().collect();
    let rest = String::from_utf16_lossy(units.get(b.encode_utf16().count() + 1..).unwrap_or(&[]));
    Some(resolve(to).join(rest))
}

/// Move a 0.1.81 emulators root (<exeDir>\Emulation, recognised by its .playout\emulators.json) to
/// <exeDir>\Emulators: the folder is renamed when Emulators is absent (or empty), else its entries are moved one by
/// one, skipping names that already exist there. The manifest's exe paths are rewritten. Junctions inside the
/// emulator folders point into the data Emulation folder, so they move unchanged. Returns true when the manifest now
/// lives in the new root; a locked folder (an emulator running) leaves everything in place for the next launch.
pub fn migrate_legacy_root(exe_dir: impl AsRef<Path>, log: &Logger) -> bool {
    let exe_dir = exe_dir.as_ref();
    let legacy = legacy_emulator_root(exe_dir);
    let target = exe_dir.join("Emulators");
    if !manifest_path(&legacy).exists() {
        return false;
    }
    let names_of = |dir: &Path| -> io::Result<Vec<OsString>> {
        std::fs::read_dir(dir)?
            .map(|entry| entry.map(|e| e.file_name()))
            .collect()
    };
    let moved: io::Result<()> = (|| {
        let target_entries = if target.exists() {
            Some(names_of(&target)?)
        } else {
            None
        };
        match target_entries {
            Some(entries) if !entries.is_empty() => {
                for name in names_of(&legacy)? {
                    if target.join(&name).exists() {
                        log.warn(format!(
                            "emulators folder: {} not moved, {} exists",
                            legacy.join(&name).display(),
                            target.join(&name).display()
                        ));
                        continue;
                    }
                    std::fs::rename(legacy.join(&name), target.join(&name))?;
                }
                if names_of(&legacy)?.is_empty() {
                    std::fs::remove_dir(&legacy)?;
                }
            }
            entries => {
                if entries.is_some() {
                    std::fs::remove_dir(&target)?;
                }
                std::fs::rename(&legacy, &target)?;
            }
        }
        Ok(())
    })();
    if let Err(err) = moved {
        log.warn(format!(
            "emulators folder could not be moved from {} to {} yet: {err}",
            legacy.display(),
            target.display()
        ));
    }
    let file = manifest_path(&target);
    if !file.exists() {
        return false;
    }
    let rewritten: anyhow::Result<()> = (|| {
        let mut moved = parse_manifest(&String::from_utf8_lossy(&std::fs::read(&file)?));
        for entry in moved.installed.values_mut() {
            if let Some(rebased) = rebase_path(&entry.exe, &legacy, &target) {
                if rebased.exists() {
                    entry.exe = text(rebased);
                }
            }
        }
        std::fs::write(&file, serde_json::to_string_pretty(&moved)?)?;
        Ok(())
    })();
    match rewritten {
        Ok(()) => {
            log.info(format!(
                "emulators folder moved from {} to {}",
                legacy.display(),
                target.display()
            ));
            true
        }
        Err(err) => {
            log.warn(format!(
                "emulator manifest in {} could not be updated: {err}",
                target.display()
            ));
            false
        }
    }
}

/// %ProgramFiles%, %ProgramW6432% and %ProgramFiles(x86)% (the ones that are set).
fn default_program_files_dirs() -> Vec<PathBuf> {
    ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// True when `dir` is one of `parents` or inside one (resolved, case-insensitive: Windows paths).
pub fn is_under<P: AsRef<Path>>(dir: impl AsRef<Path>, parents: &[P]) -> bool {
    let child = text(resolve(dir)).to_lowercase();
    parents.iter().any(|p| {
        let parent = text(resolve(p)).to_lowercase();
        let parent = parent.trim_end_matches(['\\', '/']);
        child == parent || child.starts_with(&format!("{parent}{MAIN_SEPARATOR}"))
    })
}

/// True when `dir` can be made and written (a small file is written and deleted).
async fn writable(dir: &Path) -> bool {
    let probe = dir.join(format!(
        ".playout-write-test-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_millis()
    ));
    let written: io::Result<()> = async {
        tokio::fs::create_dir_all(dir).await?;
        tokio::fs::write(&probe, "ok").await?;
        rm(&probe, RM_FORCE).await?;
        Ok(())
    }
    .await;
    if written.is_err() {
        let _ = rm(&probe, RM_FORCE).await;
    }
    written.is_ok()
}

static LIBRETRO_CORE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)_libretro\.dll$").expect("pattern"));
static TASKLIST_IMAGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^"([^"]+)""#).expect("pattern"));
static TASKLIST_IMAGE_PID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^"([^"]+)","([0-9]+)""#).expect("pattern"));

/// The lines of a program's output (`split(/\r?\n/)`), trimmed.
fn output_lines(stdout: &str) -> impl Iterator<Item = &str> {
    stdout
        .split('\n')
        .map(|line| js_trim(line.strip_suffix('\r').unwrap_or(line)))
}

/// True when `cores_dir` holds at least one *_libretro.dll.
async fn has_libretro_cores(cores_dir: &Path) -> bool {
    let Ok(mut entries) = tokio::fs::read_dir(cores_dir).await else {
        return false;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if LIBRETRO_CORE.is_match(&entry.file_name().to_string_lossy()) {
            return true;
        }
    }
    false
}

/// The Drive marker (drive_folder.rs DRIVE_MARKER) in an emulator folder: it was installed from a Drive folder.
/// Returns the version it records ('drive' when it names none).
async fn read_drive_marker(emu_dir: &Path) -> Option<String> {
    let bytes = tokio::fs::read(emu_dir.join(DRIVE_MARKER)).await.ok()?;
    let version = serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes))
        .ok()
        .and_then(|v| v.get("version").and_then(Value::as_str).map(str::to_string))
        .filter(|v| !v.is_empty());
    Some(version.unwrap_or_else(|| "drive".to_string()))
}

/// `fs.cp(from, to, { recursive: true, force: true })`: folders are walked, files put in the place of the ones
/// already there (a read-only one too), links made again without being followed.
///
/// As Node's, it refuses to copy a folder onto something that is not one, a junction included: an emulator folder's
/// junctions lead into the user's Emulation folder, which a downloaded build must not write into.
fn copy_over(from: PathBuf, to: PathBuf) -> BoxFuture<'static, io::Result<()>> {
    async move {
        let st = tokio::fs::symlink_metadata(&from).await?;
        let there = match tokio::fs::symlink_metadata(&to).await {
            Ok(there) => Some(there),
            Err(err) if is_missing(&err) => None,
            Err(err) => return Err(err),
        };
        if let Some(there) = &there {
            let (from, to) = (from.display(), to.display());
            if st.is_dir() && !there.is_dir() {
                return Err(io::Error::other(format!(
                    "Cannot overwrite non-directory with directory: cp returned EISDIR (cannot overwrite \
                     non-directory {to} with directory {from}) {to}"
                )));
            }
            if !st.is_dir() && there.is_dir() {
                return Err(io::Error::other(format!(
                    "Cannot overwrite directory with non-directory: cp returned ENOTDIR (cannot overwrite \
                     directory {to} with non-directory {from}) {to}"
                )));
            }
        }
        if st.is_dir() {
            tokio::fs::create_dir_all(&to).await?;
            let mut entries = tokio::fs::read_dir(&from).await?;
            let mut names = Vec::new();
            while let Some(entry) = entries.next_entry().await? {
                names.push(entry.file_name());
            }
            for name in names {
                copy_over(from.join(&name), to.join(&name)).await?;
            }
            return Ok(());
        }
        // Removed first, as Node does: a read-only file cannot be written over, and a link would be written through.
        if there.is_some() {
            rm(&to, RM_FORCE).await?;
        }
        if st.file_type().is_symlink() {
            let target = tokio::fs::read_link(&from).await?;
            #[cfg(unix)]
            tokio::fs::symlink(&target, &to).await?;
            #[cfg(windows)]
            {
                if tokio::fs::metadata(&from).await.is_ok_and(|m| m.is_dir()) {
                    tokio::fs::symlink_dir(&target, &to).await?;
                } else {
                    tokio::fs::symlink_file(&target, &to).await?;
                }
            }
            #[cfg(not(any(unix, windows)))]
            let _ = target;
            return Ok(());
        }
        tokio::fs::copy(&from, &to).await?;
        Ok(())
    }
    .boxed()
}

// --- signals, chains and timers ------------------------------------------------------------------------------------

/// One attempt at getting 7zr.exe, shared by the emulators that wait for it.
type SevenZipAttempt = Shared<BoxFuture<'static, Result<PathBuf, Arc<anyhow::Error>>>>;

/// A promise others wait for: resolved when its sender is dropped (or sent to).
type Signal = Shared<BoxFuture<'static, ()>>;

fn signal() -> (oneshot::Sender<()>, Signal) {
    let (tx, rx) = oneshot::channel::<()>();
    (tx, rx.map(|_| ()).boxed().shared())
}

/// A promise chain (`chain = chain.then(step)`): each link waits for the one before it and settles when its sender
/// is dropped, whatever the step did.
#[derive(Default)]
struct Chain {
    tail: Mutex<Option<Signal>>,
}

impl Chain {
    /// `await chain`: resolves once the step that is last now has settled.
    fn tail(&self) -> BoxFuture<'static, ()> {
        match self.tail.lock().clone() {
            Some(tail) => tail.boxed(),
            None => futures::future::ready(()).boxed(),
        }
    }

    /// Adds a step: wait for the first value, run the step, then drop the second.
    fn link(&self) -> (BoxFuture<'static, ()>, oneshot::Sender<()>) {
        let (done, mine) = signal();
        let before = self.tail.lock().replace(mine);
        let before = match before {
            Some(before) => before.boxed(),
            None => futures::future::ready(()).boxed(),
        };
        (before, done)
    }
}

/// A `setTimeout` that can be cleared: the task fires only while its slot still holds it.
struct TimerSlot {
    id: u64,
    cancel: CancellationToken,
}

fn clear_timer(slot: &mut Option<TimerSlot>) {
    if let Some(timer) = slot.take() {
        timer.cancel.cancel();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Blocked {
    Disposed,
    Setup,
    Game,
    Launch,
}

impl Blocked {
    fn as_str(self) -> &'static str {
        match self {
            Blocked::Disposed => "disposed",
            Blocked::Setup => "setup",
            Blocked::Game => "game",
            Blocked::Launch => "launch",
        }
    }
}

/// An emulator of the current (or last) setup run that is not installed.
#[derive(Debug, Clone)]
struct ItemRun {
    state: EmulatorSetupItemState,
    error: Option<String>,
}

impl ItemRun {
    fn installing() -> Self {
        ItemRun {
            state: EmulatorSetupItemState::Installing,
            error: None,
        }
    }

    fn failed(error: impl Into<String>) -> Self {
        ItemRun {
            state: EmulatorSetupItemState::Failed,
            error: Some(error.into()),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct RunProgress {
    done: i64,
    total: i64,
    stage: Option<EmulatorSetupProgressStage>,
}

/// The service's variables (the TypeScript closure's `let`s).
struct State {
    disposed: bool,
    next_id: u64,
    /// The Ryujinx controller refreshes before_launch is running (cancelled on dispose).
    launch_refreshes: Vec<(u64, CancellationToken)>,
    /// Games launched before PCSX2 listed them: the next pre-warm scans them (with the library's).
    prewarm_roms: IndexSet<String>,
    prewarm_timer: Option<TimerSlot>,
    prewarm_running: bool,
    /// A pre-warm was asked for while a pass ran: another pass follows it.
    prewarm_rerun: bool,
    /// Stops the pre-warm's running scan (a launch).
    prewarm_abort: Option<(u64, CancellationToken)>,
    /// When the last emulator launch began (no pre-warm scan starts for PREWARM_QUIET_MS after it).
    last_launch_at: Option<i64>,
    /// The follow-up check that puts a stopped scan's settings back once no PCSX2 runs (cleared on dispose).
    restore_timer: Option<CancellationToken>,
    /// The manifest in memory; read at creation so managed_exe works before startup.
    manifest_root: Option<PathBuf>,
    manifest: SetupManifest,
    manifest_loaded: bool,
    progress: RunProgress,
    current: IndexSet<String>,
    bytes: IndexMap<String, (u64, u64)>,
    /// Files of the Drive folders being downloaded (their sizes are not known up front), per emulator id.
    drive_files: IndexMap<String, (i64, i64)>,
    last_emit: i64,
    emit_timer: Option<TimerSlot>,
    item_state: HashMap<String, ItemRun>,
    notices: Vec<String>,
    /// Ids requested while a run was going on (processed after it).
    pending: IndexSet<String>,
    draining: Option<Signal>,
    /// Setup runs and reconfigures queued or running: no pre-warm scan runs meanwhile.
    exclusive_busy: usize,
    /// A pre-warm pass was held back by them: it runs once they are done.
    prewarm_after_exclusive: bool,
    /// Set when a run synced the BIOS files (startup then does not sync them twice).
    bios_synced: bool,
    /// Emulator id -> when PlayOut last began launching it (before_launch): Update all emulators leaves it alone a
    /// while.
    launched_at: HashMap<String, i64>,
    /// Update all emulators' file swaps going on: PlayOut closing waits for them (dispose).
    overlaying: Vec<(u64, Signal)>,
    /// What the last Update all emulators did (status().last_update).
    last_update: Option<EmulatorUpdateReport>,
    /// The Update all emulators run going on (a second press joins it).
    updating: Option<Shared<BoxFuture<'static, EmulatorSetupStatus>>>,
    /// Configure runs in progress, by emulator id: a launch of that emulator waits for its run (before_launch).
    configuring: HashMap<String, (u64, Signal)>,
    /// A reconfigure about to update an emulator's changed configurator: its launches wait for that too.
    gates: HashMap<String, (u64, Signal)>,
    last_data_dir: PathBuf,
    debounce_timer: Option<TimerSlot>,
    unsubscribe: Option<Unsubscribe>,
    /// managed_exe's fallback hits (exes found on disk without a manifest entry).
    found_exe: HashMap<String, PathBuf>,
}

impl State {
    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
}

/// The emulators the service sets up.
enum Catalog {
    Default,
    Custom(Vec<EmulatorSpec>),
}

impl Catalog {
    fn specs(&self) -> &[EmulatorSpec] {
        match self {
            Catalog::Default => EMULATOR_CATALOG.as_slice(),
            Catalog::Custom(specs) => specs,
        }
    }
}

fn exe_of(root: &Path, spec: &EmulatorSpec) -> PathBuf {
    root.join(&spec.folder).join(&spec.exe)
}

fn emit_slot(st: &mut State) -> &mut Option<TimerSlot> {
    &mut st.emit_timer
}

fn prewarm_slot(st: &mut State) -> &mut Option<TimerSlot> {
    &mut st.prewarm_timer
}

fn debounce_slot(st: &mut State) -> &mut Option<TimerSlot> {
    &mut st.debounce_timer
}

fn snapshot(st: &State) -> EmulatorSetupProgress {
    if st.progress.total == 0 {
        return EmulatorSetupProgress {
            done: 0,
            total: 0,
            ..Default::default()
        };
    }
    let (mut bytes_done, mut bytes_total) = (0u64, 0u64);
    for (done, total) in st.bytes.values() {
        bytes_done += done;
        bytes_total += (*total).max(*done);
    }
    let (mut files_done, mut files_total) = (0i64, 0i64);
    for (done, total) in st.drive_files.values() {
        files_done += done;
        files_total += total;
    }
    let has_bytes = !st.bytes.is_empty();
    let has_files = !st.drive_files.is_empty();
    EmulatorSetupProgress {
        done: st.progress.done,
        total: st.progress.total,
        stage: st.progress.stage,
        current: Some(st.current.iter().cloned().collect()),
        bytes_done: has_bytes.then_some(bytes_done as i64),
        bytes_total: has_bytes.then_some(bytes_total as i64),
        files_done: has_files.then_some(files_done),
        files_total: has_files.then_some(files_total),
    }
}

struct Inner {
    settings: Arc<dyn EmulatorSetupSettings>,
    user_data: PathBuf,
    emit_fn: Arc<dyn Fn(EmulatorSetupProgress) + Send + Sync>,
    log: Logger,
    on_installed: Option<Arc<dyn Fn() + Send + Sync>>,
    on_ps3_games_moved: Option<Arc<dyn Fn() + Send + Sync>>,
    catalog: Catalog,
    /// id -> its place in the catalog.
    spec_index: HashMap<String, usize>,
    m: EmulatorSetupModules,
    fetch: Option<Fetch>,
    run: Runner,
    elevated: RunElevatedFn,
    read_registry: ReadRegistryFn,
    concurrency: usize,
    debounce_ms: u64,
    progress_interval_ms: i64,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    presets: IndexMap<String, PresetFn>,
    presets_version: u32,
    version_of: Arc<dyn Fn(&str) -> u32 + Send + Sync>,
    start_hidden: StartHidden,
    refresh_ryujinx: RefreshRyujinxFn,
    before_launch_timeout_ms: u64,
    sleep: Option<SleepFn>,
    is_game_running: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pcsx2_roms: Option<Arc<dyn Fn() -> Vec<String> + Send + Sync>>,
    is_pid_alive: Arc<dyn Fn(u32) -> bool + Send + Sync>,
    prewarm_delay_ms: u64,
    prewarm_scan_timeout_ms: Option<u64>,
    restore_check_ms: Option<u64>,
    /// Cancels lookups and downloads (dispose).
    controller: CancellationToken,
    program_files: Vec<PathBuf>,
    preferred_root: PathBuf,
    fallback_root: PathBuf,
    /// The root once resolved (managed_exe's fallback looks there; before that, at every usable candidate).
    root: tokio::sync::OnceCell<PathBuf>,
    /// Manifest writes are serialized.
    manifest_write: tokio::sync::Mutex<()>,
    manifest_load: tokio::sync::Mutex<()>,
    /// One thing at a time: a setup run, or a reconfigure after the data folder changed.
    exclusive_chain: Chain,
    /// PCSX2 game list steps run one at a time: a launch's step waits for a background scan to close PCSX2 and put
    /// its settings back (the launch stops that scan first).
    pcsx2_step: Chain,
    /// The runtime the service was made in, for timers started from outside it.
    runtime: Option<tokio::runtime::Handle>,
    state: Mutex<State>,
}

/// `exclusive`'s `finally`: one fewer queued, and a pre-warm pass held back runs once none is left.
struct ExclusiveGuard {
    inner: Arc<Inner>,
    _done: oneshot::Sender<()>,
}

impl Drop for ExclusiveGuard {
    fn drop(&mut self) {
        let rerun = {
            let mut st = self.inner.st();
            st.exclusive_busy = st.exclusive_busy.saturating_sub(1);
            if st.exclusive_busy == 0 && st.prewarm_after_exclusive {
                st.prewarm_after_exclusive = false;
                true
            } else {
                false
            }
        };
        if rerun {
            self.inner.schedule_prewarm(None);
        }
    }
}

impl Inner {
    fn st(&self) -> MutexGuard<'_, State> {
        self.state.lock()
    }

    fn disposed(&self) -> bool {
        self.st().disposed
    }

    fn specs(&self) -> &[EmulatorSpec] {
        self.catalog.specs()
    }

    fn spec(&self, id: &str) -> Option<&EmulatorSpec> {
        self.spec_index.get(id).and_then(|at| self.specs().get(*at))
    }

    fn now(&self) -> i64 {
        (self.now)()
    }

    fn http(&self) -> HttpDeps {
        HttpDeps {
            fetch: self.fetch.clone(),
            signal: Some(self.controller.clone()),
            log: self.log.clone(),
            retry_delay_ms: None,
        }
    }

    fn configure_context(&self, emu_dir: PathBuf, data_dir: &Path) -> ConfigureContext {
        ConfigureContext {
            emu_dir,
            data_dir: data_dir.to_path_buf(),
            run: self.run.clone(),
            log: self.log.clone(),
        }
    }

    fn data_dir(&self) -> PathBuf {
        emulation_dir_of(&self.settings.get(), &self.user_data)
    }

    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let handle = tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.runtime.clone());
        if let Some(handle) = handle {
            handle.spawn(crate::main_process::log_panic(self.log.clone(), task));
        }
    }

    /// `slot = setTimeout(fire, ms)`, clearing what the slot held.
    fn set_timer(
        self: &Arc<Self>,
        ms: u64,
        slot: fn(&mut State) -> &mut Option<TimerSlot>,
        fire: fn(&Arc<Inner>),
    ) {
        let cancel = CancellationToken::new();
        let id = {
            let mut st = self.st();
            let id = st.id();
            let held = slot(&mut st);
            clear_timer(held);
            *held = Some(TimerSlot {
                id,
                cancel: cancel.clone(),
            });
            id
        };
        let weak: Weak<Inner> = Arc::downgrade(self);
        self.spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
            }
            let Some(inner) = weak.upgrade() else {
                return;
            };
            {
                let mut st = inner.st();
                let held = slot(&mut st);
                if held.as_ref().map(|timer| timer.id) != Some(id) {
                    return;
                }
                *held = None;
            }
            fire(&inner);
        });
    }

    // --- root and manifest ---------------------------------------------------------------------------------------

    /// Emulator paths the user set by hand inside the old folder (Browse, RetroArch cores) follow the move.
    fn rebase_settings_paths(&self, from: &Path, to: &Path) {
        let emulators = self.settings.get().emulators;
        let mut next_overrides: IndexMap<String, String> = IndexMap::new();
        let mut changed = false;
        for (id, path) in &emulators.overrides {
            let rebased = rebase_path(path, from, to).filter(|moved| moved.exists());
            changed |= rebased.is_some();
            next_overrides.insert(
                id.clone(),
                rebased.map(text).unwrap_or_else(|| path.clone()),
            );
        }
        let next_cores = emulators
            .cores_dir
            .as_deref()
            .filter(|dir| !dir.is_empty())
            .and_then(|dir| rebase_path(dir, from, to))
            .filter(|moved| moved.exists());
        if changed || next_cores.is_some() {
            self.settings.update(SettingsPatch {
                emulators: Some(EmulatorsSettingsPatch {
                    overrides: Some(next_overrides),
                    cores_dir: next_cores.map(|dir| Some(text(dir))),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
    }

    /// The candidates a root may be: never one under Program Files (ScummVM turns portable mode off there, and a
    /// run without elevation cannot write it).
    fn usable_candidates(&self) -> Vec<PathBuf> {
        if is_under(&self.preferred_root, &self.program_files) {
            vec![self.fallback_root.clone()]
        } else {
            vec![self.preferred_root.clone(), self.fallback_root.clone()]
        }
    }

    /// True when `root`'s manifest records an emulator whose exe is still at <root>\<folder>\<exe>.
    async fn has_installed_manifest(&self, root: &Path) -> bool {
        let Ok(bytes) = tokio::fs::read(manifest_path(root)).await else {
            return false;
        };
        let found = parse_manifest(&String::from_utf8_lossy(&bytes));
        for id in found.installed.keys() {
            if let Some(spec) = self.spec(id) {
                if is_file(exe_of(root, spec)).await {
                    return true;
                }
            }
        }
        false
    }

    async fn resolve_root(&self) -> PathBuf {
        self.root
            .get_or_init(|| async {
                let candidates = self.usable_candidates();
                if candidates[0] != self.preferred_root {
                    self.log.info(format!(
                        "emulators root {} is under Program Files, using {}",
                        self.preferred_root.display(),
                        self.fallback_root.display()
                    ));
                }
                // An existing install wins, even where it can no longer be written (the notices then report what
                // failed).
                for candidate in &candidates {
                    if self.has_installed_manifest(candidate).await {
                        return candidate.clone();
                    }
                }
                let first = &candidates[0];
                if *first != self.fallback_root {
                    if writable(first).await {
                        return first.clone();
                    }
                    self.log.info(format!(
                        "emulators root {} is not writable, using {}",
                        first.display(),
                        self.fallback_root.display()
                    ));
                }
                let _ = tokio::fs::create_dir_all(&self.fallback_root).await;
                self.fallback_root.clone()
            })
            .await
            .clone()
    }

    /// Emulators recorded at a path that is gone while the root holds them (the Emulators folder moved with PlayOut,
    /// or by hand): the record points at the root's copy (Dolphin and Model 2 are found by nothing else). True when
    /// changed.
    fn heal_moved_exes(&self, manifest: &mut SetupManifest, root: Option<&Path>) -> bool {
        let Some(root) = root else {
            return false;
        };
        let mut changed = false;
        for (id, entry) in manifest.installed.iter_mut() {
            let Some(spec) = self.spec(id) else {
                continue;
            };
            if entry.exe.is_empty() || Path::new(&entry.exe).exists() {
                continue;
            }
            let here = exe_of(root, spec);
            if !here.exists() {
                continue;
            }
            self.log.info(format!(
                "emulator {id}: {} is gone; it is {} now",
                entry.exe,
                here.display()
            ));
            entry.exe = text(here);
            changed = true;
        }
        changed
    }

    async fn load_manifest(&self) {
        let _one = self.manifest_load.lock().await;
        if self.st().manifest_loaded {
            return;
        }
        let root = self.resolve_root().await;
        let loaded = match tokio::fs::read(manifest_path(&root)).await {
            Ok(bytes) => parse_manifest(&String::from_utf8_lossy(&bytes)),
            Err(_) => empty_manifest(),
        };
        let healed = {
            let mut st = self.st();
            if !loaded.installed.is_empty() || st.manifest.installed.is_empty() {
                st.manifest = loaded;
            } else if st.manifest_root.as_deref() != Some(root.as_path()) {
                // The manifest found at creation belongs to another root: keep its entries (their exes still work),
                // but this root's setup is not done.
                st.manifest.completed = false;
                st.manifest.configured_for = None;
            }
            st.manifest_root = Some(root.clone());
            st.manifest_loaded = true;
            let st = &mut *st;
            self.heal_moved_exes(&mut st.manifest, Some(&root))
        };
        if healed {
            self.save_manifest().await;
        }
    }

    /// Write the in-memory manifest (serialized; written to a temp file and renamed). A failure is logged.
    async fn save_manifest(&self) {
        let _serial = self.manifest_write.lock().await;
        let written: anyhow::Result<()> = async {
            let root = self.resolve_root().await;
            let file = manifest_path(&root);
            tokio::fs::create_dir_all(playout_dir(&root)).await?;
            let tmp = with_suffix(&file, ".tmp");
            let json = serde_json::to_string_pretty(&self.st().manifest)?;
            tokio::fs::write(&tmp, json).await?;
            rename_retry(&tmp, &file, RenameRetryOptions::default()).await?;
            Ok(())
        }
        .await;
        if let Err(err) = written {
            self.log.warn(format!(
                "emulator manifest could not be saved: {}",
                message(&err)
            ));
        }
    }

    /// Record every catalog emulator whose exe is at <root>\<folder>\<exe> but missing from the manifest (PlayOut
    /// quit between moving it into place and saving the manifest, or the manifest was lost), point it at `dir` and
    /// save. Returns the adopted ids and how many could not be configured.
    async fn adopt_orphans(&self, root: &Path, dir: &Path) -> (Vec<String>, usize) {
        let mut adopted: Vec<String> = Vec::new();
        let mut failures = 0usize;
        let had_installed = !self.st().manifest.installed.is_empty();
        for spec in self.specs() {
            if self.st().manifest.installed.contains_key(&spec.id) {
                continue;
            }
            let exe = exe_of(root, spec);
            if !is_file(&exe).await {
                continue;
            }
            let drive = read_drive_marker(&root.join(&spec.folder)).await;
            let entry = installed_emulator(
                drive.as_deref().unwrap_or("unknown"),
                &exe,
                &iso(self.now()),
                drive.is_some(),
            );
            self.st().manifest.installed.insert(spec.id.clone(), entry);
            adopted.push(spec.id.clone());
            let ctx = self.configure_context(root.join(&spec.folder), dir);
            if let Err(err) = self.configure_one(&spec.id, &ctx).await {
                failures += 1;
                self.log.warn(format!(
                    "{} folders could not be set: {}",
                    spec.name,
                    message(&err)
                ));
            }
        }
        if !adopted.is_empty() {
            self.log.info(format!(
                "adopted emulators missing from the manifest: {}",
                adopted.join(", ")
            ));
            {
                // Same rule as a setup run: record `dir` only when the earlier entries point there too.
                let mut st = self.st();
                if failures > 0 {
                    st.manifest.configured_for = None;
                } else if !had_installed {
                    st.manifest.configured_for = Some(text(dir));
                }
            }
            self.save_manifest().await;
        }
        (adopted, failures)
    }

    // --- progress --------------------------------------------------------------------------------------------------

    fn emit_now(self: &Arc<Self>) {
        let progress = {
            let mut st = self.st();
            clear_timer(&mut st.emit_timer);
            st.last_emit = self.now();
            snapshot(&st)
        };
        // PORT-NOTE: TypeScript caught an `emit` that threw and logged it; this one cannot fail.
        (self.emit_fn)(progress);
    }

    /// Emit at once for stage changes (force), else at most every progress_interval_ms (a trailing emit is kept).
    fn emit(self: &Arc<Self>, force: bool) {
        let now = self.now();
        let wait = {
            let st = self.st();
            if force || now - st.last_emit >= self.progress_interval_ms {
                None
            } else if st.emit_timer.is_some() {
                return;
            } else {
                Some((self.progress_interval_ms - (now - st.last_emit)).max(0) as u64)
            }
        };
        match wait {
            None => self.emit_now(),
            Some(ms) => self.set_timer(ms, emit_slot, Inner::emit_now),
        }
    }

    // --- run state -------------------------------------------------------------------------------------------------

    /// One at a time. A pre-warm scan (it writes PCSX2.ini and runs a hidden PCSX2) is stopped first and its step
    /// waited for (closed, settings put back), and none starts until the task is done.
    ///
    /// The task is queued when this is called; it runs when the returned future is polled.
    fn exclusive<T, F, Fut>(self: &Arc<Self>, task: F) -> impl Future<Output = T> + Send + 'static
    where
        F: FnOnce(Arc<Inner>) -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let abort = {
            let mut st = self.st();
            st.exclusive_busy += 1;
            st.prewarm_abort.as_ref().map(|(_, abort)| abort.clone())
        };
        if let Some(abort) = abort {
            abort.cancel();
        }
        let (before, done) = self.exclusive_chain.link();
        let guard = ExclusiveGuard {
            inner: self.clone(),
            _done: done,
        };
        let inner = self.clone();
        async move {
            let _guard = guard;
            before.await;
            inner.pcsx2_step.tail().await;
            task(inner.clone()).await
        }
    }

    /// `void exclusive(() => reconfigure(force, skipBiosUnlessChanged)).catch(...)`.
    fn spawn_reconfigure(self: &Arc<Self>, force: bool, skip_bios_unless_changed: bool) {
        let run = self.exclusive(move |inner| async move {
            inner.reconfigure(force, skip_bios_unless_changed).await
        });
        let log = self.log.clone();
        self.spawn(async move {
            if let Err(err) = crate::main_process::caught(run).await {
                log.error(format!(
                    "emulators could not be pointed at the new Emulation folder: {}",
                    message(&err)
                ));
            }
        });
    }

    fn add_notice(&self, notice: String) {
        let mut st = self.st();
        if !st.notices.contains(&notice) {
            st.notices.push(notice);
        }
    }

    async fn sync_bios_now(self: &Arc<Self>, root: &Path, dir: &Path) -> anyhow::Result<()> {
        self.st().bios_synced = true;
        let (inner, at) = (self.clone(), root.to_path_buf());
        let found = self
            .m
            .sync_bios(&BiosContext {
                emu_dir_of: Arc::new(move |id: &str| {
                    let spec = inner.spec(id)?;
                    let recorded = inner.st().manifest.installed.contains_key(id);
                    (recorded || exe_of(&at, spec).exists()).then(|| at.join(&spec.folder))
                }),
                data_dir: dir.to_path_buf(),
                run: self.run.clone(),
                log: self.log.clone(),
            })
            .await?;
        for notice in found {
            self.add_notice(notice);
        }
        Ok(())
    }

    // --- fullscreen and controller presets ---------------------------------------------------------------------

    /// Waits until no process with this image name runs (checked every 500 ms), or, given `pid`, until that process
    /// is gone (probed without a process list). True once it is gone, or when the process list cannot be read; false
    /// after `ms`.
    async fn wait_until_closed(&self, image: &str, ms: i64, pid: Option<u32>) -> bool {
        // Bounded by the clock too: each process list read takes its own time.
        let until = self.now() + ms;
        let mut waited: i64 = 0;
        loop {
            // The ended game's own process when the launcher knows it (no process list); else any process of that
            // name.
            let gone = match pid {
                Some(pid) => !(self.is_pid_alive)(pid),
                None => !self
                    .running_images()
                    .await
                    .is_some_and(|images| images.contains(image)),
            };
            if gone {
                return true;
            }
            if waited >= ms || self.now() >= until || self.disposed() {
                return false;
            }
            match &self.sleep {
                Some(sleep) => sleep(500).await,
                None => tokio::time::sleep(Duration::from_millis(500)).await,
            }
            waited += 500;
        }
    }

    /// The lower-case image names of the running processes (tasklist), or `None` when the list could not be read.
    /// Read again for each emulator, right before and after its presets, so one started meanwhile is noticed.
    async fn running_images(&self) -> Option<HashSet<String>> {
        let args = ["/FO", "CSV", "/NH"].map(str::to_string);
        let result = (self.run)(
            "tasklist",
            &args,
            Some(RunnerOptions {
                cwd: None,
                timeout_ms: Some(15_000),
            }),
        )
        .await
        .ok()?;
        if result.code != Some(0) {
            return None;
        }
        let mut names = HashSet::new();
        for line in output_lines(&result.stdout) {
            if let Some(found) = TASKLIST_IMAGE.captures(line) {
                names.insert(found[1].to_lowercase());
            }
        }
        Some(names)
    }

    /// Whether a process with this (lower-case) image name runs; false when the process list cannot be read.
    async fn image_running(&self, image: &str) -> bool {
        self.running_images()
            .await
            .is_some_and(|images| images.contains(image))
    }

    /// Apply the fullscreen and controller presets to one installed emulator when the manifest does not record the
    /// current PRESETS_VERSION for it. Skipped while a process with the emulator's exe name runs (checked right
    /// before and again right after): the emulator would overwrite the files on exit. A failure becomes a notice.
    /// Either way the version is not recorded, so the presets run again at PlayOut's next start (startup's
    /// reconfigure; a game launch never applies them) or the next setup run; they are idempotent. A
    /// PresetDeferredError is retried the same way, without a notice. A PCSX2 whose presets were recorded gets a
    /// pre-warm pass (its game list).
    async fn apply_presets_to(self: &Arc<Self>, root: &Path, dir: &Path, spec: &EmulatorSpec) {
        let Some(preset) = self.presets.get(&spec.id).cloned() else {
            return;
        };
        let recorded = {
            let st = self.st();
            // A preconfigured install from a Drive folder keeps its own settings, now and after any later presets
            // version.
            if st
                .manifest
                .installed
                .get(&spec.id)
                .is_some_and(is_drive_install)
            {
                return;
            }
            st.manifest.presets.get(&spec.id).copied()
        };
        if recorded.is_some_and(|version| version >= i64::from(self.presets_version)) {
            return;
        }
        let exe_name = base_lower(&spec.exe);
        let images = self.running_images().await;
        if images.as_ref().is_some_and(|i| i.contains(&exe_name)) {
            self.log.info(format!(
                "{} is running: fullscreen and controller presets wait for PlayOut's next start",
                spec.name
            ));
            return;
        }
        if images.is_none() {
            self.log.warn(format!(
                "process list unavailable; applying {} presets anyway",
                spec.name
            ));
        }
        let ctx = PresetContext {
            emu_dir: root.join(&spec.folder),
            data_dir: dir.to_path_buf(),
            run: self.run.clone(),
            log: self.log.clone(),
            // 0 = a deferred run already applied the first-time settings (fullscreen): a retry must not apply them
            // again.
            first_time: recorded.is_none(),
            previous_version: recorded.and_then(|version| u32::try_from(version).ok()),
            start_hidden: self.start_hidden.clone(),
        };
        match preset(&ctx).await {
            Ok(()) => {
                if self.image_running(&exe_name).await {
                    self.log.info(format!(
                        "{} was started while its presets ran: they are applied again at PlayOut's next start",
                        spec.name
                    ));
                    return;
                }
                self.st()
                    .manifest
                    .presets
                    .insert(spec.id.clone(), i64::from(self.presets_version));
                self.save_manifest().await;
                self.log.info(format!(
                    "{} fullscreen and controller presets applied (version {})",
                    spec.name, self.presets_version
                ));
                if spec.id == "PCSX2" {
                    self.schedule_prewarm(None);
                }
            }
            Err(err) => {
                if let Some(deferred) = err.downcast_ref::<PresetDeferredError>() {
                    self.log.info(format!(
                        "{} fullscreen and controller presets deferred: {}",
                        spec.name, deferred.message
                    ));
                    // Retried at the next start (0 < any version), but no longer as the first time.
                    if recorded.is_none() {
                        self.st().manifest.presets.insert(spec.id.clone(), 0);
                        self.save_manifest().await;
                    }
                    return;
                }
                self.log.warn(format!(
                    "{} fullscreen and controller presets failed: {}",
                    spec.name,
                    message(&err)
                ));
                self.add_notice(t_main(
                    "mainEmulatorSetup.presetsFailed",
                    Some(
                        &translate_vars! { "name" => spec.name.clone(), "error" => message(&err) },
                    ),
                ));
            }
        }
    }

    /// Apply the presets to every installed emulator that has not got the current version yet.
    async fn apply_pending_presets(self: &Arc<Self>, root: &Path, dir: &Path) {
        // A PCSX2 game list scan cut short by a crash or a forced quit: its settings go back while PCSX2 is closed.
        let pcsx2 = self.installed_exe("PCSX2");
        if let Some(pcsx2) = pcsx2 {
            if !self.image_running(&base_lower(&pcsx2)).await {
                if let Err(err) = restore_after_scan(dir_name(&pcsx2), &self.log).await {
                    self.log.warn(format!(
                        "PCSX2 settings could not be put back: {}",
                        message(&err)
                    ));
                }
            }
        }
        for spec in self.specs() {
            if self.disposed() {
                return;
            }
            let recorded = self.st().manifest.installed.contains_key(&spec.id);
            if !recorded || !is_file(exe_of(root, spec)).await {
                continue;
            }
            self.apply_presets_to(root, dir, spec).await;
        }
    }

    /// `manifest.installed[id]?.exe`, when it names one.
    fn installed_exe(&self, id: &str) -> Option<PathBuf> {
        self.st()
            .manifest
            .installed
            .get(id)
            .map(|entry| entry.exe.clone())
            .filter(|exe| !exe.is_empty())
            .map(PathBuf::from)
    }

    // --- PCSX2 game list pre-warm ----------------------------------------------------------------------------------

    /// Whether a PCSX2 process (the installed exe's name) runs; false when the process list cannot be read.
    async fn pcsx2_running(&self, exe: &Path) -> bool {
        self.image_running(&base_lower(exe)).await
    }

    /// `() => pcsx2Running(exe)` as the game list steps take it.
    fn pcsx2_running_fn(self: &Arc<Self>, exe: &Path) -> IsRunning {
        let (inner, exe) = (self.clone(), exe.to_path_buf());
        Arc::new(move || {
            let (inner, exe) = (inner.clone(), exe.clone());
            async move { inner.pcsx2_running(&exe).await }.boxed()
        })
    }

    /// Whether a PCSX2 process other than `except_pid` (the hidden scan's) runs: a process list of that image only
    /// (the background scan asks every couple of seconds). False when it cannot be read.
    async fn other_pcsx2_running(&self, exe: &Path, except_pid: Option<u32>) -> bool {
        let image = base_lower(exe);
        let mut args: Vec<String> = ["/FO", "CSV", "/NH", "/FI"].map(str::to_string).to_vec();
        args.push(format!("IMAGENAME eq {}", base_name(exe)));
        if let Some(pid) = except_pid {
            args.push("/FI".to_string());
            args.push(format!("PID ne {pid}"));
        }
        let result = (self.run)(
            "tasklist",
            &args,
            Some(RunnerOptions {
                cwd: None,
                timeout_ms: Some(15_000),
            }),
        )
        .await;
        let Ok(result) = result else {
            return false;
        };
        if result.code != Some(0) {
            return false;
        }
        // Bound to a name so the iterator, which borrows `result`, is dropped before it.
        let running = output_lines(&result.stdout).any(|line| {
            TASKLIST_IMAGE_PID.captures(line).is_some_and(|found| {
                // `Number(m[2]) !== exceptPid`: without a pid to leave out, every process of that image counts.
                found[1].to_lowercase() == image
                    && (except_pid.is_none() || found[2].parse::<u32>().ok() != except_pid)
            })
        });
        running
    }

    /// Why a pre-warm scan must not run now (`None`: it may).
    fn prewarm_blocked(&self) -> Option<Blocked> {
        let last_launch_at = {
            let st = self.st();
            if st.disposed {
                return Some(Blocked::Disposed);
            }
            if st.exclusive_busy > 0 {
                return Some(Blocked::Setup);
            }
            st.last_launch_at
        };
        if self
            .is_game_running
            .as_ref()
            .is_some_and(|running| running())
        {
            return Some(Blocked::Game);
        }
        if last_launch_at.is_some_and(|at| self.now() - at < PREWARM_QUIET_MS) {
            return Some(Blocked::Launch);
        }
        None
    }

    /// A pass held back: tried again once a launch's quiet time is over, or once setup is done. A game: its
    /// session's end asks again.
    fn hold_back(self: &Arc<Self>, blocked: Option<Blocked>) {
        match blocked {
            Some(Blocked::Launch) => {
                let since = self
                    .st()
                    .last_launch_at
                    .map_or(i64::MAX, |at| self.now() - at);
                self.schedule_prewarm(Some((PREWARM_QUIET_MS.saturating_sub(since)).max(0) as u64));
            }
            Some(Blocked::Setup) => self.st().prewarm_after_exclusive = true,
            _ => {}
        }
    }

    fn stop_restore_check(&self) {
        if let Some(timer) = self.st().restore_timer.take() {
            timer.cancel();
        }
    }

    /// A background scan another PCSX2 stopped left its settings to put back (its marker): checked every
    /// RESTORE_CHECK_MS; put back as soon as no PCSX2 runs (or the marker is gone), then the check stops.
    fn schedule_restore_check(self: &Arc<Self>, exe: &Path) {
        let cancel = CancellationToken::new();
        {
            let mut st = self.st();
            if st.disposed || st.restore_timer.is_some() {
                return;
            }
            st.restore_timer = Some(cancel.clone());
        }
        let exe = exe.to_path_buf();
        let emu_dir = dir_name(&exe);
        let every = Duration::from_millis(self.restore_check_ms.unwrap_or(RESTORE_CHECK_MS).max(1));
        let weak: Weak<Inner> = Arc::downgrade(self);
        self.spawn(async move {
            let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
            // A check still running when the next one is due: that one is left out.
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = ticks.tick() => {}
                }
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if inner.disposed() {
                    continue;
                }
                let (before, done) = inner.pcsx2_step.link();
                before.await;
                let check = crate::main_process::caught(async {
                    if inner.disposed() {
                        return Ok(());
                    }
                    if pcsx2_restore_pending(&emu_dir).await {
                        if inner.pcsx2_running(&exe).await {
                            return Ok(());
                        }
                        restore_after_scan(&emu_dir, &inner.log).await?;
                    }
                    inner.stop_restore_check();
                    Ok(())
                });
                if let Err(err) = check.await {
                    inner.log.warn(format!(
                        "PCSX2 settings could not be put back: {}",
                        message(&err)
                    ));
                }
                drop(done);
            }
        });
    }

    fn schedule_prewarm(self: &Arc<Self>, delay: Option<u64>) {
        if self.disposed() {
            return;
        }
        self.set_timer(
            delay.unwrap_or(self.prewarm_delay_ms),
            prewarm_slot,
            Inner::prewarm_timer_fired,
        );
    }

    fn prewarm_timer_fired(self: &Arc<Self>) {
        let inner = self.clone();
        self.spawn(async move { inner.run_prewarm().await });
    }

    /// One pass at a time; a request during a pass runs another one after it.
    async fn run_prewarm(self: &Arc<Self>) {
        {
            let mut st = self.st();
            if st.prewarm_running {
                st.prewarm_rerun = true;
                return;
            }
            st.prewarm_running = true;
        }
        let passed = crate::main_process::catch_panic_async(self.prewarm_pass()).await;
        if let Err(panic) = passed {
            self.log.warn(format!(
                "PCSX2 pre-warm failed: {}",
                playout_shared::panics::panic_text(&*panic)
            ));
        }
        let rerun = {
            let mut st = self.st();
            st.prewarm_running = false;
            std::mem::take(&mut st.prewarm_rerun)
        };
        if rerun {
            self.schedule_prewarm(None);
        }
    }

    /// One pre-warm pass: first the settings of a scan left unfinished (put back while no PCSX2 runs); then the PS2
    /// games PCSX2 does not list yet, PREWARM_BATCH at a time. Each batch's read-only checks run outside pcsx2_step
    /// (a launch never waits for them; they stop between two games when asked); only the games that need a write or
    /// a scan go into the step, chained on pcsx2_step like a launch's, with one hidden scan. Stops (and keeps the
    /// launched games for the next pass) when a game, a launch, setup, another PCSX2 or quitting comes along.
    async fn prewarm_pass(self: &Arc<Self>) {
        let Some(installed) = self.installed_exe("PCSX2") else {
            return;
        };
        if !is_file(&installed).await {
            return;
        }
        let emu_dir = dir_name(&installed);
        if self.prewarm_blocked().is_none() && pcsx2_restore_pending(&emu_dir).await {
            let (before, done) = self.pcsx2_step.link();
            before.await;
            if !self.pcsx2_running(&installed).await {
                if let Err(err) = restore_after_scan(&emu_dir, &self.log).await {
                    self.log.warn(format!(
                        "PCSX2 settings could not be put back: {}",
                        message(&err)
                    ));
                }
            }
            drop(done);
        }
        let mut seen: HashSet<String> = HashSet::new();
        let mut roms: Vec<String> = Vec::new();
        let launched: Vec<String> = self.st().prewarm_roms.iter().cloned().collect();
        let library = self
            .pcsx2_roms
            .as_ref()
            .map(|roms| roms())
            .unwrap_or_default();
        for rom in launched.into_iter().chain(library) {
            let key = text(resolve(&rom)).to_lowercase();
            if seen.contains(&key) || !pcsx2_scannable(&rom) {
                continue;
            }
            seen.insert(key);
            roms.push(rom);
        }
        for batch in roms.chunks(PREWARM_BATCH) {
            if let Some(blocked) = self.prewarm_blocked() {
                self.hold_back(Some(blocked));
                return;
            }
            let abort = CancellationToken::new();
            let abort_id = {
                let mut st = self.st();
                let id = st.id();
                st.prewarm_abort = Some((id, abort.clone()));
                id
            };
            let should_stop: ShouldStop = {
                let (inner, abort) = (self.clone(), abort.clone());
                Arc::new(move || abort.is_cancelled() || inner.prewarm_blocked().is_some())
            };
            let mut result = GameListResult::Listed;
            let needing = pcsx2_games_needing_work(ReadDeps {
                emu_dir: emu_dir.clone(),
                exe: installed.clone(),
                log: self.log.clone(),
                should_stop: Some(should_stop.clone()),
                wall_now: None,
                stat: None,
                stat_timeout_ms: None,
                roms: batch.iter().map(PathBuf::from).collect(),
            })
            .await;
            match needing {
                GamesNeedingWork::Aborted => result = GameListResult::Aborted,
                GamesNeedingWork::Roms(needing) if !needing.is_empty() => {
                    let (before, done) = self.pcsx2_step.link();
                    before.await;
                    result = if should_stop() {
                        GameListResult::Aborted
                    } else {
                        let others: OthersRunning = {
                            let (inner, exe) = (self.clone(), installed.clone());
                            Arc::new(move |pid: Option<u32>| {
                                let (inner, exe) = (inner.clone(), exe.clone());
                                async move { inner.other_pcsx2_running(&exe, pid).await }.boxed()
                            })
                        };
                        list_pcsx2_games(ListPcsx2GamesOptions {
                            emu_dir: emu_dir.clone(),
                            exe: installed.clone(),
                            roms: needing,
                            log: self.log.clone(),
                            start_hidden: self.start_hidden.clone(),
                            is_running: self.pcsx2_running_fn(&installed),
                            scan: None,
                            should_stop: Some(should_stop.clone()),
                            others_running: Some(others),
                            timeout_ms: Some(
                                self.prewarm_scan_timeout_ms
                                    .unwrap_or(BACKGROUND_SCAN_TIMEOUT_MS),
                            ),
                            sleep: None,
                            now: None,
                            wall_now: None,
                            stat: None,
                            stat_timeout_ms: None,
                        })
                        .await
                    };
                    drop(done);
                }
                GamesNeedingWork::Roms(_) => {}
            }
            {
                let mut st = self.st();
                if st.prewarm_abort.as_ref().map(|(id, _)| *id) == Some(abort_id) {
                    st.prewarm_abort = None;
                }
            }
            if result == GameListResult::Aborted {
                // Another PCSX2 kept the scan's settings from going back: they go back once it is closed.
                if pcsx2_restore_pending(&emu_dir).await {
                    self.schedule_restore_check(&installed);
                }
                let why = self.prewarm_blocked();
                self.log.info(format!(
                    "PCSX2 pre-warm stopped{}",
                    why.map(|w| format!(" ({})", w.as_str()))
                        .unwrap_or_default()
                ));
                self.hold_back(why);
                return;
            }
            // The launched games of this batch are listed now, never will be, or come back at their next launch.
            {
                let mut st = self.st();
                for rom in batch {
                    st.prewarm_roms.shift_remove(rom);
                }
            }
        }
    }

    // --- setup runs ------------------------------------------------------------------------------------------------

    /// `() => Promise<string>` for one run: 7zr.exe, downloaded on first use. Emulators asking at the same time share
    /// one attempt and its failure; a failed attempt is tried again for the next one that asks.
    fn seven_zip_fn(self: &Arc<Self>, root: &Path) -> SevenZipFn {
        let slot: Arc<Mutex<Option<SevenZipAttempt>>> = Arc::default();
        let (inner, work_dir) = (self.clone(), playout_dir(root));
        Arc::new(move || {
            let mut held = slot.lock();
            let attempt = match held.clone() {
                Some(attempt) => attempt,
                None => {
                    let (inner, work_dir) = (inner.clone(), work_dir.clone());
                    let of_slot = Arc::downgrade(&slot);
                    let attempt: SevenZipAttempt = async move {
                        let found = inner.m.ensure_seven_zip(&work_dir, &inner.http()).await;
                        found.map_err(|err| {
                            if let Some(slot) = of_slot.upgrade() {
                                *slot.lock() = None;
                            }
                            Arc::new(err)
                        })
                    }
                    .boxed()
                    .shared();
                    *held = Some(attempt.clone());
                    attempt
                }
            };
            drop(held);
            async move { attempt.await.map_err(|err| anyhow!("{err}")) }.boxed()
        })
    }

    /// Download `downloads` (the bytes show in the progress) and unpack them into `staging`. The downloaded files
    /// are added to `files` as they arrive: the caller deletes them, and `staging`.
    async fn download_and_unpack(
        self: &Arc<Self>,
        root: &Path,
        spec: &EmulatorSpec,
        downloads: &[ResolvedDownload],
        staging: &Path,
        seven_zip: &SevenZipFn,
        files: &mut Vec<PathBuf>,
    ) -> anyhow::Result<()> {
        if downloads.is_empty() {
            return Err(anyhow!(t_main("mainEmulatorSetup.noDownload", None)));
        }
        let downloads_dir = playout_dir(root).join("downloads");
        tokio::fs::create_dir_all(&downloads_dir).await?;
        for (i, d) in downloads.iter().enumerate() {
            let key = format!("{}:{i}", spec.id);
            self.st()
                .bytes
                .insert(key.clone(), (0, d.size.unwrap_or(0)));
            self.emit(false);
            let inner = self.clone();
            let on_bytes: OnRuntimeBytes = Arc::new(move |done: u64, total: u64| {
                inner.st().bytes.insert(key.clone(), (done, total));
                inner.emit(false);
            });
            let file = self
                .m
                .download_file(d, &downloads_dir, &self.http(), Some(on_bytes))
                .await?;
            files.push(file);
        }
        if self.controller.is_cancelled() {
            return Err(anyhow!("cancelled"));
        }

        rm(staging, RM_RETRY).await?;
        let extract_deps = ExtractArchiveDeps {
            seven_zip: seven_zip.clone(),
            run: self.run.clone(),
            log: self.log.clone(),
            remove_timeout_ms: None,
        };
        if files.len() == 1 {
            self.m
                .extract_archive(&files[0], staging, &extract_deps, None)
                .await?;
        } else {
            // RetroArch: the frontend and its cores each have their own top folder ("RetroArch-Win64\"); each is
            // unpacked apart with only that one level removed (the cores archive keeps its "cores\"), then merged
            // into staging.
            tokio::fs::create_dir_all(staging).await?;
            for (i, file) in files.iter().enumerate() {
                let part = with_suffix(staging, &format!(".{i}"));
                rm(&part, RM_RETRY).await?;
                let merged: anyhow::Result<()> = async {
                    self.m
                        .extract_archive(
                            file,
                            &part,
                            &extract_deps,
                            Some(ExtractArchiveOptions {
                                flatten_levels: Some(1),
                            }),
                        )
                        .await?;
                    copy_over(part.clone(), staging.to_path_buf()).await?;
                    Ok(())
                }
                .await;
                let _ = rm(&part, RM_RETRY).await;
                merged?;
            }
        }

        // Checked before the move: a RetroArch without cores is not left behind looking installed.
        if spec.id == "RETROARCH" && !has_libretro_cores(&staging.join("cores")).await {
            return Err(anyhow!(t_main("mainEmulatorSetup.coresMissing", None)));
        }
        Ok(())
    }

    /// Download, unpack, move into place and set up one emulator.
    async fn install_one(
        self: &Arc<Self>,
        root: &Path,
        dir: &Path,
        spec: &EmulatorSpec,
        seven_zip: &SevenZipFn,
        configure_failed: &(dyn Fn(&EmulatorSpec, &anyhow::Error) + Send + Sync),
    ) -> anyhow::Result<()> {
        if let SourceSpec::DriveFolder { folder_id, skip } = &spec.source {
            let source = DriveFolderSource {
                folder_id: folder_id.clone(),
                skip: skip.clone(),
            };
            return self
                .install_from_drive(root, dir, spec, &source, configure_failed)
                .await;
        }
        let staging = root.join(format!(".{}.extracting", spec.folder));
        let mut files: Vec<PathBuf> = Vec::new();
        let installed = self
            .install_archive(
                root,
                dir,
                spec,
                seven_zip,
                configure_failed,
                &staging,
                &mut files,
            )
            .await;
        let _ = rm(&staging, RM_RETRY).await;
        for file in &files {
            let _ = rm(file, RM_FORCE).await;
        }
        installed
    }

    #[allow(clippy::too_many_arguments)]
    async fn install_archive(
        self: &Arc<Self>,
        root: &Path,
        dir: &Path,
        spec: &EmulatorSpec,
        seven_zip: &SevenZipFn,
        configure_failed: &(dyn Fn(&EmulatorSpec, &anyhow::Error) + Send + Sync),
        staging: &Path,
        files: &mut Vec<PathBuf>,
    ) -> anyhow::Result<()> {
        let target = root.join(&spec.folder);
        let downloads = self.m.resolve_source(&spec.source, &self.http()).await?;
        self.download_and_unpack(root, spec, &downloads, staging, seven_zip, files)
            .await?;

        if !path_exists(&target).await {
            // A brand-new folder has none of the emulator's settings: presets recorded for an earlier install of it
            // (a folder the user deleted) no longer apply.
            self.st().manifest.presets.retain(|id, _| *id != spec.id);
            rename_retry(staging, &target, RenameRetryOptions::default()).await?;
        } else {
            // An interrupted run left the folder without its exe: copy over it, keeping the other files.
            copy_over(staging.to_path_buf(), target.clone()).await?;
        }
        let exe = exe_of(root, spec);
        if !is_file(&exe).await {
            return Err(anyhow!(t_main(
                "mainEmulatorSetup.exeNotDownloaded",
                Some(&translate_vars! { "file" => spec.exe.clone() }),
            )));
        }

        let ctx = self.configure_context(target.clone(), dir);
        if let Err(err) = self.configure_one(&spec.id, &ctx).await {
            configure_failed(spec, &err);
        }
        let version = downloads[0].version.clone();
        let entry = installed_emulator(&version, &exe, &iso(self.now()), false);
        self.st().manifest.installed.insert(spec.id.clone(), entry);
        self.save_manifest().await;
        self.log.info(format!(
            "{} {version} installed in {}",
            spec.name,
            target.display()
        ));
        // Fullscreen and an XInput/SDL controller (never fails the install: a failure is a notice).
        self.apply_presets_to(root, dir, spec).await;
        Ok(())
    }

    /// Download a 'drive-folder' source (an unpacked, preconfigured emulator folder) file by file into
    /// <root>\.<folder>.drive, then move it into place and point it at the data folder like any other install. The
    /// staging folder is kept when the download fails: the next run downloads only the files still missing.
    /// PlayOut's presets are not applied (the folder's own settings win), and the manifest records the source so
    /// they never are.
    async fn install_from_drive(
        self: &Arc<Self>,
        root: &Path,
        dir: &Path,
        spec: &EmulatorSpec,
        source: &DriveFolderSource,
        configure_failed: &(dyn Fn(&EmulatorSpec, &anyhow::Error) + Send + Sync),
    ) -> anyhow::Result<()> {
        let staging = root.join(format!(".{}.drive", spec.folder));
        let target = root.join(&spec.folder);
        self.st().drive_files.insert(spec.id.clone(), (0, 0));
        self.emit(false);
        let (inner, id) = (self.clone(), spec.id.clone());
        let on_progress: OnDriveProgress = Arc::new(move |p: DriveFolderProgress| {
            inner
                .st()
                .drive_files
                .insert(id.clone(), (p.files_done as i64, p.files_total as i64));
            inner.emit(false);
        });
        let downloaded = self
            .m
            .download_drive_folder(source, &staging, &self.http(), Some(on_progress))
            .await;
        self.st().drive_files.shift_remove(&spec.id);
        downloaded?;
        if self.controller.is_cancelled() {
            return Err(anyhow!("cancelled"));
        }
        if !is_file(staging.join(&spec.exe)).await {
            return Err(anyhow!(t_main(
                "mainEmulatorSetup.exeNotInDrive",
                Some(&translate_vars! { "file" => spec.exe.clone() }),
            )));
        }
        let day = iso(self.now()).chars().take(10).collect::<String>();
        let version = format!("drive-{day}");
        tokio::fs::write(
            staging.join(DRIVE_MARKER),
            serde_json::to_string_pretty(
                &json!({ "folderId": source.folder_id, "version": version }),
            )?,
        )
        .await?;
        if !path_exists(&target).await {
            self.st().manifest.presets.retain(|id, _| *id != spec.id);
            rename_retry(&staging, &target, RenameRetryOptions::default()).await?;
        } else if path_exists(target.join(DRIVE_MARKER)).await {
            // An earlier Drive install that lost its exe (an interrupted run): the Drive copy goes over it again.
            copy_over(staging.clone(), target.clone()).await?;
            let _ = rm(&staging, RM_RETRY).await;
        } else {
            // A folder of the user's own RPCS3 without its exe (antivirus, a broken update): its settings must not
            // be overwritten by the Drive copy, so it is kept aside, whole, and the Drive copy takes its place.
            let aside = with_suffix(&target, &format!(".playout-old-{day}"));
            let mut keep = aside.clone();
            let mut n = 2;
            while path_exists(&keep).await {
                keep = with_suffix(&aside, &format!("-{n}"));
                n += 1;
            }
            rename_retry(&target, &keep, RenameRetryOptions::default()).await?;
            self.log.warn(format!(
                "{}: the existing {} had no {}; kept as {}",
                spec.name,
                target.display(),
                spec.exe,
                keep.display()
            ));
            self.st().manifest.presets.retain(|id, _| *id != spec.id);
            rename_retry(&staging, &target, RenameRetryOptions::default()).await?;
        }
        let exe = exe_of(root, spec);
        if !is_file(&exe).await {
            return Err(anyhow!(t_main(
                "mainEmulatorSetup.exeNotDownloaded",
                Some(&translate_vars! { "file" => spec.exe.clone() }),
            )));
        }

        let configured: anyhow::Result<()> = async {
            // The other PC's absolute folder paths in vfs.yml go back to the defaults; configure then points
            // dev_hdd0 and the games folder at the data folder as for every RPCS3.
            if spec.id == "RPCS3" {
                localize_rpcs3_vfs(&target, &self.log).await?;
            }
            let ctx = self.configure_context(target.clone(), dir);
            self.configure_one(&spec.id, &ctx).await
        }
        .await;
        if let Err(err) = configured {
            configure_failed(spec, &err);
        }
        let entry = installed_emulator(&version, &exe, &iso(self.now()), true);
        self.st().manifest.installed.insert(spec.id.clone(), entry);
        self.save_manifest().await;
        self.log.info(format!(
            "{} installed from Google Drive in {} (its own settings kept, no presets)",
            spec.name,
            target.display()
        ));
        Ok(())
    }

    /// What the runtime checks and installs get.
    fn runtime_deps(self: &Arc<Self>, work_dir: PathBuf) -> RuntimeDeps {
        let http = self.http();
        let inner = self.clone();
        RuntimeDeps {
            fetch: http.fetch,
            signal: http.signal,
            log: http.log,
            retry_delay_ms: http.retry_delay_ms,
            work_dir,
            read_registry: self.read_registry.clone(),
            exists: Arc::new(|path: &Path| {
                let path = path.to_path_buf();
                async move { Ok(path_exists(&path).await) }.boxed()
            }),
            run_elevated: self.elevated.clone(),
            on_bytes: Some(Arc::new(move |done: u64, total: u64| {
                inner
                    .st()
                    .bytes
                    .insert("runtimes".to_string(), (done, total));
                inner.emit(false);
            })),
            windows_dir: None,
            download_file: None,
        }
    }

    /// Installs the runtimes in `needs` that Windows lacks (the bytes show in the progress); failures become
    /// notices.
    async fn ensure_needed_runtimes(self: &Arc<Self>, root: &Path, needs: Vec<RuntimeId>) {
        if needs.is_empty() {
            return;
        }
        let work_dir = playout_dir(root).join("downloads");
        let rdeps = self.runtime_deps(work_dir.clone());
        let ensured: anyhow::Result<()> = async {
            tokio::fs::create_dir_all(&work_dir).await?;
            let lacking = self.m.runtimes_missing(&needs, &rdeps).await;
            if !lacking.is_empty() {
                for notice in self.m.ensure_runtimes(&lacking, &rdeps).await {
                    self.add_notice(notice);
                }
            }
            Ok(())
        }
        .await;
        if let Err(err) = ensured {
            self.log.warn(format!(
                "runtimes could not be installed: {}",
                message(&err)
            ));
            self.add_notice(t_main(
                "mainEmulatorSetup.runtimesFailed",
                Some(&translate_vars! { "error" => message(&err) }),
            ));
        }
    }

    fn reset_progress(&self, total: usize, stage: Option<EmulatorSetupProgressStage>) {
        let mut st = self.st();
        st.bytes.clear();
        st.drive_files.clear();
        st.current.clear();
        st.progress = RunProgress {
            done: 0,
            total: total as i64,
            stage,
        };
    }

    /// After one emulator of a run: it is no longer current, its bytes are gone, one more is done.
    fn finish_item(self: &Arc<Self>, spec: &EmulatorSpec) {
        {
            let mut st = self.st();
            st.current.shift_remove(&spec.name);
            let prefix = format!("{}:", spec.id);
            st.bytes.retain(|key, _| !key.starts_with(&prefix));
            st.progress.done += 1;
        }
        self.emit(true);
    }

    fn call_on_installed(&self) {
        // PORT-NOTE: TypeScript logged an `onInstalled` that threw; this one cannot fail.
        if let Some(on_installed) = &self.on_installed {
            on_installed();
        }
    }

    /// One setup run over these ids (only the ones whose exe is missing are installed).
    ///
    /// PORT-NOTE: nothing in a run can fail any more (every step reports its own failure), so `drain` has no
    /// "emulator setup failed" branch.
    async fn run_once(self: &Arc<Self>, ids: Vec<String>) {
        // The data folder is read once: every emulator of this run, configured_for and the BIOS sync use the same
        // one.
        let dir = self.data_dir();
        let root = self.resolve_root().await;
        self.load_manifest().await;
        self.adopt_orphans(&root, &dir).await;
        let wanted: Vec<&EmulatorSpec> = ids.iter().filter_map(|id| self.spec(id)).collect();
        let mut missing: Vec<&EmulatorSpec> = Vec::new();
        for spec in &wanted {
            if !is_file(exe_of(&root, spec)).await {
                missing.push(spec);
            }
        }
        {
            let mut st = self.st();
            for spec in &wanted {
                if !missing.iter().any(|m| std::ptr::eq(*m, *spec)) {
                    st.item_state.remove(&spec.id);
                }
            }
        }
        if missing.is_empty() {
            return;
        }

        {
            let mut st = self.st();
            st.notices.clear();
            for spec in &missing {
                st.item_state.insert(spec.id.clone(), ItemRun::installing());
            }
        }
        self.reset_progress(missing.len(), Some(EmulatorSetupProgressStage::Runtimes));
        self.emit(true);
        self.log.info(format!(
            "setting up {} emulator(s): {}",
            missing.len(),
            missing
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));

        // 1. Runtimes the missing emulators need.
        let mut needs: Vec<RuntimeId> = Vec::new();
        for id in missing.iter().flat_map(|s| s.runtimes.iter().flatten()) {
            if !needs.contains(id) {
                needs.push(id.clone());
            }
        }
        self.ensure_needed_runtimes(&root, needs).await;

        // 2. 7zr.exe, when an archive needs it; 3. the emulators.
        self.st().progress.stage = Some(EmulatorSetupProgressStage::Emulators);
        self.emit(true);
        let seven_zip = self.seven_zip_fn(&root);
        let installed = AtomicUsize::new(0);
        let configure_failures = AtomicUsize::new(0);
        let (configured_for_before, had_installed) = {
            let st = self.st();
            (
                st.manifest.configured_for.clone(),
                !st.manifest.installed.is_empty(),
            )
        };
        let queue: Mutex<VecDeque<&EmulatorSpec>> = Mutex::new(missing.iter().copied().collect());
        let configure_failed = |s: &EmulatorSpec, err: &anyhow::Error| {
            configure_failures.fetch_add(1, Ordering::SeqCst);
            self.log.warn(format!(
                "{} folders could not be set: {}",
                s.name,
                message(err)
            ));
            self.st().notices.push(t_main(
                "mainEmulatorSetup.foldersNotSet",
                Some(&translate_vars! { "name" => s.name.clone(), "error" => message(err) }),
            ));
        };
        let mut workers = Vec::new();
        for _ in 0..self.concurrency.min(missing.len()) {
            workers.push(async {
                loop {
                    if self.controller.is_cancelled() {
                        break;
                    }
                    let next = queue.lock().pop_front();
                    let Some(spec) = next else {
                        break;
                    };
                    self.st().current.insert(spec.name.clone());
                    self.emit(true);
                    match self
                        .install_one(&root, &dir, spec, &seven_zip, &configure_failed)
                        .await
                    {
                        Ok(()) => {
                            self.st().item_state.remove(&spec.id);
                            installed.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(err) => {
                            self.log.warn(format!(
                                "{} could not be installed: {}",
                                spec.name,
                                message(&err)
                            ));
                            self.st()
                                .item_state
                                .insert(spec.id.clone(), ItemRun::failed(message(&err)));
                        }
                    }
                    self.finish_item(spec);
                }
            });
        }
        futures::future::join_all(workers).await;
        {
            let mut st = self.st();
            for spec in &missing {
                let installing = st
                    .item_state
                    .get(&spec.id)
                    .is_some_and(|item| item.state == EmulatorSetupItemState::Installing);
                if installing {
                    st.item_state
                        .insert(spec.id.clone(), ItemRun::failed("cancelled"));
                }
            }
        }

        // Record which data folder the new emulators point at: only when the earlier ones point there too
        // (startup's reconfigure fixes the others), and never after a failed configure (it is retried at the next
        // launch).
        if installed.load(Ordering::SeqCst) > 0 {
            {
                let mut st = self.st();
                let dir_text = text(&dir);
                if configure_failures.load(Ordering::SeqCst) > 0 {
                    st.manifest.configured_for = None;
                } else if !had_installed
                    || configured_for_before.as_deref() == Some(dir_text.as_str())
                {
                    st.manifest.configured_for = Some(dir_text);
                }
            }
            self.save_manifest().await;
            self.call_on_installed();
        }

        // 4. BIOS sync.
        self.st().progress.stage = Some(EmulatorSetupProgressStage::Bios);
        self.emit(true);
        if let Err(err) = self.sync_bios_now(&root, &dir).await {
            self.log
                .warn(format!("BIOS sync failed: {}", message(&err)));
        }

        // The data folder changed during the run: point everything at the new one afterwards (configured_for is
        // `dir` or none, so the reconfigure sees the change; the watcher's own queued one then finds nothing to do).
        if !self.disposed() && self.data_dir() != dir {
            self.spawn_reconfigure(false, true);
        }
    }

    async fn all_installed(&self) -> bool {
        let root = self.resolve_root().await;
        for spec in self.specs() {
            if !is_file(exe_of(&root, spec)).await {
                return false;
            }
        }
        true
    }

    async fn drain(self: &Arc<Self>) {
        loop {
            let batch: Vec<String> = {
                let mut st = self.st();
                if st.pending.is_empty() || st.disposed {
                    break;
                }
                st.pending.drain(..).collect()
            };
            self.run_once(batch).await;
        }
        let unfinished = {
            let st = self.st();
            !st.disposed && !st.manifest.completed
        };
        if unfinished && self.all_installed().await {
            self.st().manifest.completed = true;
            self.save_manifest().await;
        }
        self.reset_progress(0, None);
        self.emit(true);
    }

    fn setup(
        self: &Arc<Self>,
        ids: Option<Vec<String>>,
    ) -> BoxFuture<'static, EmulatorSetupStatus> {
        // A manual setup (a dev run skips startup) still follows data folder changes.
        self.watch_settings();
        let requested: Vec<String> = ids
            .unwrap_or_else(|| self.specs().iter().map(|s| s.id.clone()).collect())
            .into_iter()
            .filter(|id| self.spec_index.contains_key(id))
            .collect();
        {
            let mut st = self.st();
            for id in requested {
                // Shown as installing at once (the run removes the ones already installed).
                let installing = st
                    .item_state
                    .get(&id)
                    .is_some_and(|item| item.state == EmulatorSetupItemState::Installing);
                if !installing {
                    st.item_state.insert(id.clone(), ItemRun::installing());
                }
                st.pending.insert(id);
            }
        }
        self.kick();
        let inner = self.clone();
        async move {
            // Ids added while a run was ending start another run: wait for it too.
            loop {
                let draining = inner.st().draining.clone();
                match draining {
                    Some(draining) => draining.await,
                    None => break,
                }
            }
            inner.status().await
        }
        .boxed()
    }

    fn kick(self: &Arc<Self>) {
        let (done, drained) = signal();
        {
            let mut st = self.st();
            if st.draining.is_some() || st.pending.is_empty() || st.disposed {
                return;
            }
            st.draining = Some(drained);
        }
        let run = self.exclusive(|inner| async move { inner.drain().await });
        let inner = self.clone();
        self.spawn(async move {
            // `.finally`: however the run ended, or nothing asked for later would ever be set up.
            crate::main_process::log_panic(inner.log.clone(), run).await;
            inner.st().draining = None;
            inner.kick();
            drop(done);
        });
    }

    // --- Update all emulators ------------------------------------------------------------------------------------

    fn update(self: &Arc<Self>) -> BoxFuture<'static, EmulatorSetupStatus> {
        let (ended, status) = oneshot::channel::<EmulatorSetupStatus>();
        let status: Shared<BoxFuture<'static, EmulatorSetupStatus>> = status
            .map(|status| status.unwrap_or_default())
            .boxed()
            .shared();
        {
            let mut st = self.st();
            if let Some(running) = &st.updating {
                return running.clone().boxed();
            }
            st.updating = Some(status.clone());
        }
        let run = self.exclusive(|inner| async move { inner.update_all().await });
        let inner = self.clone();
        self.spawn(async move {
            if let Err(panic) = crate::main_process::catch_panic_async(run).await {
                inner.log.error(format!(
                    "emulator update failed: {}",
                    playout_shared::panics::panic_text(&*panic)
                ));
            }
            let forget = || inner.st().updating = None;
            let status = crate::main_process::finally(inner.status(), forget).await;
            let _ = ended.send(status);
        });
        status.boxed()
    }

    /// Every emulator PlayOut installed (its exe in the root), to the newest build of its update channel: checked
    /// against the manifest's version, downloaded, unpacked and put over the installed folder (overlay.rs: settings,
    /// saves and the junctions stay; on a failure the folder is put back). An emulator that is open is left alone.
    /// Its folders are pointed at the data folder again afterwards; the presets are not applied again (the user's
    /// settings stay).
    async fn update_all(self: &Arc<Self>) {
        let dir = self.data_dir();
        let root = self.resolve_root().await;
        self.load_manifest().await;
        self.adopt_orphans(&root, &dir).await;
        let mut installed: Vec<&EmulatorSpec> = Vec::new();
        for spec in self.specs() {
            if is_file(exe_of(&root, spec)).await {
                installed.push(spec);
            }
        }
        let results: Mutex<IndexMap<String, EmulatorUpdateItem>> = Mutex::new(IndexMap::new());
        let version_of = |spec: &EmulatorSpec| -> Option<String> {
            self.st()
                .manifest
                .installed
                .get(&spec.id)
                .map(|entry| entry.version.clone())
        };
        let report = |spec: &EmulatorSpec,
                      result: EmulatorUpdateItemResult,
                      from: Option<String>,
                      to: Option<String>,
                      channel: Option<String>,
                      error: Option<String>| {
            results.lock().insert(
                spec.id.clone(),
                EmulatorUpdateItem {
                    id: spec.id.clone(),
                    name: spec.name.clone(),
                    result,
                    from,
                    to,
                    channel,
                    error,
                },
            );
        };
        let mut candidates: Vec<&EmulatorSpec> = Vec::new();
        for spec in &installed {
            if spec.update.is_some() {
                candidates.push(spec);
            } else {
                report(
                    spec,
                    EmulatorUpdateItemResult::Unavailable,
                    version_of(spec),
                    None,
                    None,
                    None,
                );
            }
        }
        if candidates.is_empty() {
            let items = results.lock().values().cloned().collect();
            self.st().last_update = Some(EmulatorUpdateReport {
                at: iso(self.now()),
                items,
            });
            return;
        }

        self.reset_progress(candidates.len(), Some(EmulatorSetupProgressStage::Updates));
        self.emit(true);
        self.log.info(format!(
            "updating {} emulator(s): {}",
            candidates.len(),
            candidates
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        // A newer build may need a runtime the installed one did not (Azahar's MSVC build: Visual C++).
        let mut needs: Vec<RuntimeId> = Vec::new();
        for spec in &candidates {
            let of_update = spec.update.iter().flat_map(|u| u.runtimes.iter().flatten());
            for id in spec.runtimes.iter().flatten().chain(of_update) {
                if !needs.contains(id) {
                    needs.push(id.clone());
                }
            }
        }
        self.ensure_needed_runtimes(&root, needs).await;
        self.st().bytes.shift_remove("runtimes");
        let seven_zip = self.seven_zip_fn(&root);
        let changed = AtomicBool::new(false);
        let queue: Mutex<VecDeque<&EmulatorSpec>> =
            Mutex::new(candidates.iter().copied().collect());
        let mut workers = Vec::new();
        for _ in 0..self.concurrency.min(candidates.len()) {
            workers.push(async {
                loop {
                    if self.controller.is_cancelled() {
                        break;
                    }
                    let next = queue.lock().pop_front();
                    let Some(spec) = next else {
                        break;
                    };
                    self.st().current.insert(spec.name.clone());
                    self.emit(true);
                    let from = version_of(spec);
                    let channel = spec.update.as_ref().map(|u| u.channel.clone());
                    match self.update_one(&root, &dir, spec, &seven_zip).await {
                        Ok((result, to)) => {
                            report(spec, result, from, to, channel, None);
                            if result == EmulatorUpdateItemResult::Updated {
                                changed.store(true, Ordering::SeqCst);
                            }
                        }
                        Err(err) => {
                            self.log.warn(format!(
                                "{} could not be updated: {}",
                                spec.name,
                                message(&err)
                            ));
                            report(
                                spec,
                                EmulatorUpdateItemResult::Failed,
                                from,
                                None,
                                channel,
                                Some(message(&err)),
                            );
                        }
                    }
                    self.finish_item(spec);
                }
            });
        }
        futures::future::join_all(workers).await;
        for spec in &candidates {
            if !results.lock().contains_key(&spec.id) {
                report(
                    spec,
                    EmulatorUpdateItemResult::Failed,
                    version_of(spec),
                    None,
                    spec.update.as_ref().map(|u| u.channel.clone()),
                    Some("cancelled".to_string()),
                );
            }
        }
        if changed.load(Ordering::SeqCst) {
            self.call_on_installed();
        }
        // In catalog order.
        let items: Vec<EmulatorUpdateItem> = {
            let results = results.lock();
            self.specs()
                .iter()
                .filter_map(|s| results.get(&s.id).cloned())
                .collect()
        };
        {
            let mut st = self.st();
            st.last_update = Some(EmulatorUpdateReport {
                at: iso(self.now()),
                items,
            });
            st.bytes.clear();
            st.current.clear();
            st.progress = RunProgress::default();
        }
        self.emit(true);
    }

    /// Whether an emulator is open, or may be: an unreadable process list is an error (its files must not be swapped
    /// blind), and a launch of it that began moments ago counts as open (it may not show in the list yet).
    async fn is_open(&self, spec: &EmulatorSpec, exe_name: &str) -> anyhow::Result<bool> {
        let Some(images) = self.running_images().await else {
            return Err(anyhow!(t_main(
                "mainEmulatorSetup.processesUnreadable",
                None
            )));
        };
        let launched_at = self.st().launched_at.get(&spec.id).copied();
        Ok(images.contains(exe_name)
            || launched_at.is_some_and(|at| self.now() - at < LAUNCH_QUIET_MS))
    }

    /// One emulator of Update all emulators. Fails when the check or the update fails (the installed build stays).
    async fn update_one(
        self: &Arc<Self>,
        root: &Path,
        dir: &Path,
        spec: &EmulatorSpec,
        seven_zip: &SevenZipFn,
    ) -> anyhow::Result<(EmulatorUpdateItemResult, Option<String>)> {
        let Some(update) = spec.update.as_ref() else {
            return Ok((EmulatorUpdateItemResult::Unavailable, None));
        };
        let exe_name = base_lower(&spec.exe);
        if self.is_open(spec, &exe_name).await? {
            return Ok((EmulatorUpdateItemResult::Running, None));
        }
        let downloads = self.m.resolve_source(&update.source, &self.http()).await?;
        let Some(to) = downloads
            .first()
            .map(|d| d.version.clone())
            .filter(|version| !version.is_empty())
        else {
            return Err(anyhow!(t_main("mainEmulatorSetup.noDownload", None)));
        };
        let recorded = self.st().manifest.installed.get(&spec.id).cloned();
        if recorded.as_ref().is_some_and(|entry| entry.version == to) {
            return Ok((EmulatorUpdateItemResult::Current, Some(to)));
        }

        let staging = root.join(format!(".{}.updating", spec.folder));
        let mut files: Vec<PathBuf> = Vec::new();
        let updated = self
            .update_build(
                root,
                dir,
                spec,
                &update.channel,
                &downloads,
                &staging,
                seven_zip,
                &mut files,
                &to,
                recorded,
            )
            .await;
        let _ = rm(&staging, RM_RETRY).await;
        for file in &files {
            let _ = rm(file, RM_FORCE).await;
        }
        // Only removed when empty (another emulator's update may be using it, or a backup is kept).
        let _ = tokio::fs::remove_dir(playout_dir(root).join("update-backup")).await;
        updated.map(|result| (result, Some(to)))
    }

    /// Download the new build and, unless the emulator was opened meanwhile, put it in.
    #[allow(clippy::too_many_arguments)]
    async fn update_build(
        self: &Arc<Self>,
        root: &Path,
        dir: &Path,
        spec: &EmulatorSpec,
        channel: &str,
        downloads: &[ResolvedDownload],
        staging: &Path,
        seven_zip: &SevenZipFn,
        files: &mut Vec<PathBuf>,
        to: &str,
        recorded: Option<InstalledEmulator>,
    ) -> anyhow::Result<EmulatorUpdateItemResult> {
        self.download_and_unpack(root, spec, downloads, staging, seven_zip, files)
            .await?;
        if !is_file(staging.join(&spec.exe)).await {
            return Err(anyhow!(t_main(
                "mainEmulatorSetup.exeNotDownloaded",
                Some(&translate_vars! { "file" => spec.exe.clone() }),
            )));
        }
        if self.controller.is_cancelled() {
            return Err(anyhow!("cancelled"));
        }

        // From here a launch of it waits until the new build is in and its folders are set. The gate is up before
        // the last check, so a launch is either seen by it (open, or launched moments ago) or waits.
        let (open, gate) = signal();
        let (release, swapping) = signal();
        let (gate_id, swap_id) = {
            let mut st = self.st();
            let gate_id = st.id();
            st.gates.insert(spec.id.clone(), (gate_id, gate));
            (gate_id, st.id())
        };
        let from = recorded.as_ref().map(|entry| entry.version.clone());
        let swapped = self
            .swap_build(
                root, dir, spec, channel, staging, to, recorded, swap_id, swapping,
            )
            .await;
        {
            let mut st = self.st();
            st.overlaying.retain(|(id, _)| *id != swap_id);
            if st.gates.get(&spec.id).map(|(id, _)| *id) == Some(gate_id) {
                st.gates.remove(&spec.id);
            }
        }
        drop(release);
        drop(open);
        if !swapped? {
            return Ok(EmulatorUpdateItemResult::Running);
        }
        self.log.info(format!(
            "{} updated from {} to {to} ({channel})",
            spec.name,
            from.as_deref().unwrap_or("unknown")
        ));
        Ok(EmulatorUpdateItemResult::Updated)
    }

    /// The swap itself (behind the launch gate). False when the emulator was opened while it downloaded: left alone
    /// (its files are in use).
    #[allow(clippy::too_many_arguments)]
    async fn swap_build(
        self: &Arc<Self>,
        root: &Path,
        dir: &Path,
        spec: &EmulatorSpec,
        channel: &str,
        staging: &Path,
        to: &str,
        recorded: Option<InstalledEmulator>,
        swap_id: u64,
        swapping: Signal,
    ) -> anyhow::Result<bool> {
        let target = root.join(&spec.folder);
        if self.is_open(spec, &base_lower(&spec.exe)).await? {
            return Ok(false);
        }
        {
            // One lock for both: `dispose`, on another thread, either is seen here or sees this swap.
            let mut st = self.st();
            // PlayOut began closing during that check: it no longer waits for a swap started now.
            if st.disposed || self.controller.is_cancelled() {
                return Err(anyhow!("cancelled"));
            }
            // PlayOut closing waits for the files to be swapped (dispose), so the folder is never left half-way.
            st.overlaying.push((swap_id, swapping));
        }
        let overlay = overlay_folder(
            staging,
            &target,
            OverlayOptions {
                keep: Some(keep_rule(spec.keep.as_deref().unwrap_or(&[]))),
                backup_dir: playout_dir(root).join("update-backup").join(&spec.folder),
            },
        )
        .await?;
        if !is_file(exe_of(root, spec)).await {
            let back = overlay.undo().await;
            let key = if back {
                "mainEmulatorSetup.update.exeMissingBack"
            } else {
                "mainEmulatorSetup.update.exeMissingPending"
            };
            return Err(anyhow!(t_main(
                key,
                Some(&translate_vars! { "file" => spec.exe.clone() })
            )));
        }
        // The new build stays: its backup goes before the manifest says so (a stop in between only means the next
        // update puts the same build in again).
        if let Err(err) = overlay.commit().await {
            let back = overlay.undo().await;
            let key = if back {
                "mainEmulatorSetup.update.incompleteBack"
            } else {
                "mainEmulatorSetup.update.incompletePending"
            };
            let text = t_main(key, Some(&translate_vars! { "error" => message(&err) }));
            return Err(err.context(text));
        }
        // The new build's defaults may point elsewhere: its folders go back to the data folder.
        let ctx = self.configure_context(target.clone(), dir);
        if let Err(err) = self.configure_one(&spec.id, &ctx).await {
            self.log.warn(format!(
                "{} folders could not be set after the update: {}",
                spec.name,
                message(&err)
            ));
            self.add_notice(t_main(
                "mainEmulatorSetup.update.foldersNotSet",
                Some(&translate_vars! { "name" => spec.name.clone(), "error" => message(&err) }),
            ));
        }
        let exe = exe_of(root, spec);
        let at = iso(self.now());
        let mut entry = match recorded {
            Some(entry) => entry,
            None => installed_emulator(to, &exe, &at, false),
        };
        entry.version = to.to_string();
        entry.exe = text(&exe);
        entry.channel = Some(channel.to_string());
        entry.updated_at = Some(at);
        self.st().manifest.installed.insert(spec.id.clone(), entry);
        self.save_manifest().await;
        Ok(true)
    }

    /// Overlays PlayOut did not finish (closed half-way through Update all emulators, or an undo that could not put
    /// every file back): each emulator folder is put back from its journal and backup (overlay.rs recover_overlay).
    /// Never fails.
    async fn recover_interrupted_updates(&self, root: &Path) {
        let backups = playout_dir(root).join("update-backup");
        if !path_exists(&backups).await {
            return;
        }
        for spec in self.specs() {
            let backup_dir = backups.join(&spec.folder);
            if !path_exists(&backup_dir).await && !path_exists(journal_of(&backup_dir)).await {
                continue;
            }
            match recover_overlay(root.join(&spec.folder), &backup_dir).await {
                RecoverOverlayResult::Restored => self.log.warn(format!(
                    "{}: an interrupted update was undone; the earlier build is back",
                    spec.name
                )),
                RecoverOverlayResult::Incomplete => {
                    self.log.warn(format!(
                        "{}: an interrupted update could not be fully undone (kept in {})",
                        spec.name,
                        backup_dir.display()
                    ));
                    self.add_notice(t_main(
                        "mainEmulatorSetup.update.undoPending",
                        Some(&translate_vars! { "name" => spec.name.clone() }),
                    ));
                }
                RecoverOverlayResult::None => {}
            }
        }
        let _ = tokio::fs::remove_dir(&backups).await;
    }

    // --- configure -------------------------------------------------------------------------------------------------

    /// configure_emulator, recording the configure version it ran with (saved with the manifest by the caller).
    async fn configure_one(&self, id: &str, ctx: &ConfigureContext) -> anyhow::Result<()> {
        let (settled, running) = signal();
        let token = {
            let mut st = self.st();
            let token = st.id();
            st.configuring.insert(id.to_string(), (token, running));
            token
        };
        let on_moved = self.on_ps3_games_moved.as_ref().filter(|_| id == "RPCS3");
        let before = match on_moved {
            Some(_) => installed_ps3_paths(&ctx.data_dir).await,
            None => Vec::new(),
        };
        let configured = self.m.configure_emulator(id, ctx).await;
        if let Some(on_moved) = on_moved {
            if installed_ps3_paths(&ctx.data_dir).await != before {
                on_moved();
            }
        }
        let version = (self.version_of)(id);
        {
            let mut st = self.st();
            if configured.is_ok() {
                st.manifest
                    .configured
                    .insert(id.to_string(), i64::from(version));
            }
            if st.configuring.get(id).map(|(token, _)| *token) == Some(token) {
                st.configuring.remove(id);
            }
        }
        drop(settled);
        configured
    }

    /// Whether the emulator's configurator changed since it was configured (a missing record is version 1).
    fn outdated(&self, id: &str) -> bool {
        let configured = self.st().manifest.configured.get(id).copied().unwrap_or(1);
        configured < i64::from((self.version_of)(id))
    }

    /// Whether `spec` must wait for PlayOut's next start: its configurator changed since it was configured (its run
    /// may move folders, as RPCS3's dev_hdd0 in 0.1.109) and it is running now, or the process list cannot tell.
    fn held_while_running(&self, spec: &EmulatorSpec, images: Option<&HashSet<String>>) -> bool {
        if !self.outdated(&spec.id) {
            return false;
        }
        let Some(images) = images else {
            // Unknown (tasklist failed): go ahead, as the presets do, rather than hold it at every start.
            self.log.warn(format!(
                "process list unavailable; updating {} folder settings anyway",
                spec.name
            ));
            return false;
        };
        if !images.contains(&base_lower(&spec.exe)) {
            return false;
        }
        self.log.info(format!(
            "{} is running: its folder settings are updated at PlayOut's next start",
            spec.name
        ));
        true
    }

    /// After an update that changed some configurators (CONFIGURE_VERSIONS): configure those installed emulators
    /// again, and only those. One that is running is left for PlayOut's next start (moving its folders now could
    /// fail half-way or move them under it); so is one that fails. Neither gets its version recorded.
    async fn reconfigure_outdated(&self, root: &Path, dir: &Path, skip: &[String]) {
        let mut outdated: Vec<&EmulatorSpec> = Vec::new();
        for spec in self.specs() {
            let recorded = self.st().manifest.installed.contains_key(&spec.id);
            if skip.contains(&spec.id) || !recorded || !self.outdated(&spec.id) {
                continue;
            }
            if is_file(exe_of(root, spec)).await {
                outdated.push(spec);
            }
        }
        if outdated.is_empty() {
            return;
        }
        let images = self.running_images().await;
        let mut ran = false;
        for spec in outdated {
            if self.held_while_running(spec, images.as_ref()) {
                continue;
            }
            let ctx = self.configure_context(root.join(&spec.folder), dir);
            match self.configure_one(&spec.id, &ctx).await {
                Ok(()) => {
                    ran = true;
                    self.log.info(format!(
                        "{} folder settings updated for this PlayOut version",
                        spec.name
                    ));
                }
                Err(err) => self.log.warn(format!(
                    "{} folders could not be set: {}",
                    spec.name,
                    message(&err)
                )),
            }
        }
        if ran {
            self.save_manifest().await;
        }
    }

    /// Point every installed emulator at the data folder again when it changed; then sync BIOS files.
    async fn reconfigure(
        self: &Arc<Self>,
        force: bool,
        skip_bios_unless_changed: bool,
    ) -> anyhow::Result<()> {
        // Launches of an emulator whose configurator changed wait from now (before_launch), not only once its run
        // starts: the process list read before it takes a while.
        let (open, gate) = signal();
        self.load_manifest().await;
        let mut gated: Vec<&str> = Vec::new();
        let gate_id = self.st().id();
        for spec in self.specs() {
            let recorded = self.st().manifest.installed.contains_key(&spec.id);
            if recorded && self.outdated(&spec.id) {
                self.st()
                    .gates
                    .insert(spec.id.clone(), (gate_id, gate.clone()));
                gated.push(&spec.id);
            }
        }
        let done = self.reconfigure_now(force, skip_bios_unless_changed).await;
        drop(open);
        {
            let mut st = self.st();
            for id in gated {
                if st.gates.get(id).map(|(id, _)| *id) == Some(gate_id) {
                    st.gates.remove(id);
                }
            }
        }
        done
    }

    async fn reconfigure_now(
        self: &Arc<Self>,
        force: bool,
        skip_bios_unless_changed: bool,
    ) -> anyhow::Result<()> {
        let dir = self.data_dir();
        let root = self.resolve_root().await;
        self.load_manifest().await;
        let (adopted, adopt_failures) = self.adopt_orphans(&root, &dir).await;
        let dir_text = text(&dir);
        let changed =
            force || self.st().manifest.configured_for.as_deref() != Some(dir_text.as_str());
        if !changed {
            // The same folder: only emulators whose configurator changed since they were configured run it again.
            self.reconfigure_outdated(&root, &dir, &adopted).await;
        } else {
            let mut failures = adopt_failures;
            // Read only when an emulator's configurator changed since it was configured (held_while_running).
            let mut images: Option<Option<HashSet<String>>> = None;
            for spec in self.specs() {
                if adopted.contains(&spec.id) {
                    continue;
                }
                let recorded = self.st().manifest.installed.contains_key(&spec.id);
                if !recorded || !is_file(exe_of(&root, spec)).await {
                    continue;
                }
                if self.outdated(&spec.id) {
                    if images.is_none() {
                        images = Some(self.running_images().await);
                    }
                    let read = images.as_ref().and_then(|read| read.as_ref());
                    if self.held_while_running(spec, read) {
                        // Not pointed at `dir` yet: configured_for stays unrecorded, so the next start runs it.
                        failures += 1;
                        continue;
                    }
                }
                let ctx = self.configure_context(root.join(&spec.folder), &dir);
                if let Err(err) = self.configure_one(&spec.id, &ctx).await {
                    failures += 1;
                    self.log.warn(format!(
                        "{} folders could not be set: {}",
                        spec.name,
                        message(&err)
                    ));
                }
            }
            let any_installed = !self.st().manifest.installed.is_empty();
            if any_installed {
                self.st().manifest.configured_for = (failures == 0).then(|| dir_text.clone());
                self.save_manifest().await;
                self.log.info(format!(
                    "emulators pointed at {dir_text}{}",
                    if failures > 0 {
                        format!(" ({failures} failed)")
                    } else {
                        String::new()
                    }
                ));
            }
        }
        // Emulators installed before the presets existed (0.1.81 / 0.1.82), adopted ones, and ones skipped because
        // they were running or failed: the presets they have not got yet.
        self.apply_pending_presets(&root, &dir).await;
        if changed || !skip_bios_unless_changed {
            self.sync_bios_now(&root, &dir).await?;
        }
        Ok(())
    }

    // --- data folder changes ---------------------------------------------------------------------------------------

    fn watch_settings(self: &Arc<Self>) {
        if self.st().unsubscribe.is_some() {
            return;
        }
        let dir = self.data_dir();
        let weak: Weak<Inner> = Arc::downgrade(self);
        let listener: Arc<dyn Fn(&Settings) + Send + Sync> =
            Arc::new(move |settings: &Settings| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let dir = emulation_dir_of(settings, &inner.user_data);
                {
                    let mut st = inner.st();
                    if dir == st.last_data_dir {
                        return;
                    }
                    st.last_data_dir = dir;
                }
                inner.set_timer(inner.debounce_ms, debounce_slot, Inner::debounce_fired);
            });
        let Some(unsubscribe) = self.settings.on_change(listener) else {
            return;
        };
        let extra = {
            let mut st = self.st();
            if st.unsubscribe.is_some() {
                Some(unsubscribe)
            } else {
                st.last_data_dir = dir;
                st.unsubscribe = Some(unsubscribe);
                None
            }
        };
        // Subscribed twice at the same moment: one listener is enough.
        if let Some(extra) = extra {
            extra();
        }
    }

    fn debounce_fired(self: &Arc<Self>) {
        if self.disposed() {
            return;
        }
        self.spawn_reconfigure(false, false);
    }

    // --- API -------------------------------------------------------------------------------------------------------

    async fn status(&self) -> EmulatorSetupStatus {
        let root = self.resolve_root().await;
        self.load_manifest().await;
        let emulation_dir = self.data_dir();
        let mut items: Vec<EmulatorSetupItem> = Vec::new();
        for spec in self.specs() {
            let exe = exe_of(&root, spec);
            let there = is_file(&exe).await;
            let st = self.st();
            let recorded = st.manifest.installed.get(&spec.id);
            let run = st.item_state.get(&spec.id);
            let mut item = EmulatorSetupItem {
                id: spec.id.clone(),
                name: spec.name.clone(),
                state: EmulatorSetupItemState::Missing,
                version: None,
                channel: None,
                exe: None,
                error: None,
            };
            if there {
                item.state = EmulatorSetupItemState::Installed;
                item.exe = Some(text(&exe));
                if let Some(recorded) = recorded {
                    item.version = Some(recorded.version.clone());
                    item.channel = recorded.channel.clone().filter(|c| !c.is_empty());
                }
            } else if let Some(run) = run {
                item.state = run.state;
                item.error = run.error.clone().filter(|e| !e.is_empty());
            }
            items.push(item);
        }
        let st = self.st();
        EmulatorSetupStatus {
            root: text(&root),
            bios_dir: text(emulation_dir.join("bios")),
            emulation_dir: text(&emulation_dir),
            items,
            progress: snapshot(&st),
            notices: st.notices.clone(),
            last_update: st.last_update.clone(),
        }
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    text(resolve(a)).to_lowercase() == text(resolve(b)).to_lowercase()
}

/// The emulator setup: downloads, unpacks and sets up the catalog's emulators (docs/emulator-setup.md).
#[derive(Clone)]
pub struct EmulatorSetupService {
    inner: Arc<Inner>,
}

impl EmulatorSetupService {
    /// At launch: first-time setup while the root's manifest is not completed, then reconfigure for a changed data
    /// folder and sync BIOS files. Never fails.
    pub async fn startup(&self) {
        let inner = &self.inner;
        let root = inner.resolve_root().await;
        inner.load_manifest().await;
        inner.watch_settings();
        // Before anything reads the emulator folders: an update PlayOut closed during is undone.
        inner.recover_interrupted_updates(&root).await;
        let completed = {
            let mut st = inner.st();
            st.bios_synced = false;
            st.manifest.completed
        };
        if !completed {
            inner.setup(None).await;
        }
        if inner.disposed() {
            return;
        }
        let synced = inner.st().bios_synced;
        let reconfigured = inner
            .exclusive(move |inner| async move { inner.reconfigure(false, synced).await })
            .await;
        if let Err(err) = reconfigured {
            inner.log.error(format!(
                "emulator setup at startup failed: {}",
                message(&err)
            ));
            return;
        }
        // The PS2 games PCSX2 does not list yet (PCSX2 installed or set up now, or games added while PlayOut was
        // off).
        let pcsx2 = inner.st().manifest.installed.contains_key("PCSX2");
        if pcsx2 {
            inner.schedule_prewarm(None);
        }
    }

    pub async fn status(&self) -> EmulatorSetupStatus {
        self.inner.status().await
    }

    /// Install these emulators (every missing one when omitted); resolves when the run that covers them ends.
    ///
    /// The run is asked for when this is called (as in TypeScript, before the returned future is awaited).
    pub fn setup(&self, ids: Option<&[String]>) -> BoxFuture<'static, EmulatorSetupStatus> {
        self.inner.setup(ids.map(<[String]>::to_vec))
    }

    /// Update all emulators: every installed emulator to the newest build of its update channel (nightly where the
    /// project publishes one). Runs after any setup run; a second call joins the running one. Resolves with the
    /// status (its last_update is the report).
    pub fn update(&self) -> BoxFuture<'static, EmulatorSetupStatus> {
        self.inner.update()
    }

    /// The executable PlayOut installed for this find-rules id: from the manifest, else <root>\<folder>\<exe> when
    /// it exists (an install the manifest lost). The caller checks a manifest path exists.
    pub fn managed_exe(&self, id: &str) -> Option<PathBuf> {
        let inner = &self.inner;
        if let Some(recorded) = inner.installed_exe(id) {
            return Some(recorded);
        }
        if let Some(cached) = inner.st().found_exe.get(id) {
            return Some(cached.clone());
        }
        // An install the manifest lost: <root>\<folder>\<exe> when it is there (every usable root before resolving).
        let spec = inner.spec(id)?;
        let roots = match inner.root.get() {
            Some(root) => vec![root.clone()],
            None => inner.usable_candidates(),
        };
        for root in roots {
            let exe = exe_of(&root, spec);
            if exe.exists() {
                inner.st().found_exe.insert(id.to_string(), exe.clone());
                return Some(exe);
            }
        }
        None
    }

    /// The names of PlayOut's emulators running now (by their exe name; empty when the process list cannot be
    /// read): the Emulation folder is not moved under them.
    pub async fn running_emulators(&self) -> Vec<String> {
        let Some(images) = self.inner.running_images().await else {
            return Vec::new();
        };
        self.inner
            .specs()
            .iter()
            .filter(|spec| images.contains(&base_lower(&spec.exe)))
            .map(|spec| spec.name.clone())
            .collect()
    }

    /// Just before PlayOut starts an emulator game (`exe`: the executable it starts). For the Ryujinx PlayOut
    /// installed, the controller entries PlayOut wrote are matched to the pads connected now (at most 5 s); for
    /// PCSX2, a PCSX2 still closing is waited for and the game list and memory card checks run (no scan: that is the
    /// background pre-warm's). `context.ended_ms_ago`: how long ago a game PlayOut started with the same emulator
    /// ended, `context.pid` that game's process (the launcher tracks both). A background PCSX2 scan stops first.
    /// Fails only as the TypeScript one could: when Model 2's game folder cannot be added.
    pub async fn before_launch(
        &self,
        id: &str,
        exe: impl LaunchExe + Send + Sync,
        rom: Option<&str>,
        context: Option<BeforeLaunchContext>,
    ) -> anyhow::Result<()> {
        let inner = &self.inner;
        let exe = exe.launch_exe().filter(|exe| !exe.as_os_str().is_empty());
        let rom = rom.filter(|rom| !rom.is_empty());
        let context = context.unwrap_or_default();
        let pending = {
            let mut st = inner.st();
            if st.disposed {
                return Ok(());
            }
            // Update all emulators leaves it alone from now (and waits below while its files are being swapped).
            let now = inner.now();
            st.launched_at.insert(id.to_string(), now);
            // Its folders may be moving right now (RPCS3's dev_hdd0 after an update): start it once they are in
            // place.
            st.configuring
                .get(id)
                .or_else(|| st.gates.get(id))
                .map(|(_, pending)| pending.clone())
        };
        if let Some(pending) = pending {
            inner.log.info(format!(
                "{id}: waiting for its folder settings to be updated before the launch"
            ));
            pending.await;
            let configuring = inner.st().configuring.get(id).map(|(_, run)| run.clone());
            if let Some(configuring) = configuring {
                configuring.await;
            }
        }
        // A background PCSX2 scan never runs alongside a game: it stops now (PCSX2 closed, settings put back), and
        // none starts for a while.
        let abort = {
            let mut st = inner.st();
            st.last_launch_at = Some(inner.now());
            st.prewarm_abort.as_ref().map(|(_, abort)| abort.clone())
        };
        if let Some(abort) = abort {
            abort.cancel();
        }
        if id == "PCSX2" {
            let installed = inner.installed_exe(id);
            // A PCSX2 still closing (the game just ended, saving to its memory cards) holds them: a second one
            // started now reports "Memory Card Read Failed". Wait for it to be gone first (up to 15 s, then launch
            // anyway). Only right after a PCSX2 game PlayOut started has ended: a PCSX2 the user opened, or one
            // still running a game, stays open and must not hold the launch. With that game's pid the check needs
            // no process list.
            if let Some(ended_ms_ago) = context.ended_ms_ago.filter(|ms| *ms < PCSX2_CLOSE_WAIT_MS)
            {
                let exe_name = match (exe, &installed) {
                    (Some(exe), _) => base_lower(exe),
                    (None, Some(installed)) => base_lower(installed),
                    (None, None) => "pcsx2-qt.exe".to_string(),
                };
                let left = PCSX2_CLOSE_WAIT_MS - ended_ms_ago;
                if !inner.wait_until_closed(&exe_name, left, context.pid).await {
                    inner.log.warn(format!(
                        "{exe_name} is still running {left} ms after its game ended; launching anyway"
                    ));
                }
            }
            // Only the PCSX2 PlayOut installed, and only for a game file (Game Properties needs its game list
            // entry).
            let (Some(installed), Some(rom)) = (installed, rom) else {
                return Ok(());
            };
            if exe.is_some_and(|exe| !same_path(exe, &installed)) {
                return Ok(());
            }
            // After a background scan's step (stopped above), so its settings are back before this PCSX2 starts.
            let (before, done) = inner.pcsx2_step.link();
            before.await;
            let is_running = inner.pcsx2_running_fn(&installed);
            // No scan here: a game PCSX2 does not list yet starts at once and is scanned in the background later.
            let listed = ensure_pcsx2_game_listed(Pcsx2GameListDeps {
                emu_dir: dir_name(&installed),
                exe: installed.clone(),
                rom: PathBuf::from(rom),
                log: inner.log.clone(),
                start_hidden: inner.start_hidden.clone(),
                is_running: is_running.clone(),
                scan: Some(false),
                should_stop: None,
                others_running: None,
                timeout_ms: None,
                sleep: None,
                now: None,
                wall_now: None,
                stat: None,
                stat_timeout_ms: None,
            })
            .await;
            if listed == GameListResult::Pending {
                {
                    let mut st = inner.st();
                    if st.prewarm_roms.len() < PREWARM_BATCH {
                        st.prewarm_roms.insert(rom.to_string());
                    }
                }
                inner.log.info(format!(
                    "PCSX2 does not list {rom} yet: it is scanned in the background later"
                ));
            }
            if listed != GameListResult::Skipped {
                fix_shared_memory_card(FixSharedMemoryCardOptions {
                    emu_dir: dir_name(&installed),
                    rom: PathBuf::from(rom),
                    log: inner.log.clone(),
                    is_running: Some(is_running),
                })
                .await;
            }
            drop(done);
            return Ok(());
        }
        if id == "M2EMULATOR" {
            let (Some(installed), Some(rom)) = (inner.installed_exe(id), rom) else {
                return Ok(());
            };
            if exe.is_some_and(|exe| !same_path(exe, &installed)) {
                return Ok(());
            }
            add_model2_rom_dir(dir_name(&installed), dir_name(rom), &inner.log).await?;
            return Ok(());
        }
        if id != "RYUJINX" {
            return Ok(());
        }
        let Some(installed) = inner.installed_exe(id) else {
            return Ok(());
        };
        // Only the Ryujinx PlayOut installed (a user override elsewhere keeps its own configuration).
        if exe.is_some_and(|exe| !same_path(exe, &installed)) {
            return Ok(());
        }
        // Cancelled when the launch stops waiting (timeout) or on dispose: the refresh then writes nothing.
        let abort = CancellationToken::new();
        let abort_id = {
            let mut st = inner.st();
            let id = st.id();
            st.launch_refreshes.push((id, abort.clone()));
            id
        };
        let refresh = (inner.refresh_ryujinx)(RefreshRyujinxControllersOptions {
            emu_dir: dir_name(&installed),
            run: inner.run.clone(),
            log: inner.log.clone(),
            signal: Some(abort.clone()),
            data_dir: Some(inner.data_dir()),
        });
        // The refresh goes on by itself when the launch stops waiting for it.
        let (ended, refreshed) = oneshot::channel::<()>();
        let log = inner.log.clone();
        inner.spawn(async move {
            if let Err(err) = refresh.await {
                log.warn(format!(
                    "Ryujinx controllers could not be refreshed: {}",
                    message(&err)
                ));
            }
            let _ = ended.send(());
        });
        tokio::select! {
            _ = refreshed => {}
            _ = tokio::time::sleep(Duration::from_millis(inner.before_launch_timeout_ms)) => {
                abort.cancel();
                inner.log.warn(format!(
                    "Ryujinx controller refresh took over {} ms; launching anyway",
                    inner.before_launch_timeout_ms
                ));
            }
        }
        inner
            .st()
            .launch_refreshes
            .retain(|(id, _)| *id != abort_id);
        Ok(())
    }

    /// Asks for a background pass that lets PCSX2 scan the PS2 games it does not list yet (the library's,
    /// `pcsx2_roms`, and the ones launched before they were listed). Debounced; it runs only while no game and no
    /// PCSX2 runs, one hidden scan at a time, and stops when a game launches. Call after a session ends and when the
    /// library gained games.
    pub fn prewarm_pcsx2(&self) {
        self.inner.schedule_prewarm(None);
    }

    /// Stops everything. The returned future resolves once a background PCSX2 scan was closed and its settings put
    /// back, or after DISPOSE_WAIT_MS (never fails). Everything is stopped when this is called, awaited or not.
    pub fn dispose(&self) -> BoxFuture<'static, ()> {
        let inner = &self.inner;
        let (aborts, unsubscribe, overlaying) = {
            let mut st = inner.st();
            st.disposed = true;
            let mut aborts: Vec<CancellationToken> = Vec::new();
            aborts.extend(st.prewarm_abort.as_ref().map(|(_, abort)| abort.clone()));
            clear_timer(&mut st.prewarm_timer);
            if let Some(timer) = st.restore_timer.take() {
                timer.cancel();
            }
            aborts.extend(st.launch_refreshes.drain(..).map(|(_, abort)| abort));
            clear_timer(&mut st.debounce_timer);
            clear_timer(&mut st.emit_timer);
            let overlaying: Vec<Signal> = st.overlaying.iter().map(|(_, s)| s.clone()).collect();
            (aborts, st.unsubscribe.take(), overlaying)
        };
        for abort in aborts {
            abort.cancel();
        }
        inner.controller.cancel();
        if let Some(unsubscribe) = unsubscribe {
            unsubscribe();
        }
        // A background PCSX2 scan stops (asked above): PCSX2 is asked to close (not forced) and its settings go
        // back. Bounded: what is not done by then is put back at the next start (the marker stays).
        // An update swapping an emulator's files finishes first (or is undone), so the folder is never left
        // half-way.
        let step = inner.pcsx2_step.tail();
        async move {
            let steps = async {
                step.await;
                futures::future::join_all(overlaying).await;
            };
            tokio::select! {
                _ = steps => {}
                _ = tokio::time::sleep(Duration::from_millis(DISPOSE_WAIT_MS)) => {}
            }
        }
        .boxed()
    }
}

fn default_elevated(run: Runner) -> RunElevatedFn {
    Arc::new(move |file: &str, args: &[String]| {
        let (file, args, run) = (file.to_string(), args.to_vec(), run.clone());
        async move { real_run_elevated(&file, &args, Some(run), RunElevatedOptions::default()).await }
            .boxed()
    })
}

fn default_read_registry() -> ReadRegistryFn {
    Arc::new(|hive: RegistryHive, key: &str, value_name: &str| {
        let (key, value_name) = (key.to_string(), value_name.to_string());
        async move { Ok(registry_value(hive, &key, &value_name, None).await) }.boxed()
    })
}

/// Create the emulator setup service. Nothing runs until startup() or setup().
pub fn create_emulator_setup_service(deps: EmulatorSetupDeps) -> EmulatorSetupService {
    let log = deps.log.clone();
    let catalog = match deps.catalog {
        Some(specs) => Catalog::Custom(specs),
        None => Catalog::Default,
    };
    let spec_index: HashMap<String, usize> = catalog
        .specs()
        .iter()
        .enumerate()
        .map(|(at, spec)| (spec.id.clone(), at))
        .collect();
    let run: Runner = deps.run.unwrap_or_else(|| Arc::new(run_process));
    let elevated = deps
        .run_elevated
        .unwrap_or_else(|| default_elevated(run.clone()));
    let presets: IndexMap<String, PresetFn> = deps.presets.unwrap_or_else(|| {
        PRESETS
            .iter()
            .map(|(id, apply)| (id.to_string(), Arc::new(*apply) as PresetFn))
            .collect()
    });
    let start_hidden: StartHidden = deps.start_hidden.unwrap_or_else(|| {
        Arc::new(
            |file: &Path, args: &[String], options: StartHiddenOptions| {
                real_start_hidden(file, args, options)
            },
        )
    });
    let refresh_ryujinx: RefreshRyujinxFn = deps
        .refresh_ryujinx_controllers
        .unwrap_or_else(|| Arc::new(|ctx| real_refresh_ryujinx_controllers(ctx).boxed()));

    // --- root and manifest ---------------------------------------------------------------------------------------

    let program_files = deps
        .program_files_dirs
        .unwrap_or_else(default_program_files_dirs);
    let [new_root, fallback_root] = emulator_root_candidates(&deps.exe_dir, &deps.user_data);
    let legacy_root = legacy_emulator_root(&deps.exe_dir);
    migrate_legacy_root(&deps.exe_dir, &log);
    // A move that could not happen (an emulator running): this launch keeps using the 0.1.81 folder.
    let moved = !manifest_path(&legacy_root).exists();
    let preferred_root = if moved {
        new_root.clone()
    } else {
        legacy_root.clone()
    };

    let inner = Arc::new(Inner {
        settings: deps.settings,
        user_data: deps.user_data,
        emit_fn: deps.emit,
        log,
        on_installed: deps.on_installed,
        on_ps3_games_moved: deps.on_ps3_games_moved,
        catalog,
        spec_index,
        m: deps.modules.unwrap_or_default(),
        fetch: deps.fetch,
        run,
        elevated,
        read_registry: deps.read_registry.unwrap_or_else(default_read_registry),
        concurrency: deps.concurrency.unwrap_or(3).max(1),
        debounce_ms: deps.debounce_ms.unwrap_or(1500),
        progress_interval_ms: deps.progress_interval_ms.unwrap_or(250) as i64,
        now: deps
            .now
            .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis())),
        presets,
        presets_version: deps.presets_version.unwrap_or(PRESETS_VERSION),
        version_of: deps
            .configure_version_of
            .unwrap_or_else(|| Arc::new(configure_version_of)),
        start_hidden,
        refresh_ryujinx,
        before_launch_timeout_ms: deps.before_launch_timeout_ms.unwrap_or(5000),
        sleep: deps.sleep,
        is_game_running: deps.is_game_running,
        pcsx2_roms: deps.pcsx2_roms,
        is_pid_alive: deps.is_pid_alive.unwrap_or_else(|| Arc::new(pid_alive)),
        prewarm_delay_ms: deps.prewarm_delay_ms.unwrap_or(5000),
        prewarm_scan_timeout_ms: deps.prewarm_scan_timeout_ms,
        restore_check_ms: deps.restore_check_ms,
        controller: CancellationToken::new(),
        program_files,
        preferred_root,
        fallback_root,
        root: tokio::sync::OnceCell::new(),
        manifest_write: tokio::sync::Mutex::new(()),
        manifest_load: tokio::sync::Mutex::new(()),
        exclusive_chain: Chain::default(),
        pcsx2_step: Chain::default(),
        runtime: tokio::runtime::Handle::try_current().ok(),
        state: Mutex::new(State {
            disposed: false,
            next_id: 0,
            launch_refreshes: Vec::new(),
            prewarm_roms: IndexSet::new(),
            prewarm_timer: None,
            prewarm_running: false,
            prewarm_rerun: false,
            prewarm_abort: None,
            last_launch_at: None,
            restore_timer: None,
            manifest_root: None,
            manifest: empty_manifest(),
            manifest_loaded: false,
            progress: RunProgress::default(),
            current: IndexSet::new(),
            bytes: IndexMap::new(),
            drive_files: IndexMap::new(),
            last_emit: 0,
            emit_timer: None,
            item_state: HashMap::new(),
            notices: Vec::new(),
            pending: IndexSet::new(),
            draining: None,
            exclusive_busy: 0,
            prewarm_after_exclusive: false,
            bios_synced: false,
            launched_at: HashMap::new(),
            overlaying: Vec::new(),
            last_update: None,
            updating: None,
            configuring: HashMap::new(),
            gates: HashMap::new(),
            last_data_dir: PathBuf::new(),
            debounce_timer: None,
            unsubscribe: None,
            found_exe: HashMap::new(),
        }),
    });

    if moved {
        inner.rebase_settings_paths(&legacy_root, &new_root);
        // The user moved the PlayOut folder (with its Emulators folder).
        for previous in deps.previous_exe_dirs.iter().flatten() {
            inner.rebase_settings_paths(&previous.join("Emulators"), &new_root);
        }
    }

    // The manifest in memory; read at creation so managed_exe works before startup.
    let mut manifest_root: Option<PathBuf> = None;
    let mut manifest = empty_manifest();
    for root in inner.usable_candidates() {
        let Ok(bytes) = std::fs::read(manifest_path(&root)) else {
            // not there
            continue;
        };
        let found = parse_manifest(&String::from_utf8_lossy(&bytes));
        if !found.installed.is_empty() {
            manifest_root = Some(root);
            manifest = found;
            break;
        }
    }
    inner.heal_moved_exes(&mut manifest, manifest_root.as_deref());
    let last_data_dir = inner.data_dir();
    {
        let mut st = inner.st();
        st.manifest = manifest;
        st.manifest_root = manifest_root;
        st.last_data_dir = last_data_dir;
    }
    EmulatorSetupService { inner }
}
