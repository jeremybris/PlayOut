//! PS3 game updates, kept current: for each PS3 game of the library, Sony's update list (ps3_updates.rs) is compared
//! with the version the game is at (its installed update's PARAM.SFO), and the missing packages are downloaded,
//! checked against Sony's SHA-1 and installed through RPCS3 (`--headless --installpkg`), which unpacks them into the
//! dev_hdd0 it uses (Emulation\Updates and DLC\PS3\dev_hdd0). Automatic at start and when PS3 games are added
//! (Settings › Emulators › "Update PS3 games automatically"), and on demand from a game's menu ("Update PS3 game").
//! Never while RPCS3 is running: an install then waits (automatic) or says so (the menu).
//!
//! Port of `src/main/emulation/ps3-update-service.ts`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use parking_lot::Mutex;
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, LaunchSpec, PlayOutEvent, Ps3UpdateProgress, Ps3UpdateProgressPhase, Ps3UpdateResult,
    Ps3UpdateResultOutcome, SourceId,
};
use tokio::runtime::Handle;
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;

use super::launch_command::js_trim;
use super::ps3_hdd::{active_ps3_hdd_dir, ps3_title_ids};
use super::ps3_installed::{is_installed_ps3_game, same_folder};
use super::ps3_updates::{
    compare_versions, download_package, fetch_update_list, installed_version, pending_packages,
    rpcs3_dev0, DownloadPackageOptions, FileFetch, Ps3UpdatePackage, TextGet,
};
use crate::emulator_setup::types::{Runner, RunnerOptions};
use crate::events::EventBus;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::main_process::catch_panic_async;
use crate::services::library_service::LibraryService;
use crate::store::library_store::LibraryStore;
use crate::streaming::rom_transfer::rom_game_path;

/// The library as the PS3 updates read it (TS `{ games(): Game[]; getGame(id): Game | undefined }`).
pub trait Ps3UpdateLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
    fn get_game(&self, id: &str) -> Option<Game>;
}

impl Ps3UpdateLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }
}

impl Ps3UpdateLibrary for LibraryStore {
    fn games(&self) -> Vec<Game> {
        LibraryStore::games(self)
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryStore::get_game(self, id)
    }
}

pub struct Ps3UpdateServiceDeps {
    pub library: Arc<dyn Ps3UpdateLibrary>,
    pub roms_root: Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>,
    pub emulation_dir: Arc<dyn Fn() -> PathBuf + Send + Sync>,
    /// rpcs3.exe in use (PlayOut's own, or the one Settings › Emulators names); None when there is none.
    pub rpcs3_exe: Arc<dyn Fn() -> BoxFuture<'static, Option<PathBuf>> + Send + Sync>,
    /// Whether an rpcs3.exe process is running (tasklist; true when that cannot be told).
    pub rpcs3_running: Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>,
    /// Settings › Emulators › "Update PS3 games automatically".
    pub auto_update: Arc<dyn Fn() -> bool + Send + Sync>,
    /// A game PlayOut started is running: the automatic pass waits (no downloads or installs under a game).
    pub game_running: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Whether the PC is online (the host's `is_online`); default true.
    pub is_online: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Where packages are downloaded to (each is deleted once installed).
    pub cache_dir: PathBuf,
    pub events: Arc<EventBus>,
    pub log: Logger,
    pub run: Runner,
    // --- seams (tests) ---
    pub get: Option<TextGet>,
    pub fetch: Option<FileFetch>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    /// The automatic pass after start (default 90 s); then again every `every_ms` (default 12 h).
    pub start_delay_ms: Option<u64>,
    pub every_ms: Option<u64>,
    /// Library changes are looked at this long after the last one (default 10 s).
    pub kick_debounce_ms: Option<u64>,
}

/// A title's update list is asked for at most this often by the automatic pass.
const CHECK_EVERY_MS: i64 = 24 * 60 * 60 * 1000;
/// RPCS3's install of one package may take this long at most.
const INSTALL_TIMEOUT_MS: u64 = 30 * 60 * 1000;

/// JS `text.slice(0, max)` (UTF-16 units).
fn js_slice_start(text: &str, max: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().take(max).collect();
    String::from_utf16_lossy(&units)
}

struct Inner {
    deps: Ps3UpdateServiceDeps,
    /// The runtime the service was made in (see [`Inner::runtime`]).
    made_in: Option<Handle>,
    /// Cancelled by dispose (the TS AbortController): requests and downloads under way stop.
    controller: CancellationToken,
    disposed: AtomicBool,
    /// One game at a time: downloads and RPCS3 installs never overlap (the waiters are served in order).
    queue: tokio::sync::Mutex<()>,
    /// Title id -> when its list was last asked for (the automatic pass skips it for a day).
    checked_at: Mutex<HashMap<String, i64>>,
    timers: Mutex<Vec<AbortHandle>>,
    kick_timer: Mutex<Option<AbortHandle>>,
    /// PS3 games seen by the automatic pass, so a library change only checks the new ones.
    seen: Mutex<HashSet<String>>,
    /// The automatic pass has gone through the library once (before that, kick() has nothing to compare with).
    passed: AtomicBool,
    /// The first scheduled pass has fired (kick() waits for it, whether or not it checked anything).
    first_fired: AtomicBool,
}

/// What every progress report of one game's check carries.
#[derive(Clone)]
struct ReportBase {
    game_id: String,
    title: String,
    manual: bool,
}

impl ReportBase {
    fn progress(
        &self,
        phase: Ps3UpdateProgressPhase,
        version: Option<String>,
        message: Option<String>,
    ) -> Ps3UpdateProgress {
        Ps3UpdateProgress {
            game_id: self.game_id.clone(),
            title: self.title.clone(),
            manual: self.manual,
            phase,
            version,
            bytes: None,
            total: None,
            message,
        }
    }
}

fn failed(version: Option<String>, message: String) -> Ps3UpdateResult {
    Ps3UpdateResult {
        outcome: Ps3UpdateResultOutcome::Failed,
        version,
        message,
    }
}

impl Inner {
    fn now(&self) -> i64 {
        match &self.deps.now {
            Some(now) => now(),
            None => chrono::Utc::now().timestamp_millis(),
        }
    }

    /// The runtime to start a task on: the one of this thread, else the one the service was made in (the library's
    /// changes may be told from a thread of their own, outside any runtime).
    fn runtime(&self) -> Option<Handle> {
        Handle::try_current().ok().or_else(|| self.made_in.clone())
    }

    fn disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    fn game_running(&self) -> bool {
        self.deps.game_running.as_ref().is_some_and(|f| f())
    }

    fn ps3_games(&self) -> Vec<Game> {
        self.deps
            .library
            .games()
            .into_iter()
            .filter(|g| {
                g.source == SourceId::Rom
                    && g.remote.is_none()
                    && g.installed
                    && matches!(&g.launch, LaunchSpec::Emulator { system_id, .. } if system_id == "ps3")
            })
            .collect()
    }

    fn report(&self, p: Ps3UpdateProgress) {
        self.deps.events.emit(PlayOutEvent::Ps3UpdateProgress(p));
    }

    /// Download one package and install it through RPCS3 (the TS `try` block of a package).
    async fn install_package(
        self: &Arc<Self>,
        base: &ReportBase,
        id: &str,
        pkg: &Ps3UpdatePackage,
        exe: &Path,
        dev0: &Path,
        game_folder: Option<&Path>,
    ) -> anyhow::Result<()> {
        let last_report = Arc::new(AtomicI64::new(0));
        let on_bytes = {
            let inner = Arc::clone(self);
            let base = base.clone();
            let version = pkg.version.clone();
            move |done: i64, total: i64| {
                if inner.now() - last_report.load(Ordering::SeqCst) < 250 && done < total {
                    return;
                }
                last_report.store(inner.now(), Ordering::SeqCst);
                let mut progress = base.progress(
                    Ps3UpdateProgressPhase::Downloading,
                    Some(version.clone()),
                    None,
                );
                progress.bytes = Some(done);
                progress.total = Some(total);
                inner.report(progress);
            }
        };
        let file = download_package(
            pkg,
            &self.deps.cache_dir,
            DownloadPackageOptions {
                fetch: self.deps.fetch.clone(),
                signal: Some(self.controller.clone()),
                on_bytes: Some(Arc::new(on_bytes)),
            },
        )
        .await?;
        let file = PathBuf::from(file);
        self.report(base.progress(
            Ps3UpdateProgressPhase::Installing,
            Some(pkg.version.clone()),
            None,
        ));
        if (self.deps.rpcs3_running)().await {
            anyhow::bail!(t_main("mainEmulation.ps3.rpcs3Opened", None));
        }
        self.deps.log.info(format!(
            "{}: installing update {} ({id}) through RPCS3",
            base.title, pkg.version
        ));
        let args = [
            "--headless".to_string(),
            "--installpkg".to_string(),
            file.to_string_lossy().into_owned(),
        ];
        let r = (self.deps.run)(
            &exe.to_string_lossy(),
            &args,
            Some(RunnerOptions {
                cwd: None,
                timeout_ms: Some(INSTALL_TIMEOUT_MS),
            }),
        )
        .await?;
        let after = installed_version(dev0, id, game_folder).await;
        if !after
            .as_deref()
            .is_some_and(|after| compare_versions(after, &pkg.version) >= 0)
        {
            // JS `String(r.code)`: 'null' when the program gave no exit code.
            let code = r
                .code
                .map_or_else(|| "null".to_string(), |code| code.to_string());
            anyhow::bail!(if r.stderr.is_empty() {
                t_main(
                    "mainEmulation.ps3.rpcs3Failed",
                    Some(&translate_vars! { "code" => code }),
                )
            } else {
                t_main(
                    "mainEmulation.ps3.rpcs3FailedSaid",
                    Some(&translate_vars! {
                        "code" => code,
                        "said" => js_slice_start(js_trim(&r.stderr), 200),
                    }),
                )
            });
        }
        let _ = tokio::fs::remove_file(&file).await;
        Ok(())
    }

    /// Check one game and install what it misses. `manual`: from the menu (reports "up to date", fails when RPCS3
    /// is open); else the automatic pass (quiet unless something is installed, skips a title checked in the last
    /// day).
    async fn update_game(self: &Arc<Self>, game: &Game, manual: bool) -> Ps3UpdateResult {
        let deps = &self.deps;
        let title = game.title.clone();
        let base = ReportBase {
            game_id: game.id.clone(),
            title: title.clone(),
            manual,
        };
        let Some(root) = (deps.roms_root)().filter(|root| !root.as_os_str().is_empty()) else {
            return failed(None, t_main("mainEmulation.ps3.noRomFolder", None));
        };
        let rom_path = PathBuf::from(rom_game_path(game, &root));
        let ids = ps3_title_ids(&rom_path, None).await;
        if ids.is_empty() {
            return failed(
                None,
                t_main(
                    "mainEmulation.ps3.noSerial",
                    Some(&translate_vars! { "title" => &title }),
                ),
            );
        }
        // The dev_hdd0 the RPCS3 in use installs into (its vfs.yml): PlayOut's own Updates and DLC\PS3\dev_hdd0 for
        // the RPCS3 PlayOut set up, maybe another for one chosen in Settings. Without RPCS3, PlayOut's own.
        let exe = (deps.rpcs3_exe)().await;
        let dev0: PathBuf = match &exe {
            Some(exe) => PathBuf::from(rpcs3_dev0(exe).await),
            None => active_ps3_hdd_dir((deps.emulation_dir)())
                .await
                .join("dev_hdd0"),
        };
        // An installed game's update goes into its own folder: in another hard drive it would be half a game.
        if is_installed_ps3_game(game)
            && !same_folder(rom_path.parent().unwrap_or(&rom_path), &dev0.join("game")).await
        {
            let why = t_main(
                "mainEmulation.ps3.otherHardDrive",
                Some(&translate_vars! { "title" => &title }),
            );
            if manual {
                self.report(base.progress(Ps3UpdateProgressPhase::Failed, None, Some(why.clone())));
            }
            return failed(None, why);
        }
        let game_folder: Option<PathBuf> = tokio::fs::metadata(&rom_path)
            .await
            .is_ok_and(|st| st.is_dir())
            .then(|| rom_path.clone());
        let game_folder = game_folder.as_deref();
        let mut latest: Option<String> = None;
        let mut installed_any = false;
        for id in &ids {
            if !manual {
                let checked = self.checked_at.lock().get(id).copied().unwrap_or(0);
                if self.now() - checked < CHECK_EVERY_MS {
                    continue;
                }
            }
            if manual {
                self.report(base.progress(Ps3UpdateProgressPhase::Checking, None, None));
            }
            let packages: Vec<Ps3UpdatePackage> = match fetch_update_list(
                id,
                deps.get.clone(),
                Some(self.controller.clone()),
            )
            .await
            {
                Ok(packages) => {
                    self.checked_at.lock().insert(id.clone(), self.now());
                    packages
                }
                Err(err) => {
                    let why = t_main(
                        "mainEmulation.ps3.serverUnreachable",
                        Some(&translate_vars! { "error" => err.to_string() }),
                    );
                    if manual {
                        self.report(base.progress(
                            Ps3UpdateProgressPhase::Failed,
                            None,
                            Some(why.clone()),
                        ));
                    }
                    return failed(None, why);
                }
            };
            let current = installed_version(&dev0, id, game_folder).await;
            let pending = pending_packages(&packages, current.as_deref());
            latest = packages.last().map(|p| p.version.clone()).or(latest);
            let Some(newest) = pending.last() else {
                if manual {
                    self.report(
                        base.progress(
                            Ps3UpdateProgressPhase::UpToDate,
                            current.clone().or_else(|| latest.clone()),
                            packages
                                .is_empty()
                                .then(|| t_main("mainEmulation.ps3.noUpdatesForGame", None)),
                        ),
                    );
                }
                continue;
            };
            let quiet_phase = if manual {
                Ps3UpdateProgressPhase::Failed
            } else {
                Ps3UpdateProgressPhase::Waiting
            };
            // RPCS3 must be closed to install (it would be writing the same dev_hdd0).
            if (deps.rpcs3_running)().await {
                let why = t_main("mainEmulation.ps3.rpcs3Open", None);
                self.report(base.progress(
                    quiet_phase,
                    Some(newest.version.clone()),
                    Some(why.clone()),
                ));
                // The automatic pass tries again next time.
                self.checked_at.lock().remove(id);
                return failed(current, why);
            }
            let Some(exe) = &exe else {
                let why = t_main("mainEmulation.ps3.rpcs3Missing", None);
                // The automatic pass stays quiet about it (it would say so every day); the menu says it.
                self.report(base.progress(quiet_phase, None, Some(why.clone())));
                return failed(current, why);
            };
            for pkg in &pending {
                if self.disposed() {
                    break;
                }
                match self
                    .install_package(&base, id, pkg, exe, &dev0, game_folder)
                    .await
                {
                    Ok(()) => {
                        installed_any = true;
                        deps.log
                            .info(format!("{title}: update {} installed", pkg.version));
                    }
                    Err(err) => {
                        let why = t_main(
                            "mainEmulation.ps3.installFailed",
                            Some(&translate_vars! {
                                "version" => &pkg.version,
                                "title" => &title,
                                "error" => err.to_string(),
                            }),
                        );
                        deps.log.warn(&why);
                        self.checked_at.lock().remove(id);
                        self.report(base.progress(
                            Ps3UpdateProgressPhase::Failed,
                            Some(pkg.version.clone()),
                            Some(why.clone()),
                        ));
                        return failed(installed_version(&dev0, id, game_folder).await, why);
                    }
                }
            }
            let now_ = installed_version(&dev0, id, game_folder).await;
            self.report(base.progress(Ps3UpdateProgressPhase::Done, now_.clone(), None));
            latest = now_.or(latest);
        }
        if installed_any {
            let version = latest
                .clone()
                .unwrap_or_else(|| t_main("mainEmulation.ps3.latestVersion", None));
            return Ps3UpdateResult {
                outcome: Ps3UpdateResultOutcome::Installed,
                version: latest,
                message: t_main(
                    "mainEmulation.ps3.updatedTo",
                    Some(&translate_vars! { "title" => &title, "version" => version }),
                ),
            };
        }
        match latest {
            Some(latest) => Ps3UpdateResult {
                outcome: Ps3UpdateResultOutcome::UpToDate,
                message: t_main(
                    "mainEmulation.ps3.upToDate",
                    Some(&translate_vars! { "title" => &title, "version" => &latest }),
                ),
                version: Some(latest),
            },
            None => Ps3UpdateResult {
                outcome: Ps3UpdateResultOutcome::NoUpdates,
                version: None,
                message: t_main(
                    "mainEmulation.ps3.noUpdates",
                    Some(&translate_vars! { "title" => &title }),
                ),
            },
        }
    }

    /// One game at a time, in the order asked (the TS promise chain `queue`).
    async fn serial(self: &Arc<Self>, game: &Game, manual: bool) -> Ps3UpdateResult {
        let _turn = self.queue.lock().await;
        self.update_game(game, manual).await
    }

    /// The automatic pass: every PS3 game not checked in the last day (only `only` when given), one after another.
    async fn pass(self: Arc<Self>, only: Option<HashSet<String>>) {
        let deps = &self.deps;
        if self.disposed()
            || !(deps.auto_update)()
            || !deps.is_online.as_ref().is_none_or(|is_online| is_online())
        {
            return;
        }
        // Not while a game is being played: the next pass (or a later kick) does it.
        if self.game_running() {
            return;
        }
        for game in self.ps3_games() {
            if let Some(only) = &only {
                if !only.contains(&game.id) {
                    // Not asked about in this pass, but already known: not "new" for a later kick.
                    self.seen.lock().insert(game.id.clone());
                    continue;
                }
            }
            // Stopped part-way (a game started, automatic updates turned off): the games not reached stay "new",
            // so a later kick still checks them.
            if self.disposed() || !(deps.auto_update)() || self.game_running() {
                return;
            }
            self.seen.lock().insert(game.id.clone());
            // PORT-NOTE: update_game reports every failure in its result; what the TS caught here is a panic.
            if let Err(panic) = catch_panic_async(self.serial(&game, false)).await {
                deps.log.warn(format!(
                    "{}: PS3 update check failed: {}",
                    game.title,
                    playout_shared::panics::panic_text(&*panic)
                ));
            }
        }
        if only.is_none() {
            self.passed.store(true, Ordering::SeqCst);
        }
    }
}

pub struct Ps3UpdateService {
    inner: Arc<Inner>,
}

impl Ps3UpdateService {
    /// The game menu's "Update PS3 game": check now and install what is missing. The work is a task of its own (a
    /// promise runs whoever waits for it): a caller that goes away never leaves a package half installed, nor lets
    /// the next game start while RPCS3 still installs this one.
    pub async fn update_ps3_game(&self, game_id: &str) -> Ps3UpdateResult {
        let game = self.inner.deps.library.get_game(game_id).filter(|game| {
            matches!(&game.launch, LaunchSpec::Emulator { system_id, .. } if system_id == "ps3")
                && game.remote.is_none()
        });
        let Some(game) = game else {
            return failed(None, t_main("mainEmulation.ps3.notPs3Game", None));
        };
        let inner = Arc::clone(&self.inner);
        let job = async move { inner.serial(&game, true).await };
        let Some(runtime) = self.inner.runtime() else {
            return job.await;
        };
        match crate::main_process::spawn_awaited_on(&runtime, job).await {
            Ok(result) => result,
            Err(err) => failed(None, err.to_string()),
        }
    }

    /// Schedules the automatic pass. Needs a tokio runtime (the timers are its tasks; they never keep PlayOut from
    /// closing).
    pub fn start(&self) {
        let inner = &self.inner;
        if inner.disposed() {
            return;
        }
        let Some(runtime) = inner.runtime() else {
            return;
        };
        let start_delay = Duration::from_millis(inner.deps.start_delay_ms.unwrap_or(90_000));
        let every = Duration::from_millis(inner.deps.every_ms.unwrap_or(12 * 60 * 60 * 1000));
        let task = {
            let inner = Arc::clone(inner);
            runtime.spawn(async move {
                tokio::time::sleep(start_delay).await;
                inner.first_fired.store(true, Ordering::SeqCst);
                // Each pass is a task of its own: dispose stops the timer, never a pass half-way through a game.
                tokio::spawn(Arc::clone(&inner).pass(None));
                loop {
                    tokio::time::sleep(every).await;
                    tokio::spawn(Arc::clone(&inner).pass(None));
                }
            })
        };
        inner.timers.lock().push(task.abort_handle());
        // Disposed meanwhile (another thread): the timer just made must not outlive it.
        if inner.disposed() {
            task.abort();
        }
    }

    /// The library changed: newly added PS3 games are checked soon (when automatic updates are on).
    pub fn kick(&self) {
        let inner = &self.inner;
        // Before the first pass every game would look new: the first pass checks them all anyway.
        if inner.disposed() || !inner.first_fired.load(Ordering::SeqCst) {
            return;
        }
        let Some(runtime) = inner.runtime() else {
            return;
        };
        let debounce = Duration::from_millis(inner.deps.kick_debounce_ms.unwrap_or(10_000));
        let mut kick_timer = inner.kick_timer.lock();
        if let Some(timer) = kick_timer.take() {
            timer.abort();
        }
        let task = {
            let inner = Arc::clone(inner);
            runtime.spawn(async move {
                tokio::time::sleep(debounce).await;
                if inner.disposed() {
                    return;
                }
                // No pass has gone through the library yet (automatic updates were off, or a game was running): a
                // full one.
                if !inner.passed.load(Ordering::SeqCst) {
                    tokio::spawn(Arc::clone(&inner).pass(None));
                    return;
                }
                let added: HashSet<String> = {
                    let seen = inner.seen.lock();
                    inner
                        .ps3_games()
                        .into_iter()
                        .map(|g| g.id)
                        .filter(|id| !seen.contains(id))
                        .collect()
                };
                if !added.is_empty() {
                    tokio::spawn(Arc::clone(&inner).pass(Some(added)));
                }
            })
        };
        *kick_timer = Some(task.abort_handle());
    }

    pub fn dispose(&self) {
        let inner = &self.inner;
        inner.disposed.store(true, Ordering::SeqCst);
        inner.controller.cancel();
        for timer in inner.timers.lock().drain(..) {
            timer.abort();
        }
        if let Some(timer) = inner.kick_timer.lock().take() {
            timer.abort();
        }
    }
}

pub fn create_ps3_update_service(deps: Ps3UpdateServiceDeps) -> Ps3UpdateService {
    Ps3UpdateService {
        inner: Arc::new(Inner {
            deps,
            made_in: Handle::try_current().ok(),
            controller: CancellationToken::new(),
            disposed: AtomicBool::new(false),
            queue: tokio::sync::Mutex::new(()),
            checked_at: Mutex::new(HashMap::new()),
            timers: Mutex::new(Vec::new()),
            kick_timer: Mutex::new(None),
            seen: Mutex::new(HashSet::new()),
            passed: AtomicBool::new(false),
            first_fired: AtomicBool::new(false),
        }),
    }
}
