//! upgrade_status: what each upgrade can do for a game now.

use std::collections::HashMap;
use std::fmt::Display;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::anyhow;
use futures::FutureExt;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::Value;

use playout_shared::types::{Game, SourceId};
use playout_shared::upgrades::{
    CompressAlgorithm, CompressState, CompressStateState, DllUpgradeState, Dlss5State, GpuInfo,
    GpuInfoVendor, OptiScalerState, ShaderState, UpgradeRisk, UpgradeStatus,
};

use super::facts::{in_js_key_order, Measure, Savings};
use super::lookup::{guarded, race_timeout, start_shared, SharedWork};
use super::modules::Work;
use super::{
    anti_cheat_unknown, can_update, dll_kind_summaries, file_exists, is_directory,
    not_opti_scalers, same_path, timeout, Inner, GPU_TIMEOUT_MS, MEASURE_MAX_AGE_MS,
    MEASURE_TIMEOUT_MS, QUICK_PS_TIMEOUT_MS, WALK_MAX_AGE_MS,
};
use crate::i18n::t_main;
use crate::scrapers::steam_store::steam_app_id_of;
use crate::upgrades::aio::AIO_FOLDER;
use crate::upgrades::anticheat::{game_risk_tags, AntiCheatScan, AntiCheatScanError};
use crate::upgrades::compress::{
    measure_folder_script, parse_compact_database, parse_folder_measure, parse_volume_info,
    volume_info_script, UnavailableDeps,
};
use crate::upgrades::dlls::compare_versions;
use crate::upgrades::gpu::{parse_video_controllers, primary_gpu, VIDEO_CONTROLLER_SCRIPT};
use crate::upgrades::scskiller::{scs_killer_exe, SCSKILLER_FOLDER};
use crate::util::fs::list_dir;

/// CompactGUI's database as savings per Steam app id. The menu compresses with XPRESS8K: its own results first, any
/// algorithm's for games without them.
pub(super) fn savings_of(text: &str) -> anyhow::Result<Savings> {
    let mut out: Savings = parse_compact_database(text, None).into_iter().collect();
    if out.is_empty() {
        return Err(anyhow!("CompactGUI's database could not be read"));
    }
    out.extend(parse_compact_database(
        text,
        Some(CompressAlgorithm::Xpress8k),
    ));
    Ok(in_js_key_order(out))
}

static AIO_EXE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)^DLSS-AiO-Swapper-([0-9.]+)-portable\.exe$").expect("static regex")
});

// --- The status's folder walks (upscaler files, anti-cheat, OptiScaler's manifests), kept per game ---
// A walk of a huge game can take long: upgrade_status waits for one at most `scan_wait`, then answers with the last
// result (or none) while the walk goes on and keeps its result for the next opening. Results are kept for a few minutes
// per game and folder, and dropped when an action starts or ends on the game (it may have changed files).

/// Bumped per game by forget_walks: a walk started before is not kept when it ends.
#[derive(Default)]
pub(super) struct WalkGenerations(Mutex<HashMap<String, u64>>);

impl WalkGenerations {
    fn of(&self, game_id: &str) -> u64 {
        self.0.lock().get(game_id).copied().unwrap_or(0)
    }

    fn bump(&self, game_id: &str) {
        *self.0.lock().entry(game_id.to_string()).or_default() += 1;
    }
}

struct WalkResult<T> {
    value: T,
    dir: String,
    gen: u64,
    at: i64,
}

/// A walk's answer, or its error (shared by everyone waiting for it).
type WalkOutcome<T> = Result<T, Arc<anyhow::Error>>;

struct RunningWalk<T> {
    id: u64,
    dir: String,
    gen: u64,
    work: SharedWork<WalkOutcome<T>>,
}

struct WalkState<T> {
    next: u64,
    results: HashMap<String, WalkResult<T>>,
    running: HashMap<String, RunningWalk<T>>,
}

/// One part of the status read by walking the game's folder: its results and running walks, per game.
///
/// PORT-NOTE: TS kept every part in one map of `unknown`, by game and part.
pub(super) struct WalkCache<T> {
    part: &'static str,
    state: Arc<Mutex<WalkState<T>>>,
}

impl<T: Clone + Send + Sync + 'static> WalkCache<T> {
    pub(super) fn new(part: &'static str) -> Self {
        WalkCache {
            part,
            state: Arc::new(Mutex::new(WalkState {
                next: 0,
                results: HashMap::new(),
                running: HashMap::new(),
            })),
        }
    }

    fn forget(&self, game_id: &str) {
        self.state.lock().results.remove(game_id);
    }
}

/// `work`'s value; a part of the status that failed is logged and left at its "nothing known" value.
async fn safe<T, E: Display>(
    inner: &Inner,
    what: &str,
    work: impl Future<Output = Result<T, E>>,
    fallback: T,
) -> T {
    match work.await {
        Ok(value) => value,
        Err(err) => {
            inner.log.warn(format!("{what}: {err}"));
            fallback
        }
    }
}

/// The anti-cheat names a scan's result shows (an incomplete scan that found nothing proves nothing: unknown).
fn anti_cheat_of(scan: AntiCheatScan) -> Vec<String> {
    if !scan.complete && scan.names.is_empty() {
        vec![anti_cheat_unknown()]
    } else {
        scan.names
    }
}

pub(super) fn dlss5_unavailable(gpu: Option<&GpuInfo>) -> Option<String> {
    match gpu {
        Some(gpu) if gpu.vendor == GpuInfoVendor::Nvidia && gpu.rtx_series.is_some() => None,
        Some(_) => Some(t_main("mainUpgrades.gpu.needsRtx", None)),
        None => Some(t_main("mainUpgrades.gpu.notDetected", None)),
    }
}

pub(super) fn is_intel(gpu: Option<&GpuInfo>) -> bool {
    gpu.is_some_and(|gpu| gpu.vendor == GpuInfoVendor::Intel)
}

/// Only Intel graphics turn precompiling off. What SCSKiller last said it could not do for the game is a note, not a
/// lock: a later scan of SCSKiller's, a driver update or a recording can change it, so the player can always try
/// again.
fn shaders_unavailable(gpu: Option<&GpuInfo>) -> Option<String> {
    is_intel(gpu).then(|| t_main("mainUpgrades.gpu.notIntel", None))
}

pub(super) fn steam_app_id(game: &Game) -> Option<String> {
    if game.source != SourceId::Steam {
        return None;
    }
    steam_app_id_of(game).map(|id| id.to_string())
}

/// The game's install folder, when it has one.
pub(super) fn install_dir_of(game: &Game) -> Option<&str> {
    game.install_dir.as_deref().filter(|dir| !dir.is_empty())
}

impl Inner {
    // --- The graphics card (once per app run) ---

    pub(super) async fn detect_gpu(self: &Arc<Self>) -> Option<GpuInfo> {
        let work = {
            let mut kept = self.gpu.lock();
            match &*kept {
                Some(work) => work.clone(),
                None => {
                    let inner = self.clone();
                    // It cannot end before it is kept: a failure needs the lock held here to forget it.
                    let work = start_shared(
                        async move {
                            match guarded(inner.read_gpu()).await {
                                Ok(gpu) => gpu,
                                Err(err) => {
                                    inner.log.warn(format!(
                                        "the graphics card could not be detected: {err}"
                                    ));
                                    // Tried again at the next status.
                                    *inner.gpu.lock() = None;
                                    None
                                }
                            }
                        },
                        None,
                    );
                    *kept = Some(work.clone());
                    work
                }
            }
        };
        work.await
    }

    async fn read_gpu(&self) -> anyhow::Result<Option<GpuInfo>> {
        let out = self
            .powershell
            .run(VIDEO_CONTROLLER_SCRIPT, timeout(GPU_TIMEOUT_MS))
            .await?;
        let json = match out {
            Value::String(text) => text,
            Value::Null => "[]".to_string(),
            other => other.to_string(),
        };
        // The exact list parse_video_controllers returns goes to primary_gpu (its ranking hints live on it).
        let gpu = primary_gpu(&parse_video_controllers(&json)).cloned();
        self.log.info(match &gpu {
            Some(gpu) => format!("graphics card: {} ({})", gpu.name, gpu.vendor),
            None => "graphics card: none found".to_string(),
        });
        Ok(gpu)
    }

    // --- PowerShell-backed checks ---

    pub(super) async fn unavailable_to_compress(
        &self,
        dir: &str,
    ) -> anyhow::Result<Option<String>> {
        let ps = self.powershell.clone();
        let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let windows_dir = env("SystemRoot")
            .or_else(|| env("windir"))
            .unwrap_or_else(|| r"C:\Windows".to_string());
        let deps = UnavailableDeps {
            volume_info: Arc::new(move |dir: &Path| {
                let ps = ps.clone();
                let script = volume_info_script(dir);
                async move {
                    let out = ps.run(&script, timeout(QUICK_PS_TIMEOUT_MS)).await?;
                    Ok(parse_volume_info(&out))
                }
                .boxed()
            }),
            windows_dir: Some(PathBuf::from(windows_dir)),
            io: None,
        };
        (self.m.compress_unavailable)(Path::new(dir), deps).await
    }

    /// Measures a game folder now (one PowerShell walk) and keeps the result; None when it fails.
    async fn measure_now(&self, game_id: &str, dir: &str, gen: u64) -> Option<Measure> {
        let compressed_at = self.facts_of(game_id).await.compressed_at;
        let measured = guarded(async {
            let script = measure_folder_script(Path::new(dir), compressed_at);
            let out = self
                .measure_ps
                .run(&script, timeout(MEASURE_TIMEOUT_MS))
                .await?;
            let parsed = parse_folder_measure(&out)
                .ok_or_else(|| anyhow!("the measure gave no usable answer"))?;
            Ok(Measure {
                dir: dir.to_string(),
                size: parsed.size,
                on_disk: parsed.on_disk,
                state: parsed.state,
                at: self.now(),
            })
        })
        .await;
        match measured {
            Ok(measure) => {
                self.load_facts().await;
                // An outdated measure writes nothing.
                if self.measure_gen(game_id) == gen {
                    let keep = measure.clone();
                    // Looked at again while the facts are held: a compression starting now forgets the measure after
                    // this.
                    self.store.mutate(|d| {
                        if self.measure_gen(game_id) == gen {
                            d.games.entry(game_id.to_string()).or_default().measure = Some(keep);
                        }
                    });
                }
                Some(measure)
            }
            Err(err) => {
                self.log
                    .warn(format!("{dir}: could not be measured: {err}"));
                None
            }
        }
    }

    fn measure_gen(&self, game_id: &str) -> u64 {
        let measures = self.measures.lock();
        measures.generation.get(game_id).copied().unwrap_or(0)
    }

    /// Starts a measure as the game's running one; with `after_running`, once any measure running now has ended.
    /// Otherwise a measure already running is shared.
    fn start_measure(
        self: &Arc<Self>,
        game_id: &str,
        dir: &str,
        after_running: bool,
    ) -> SharedWork<Option<Measure>> {
        // Held until the measure is kept: it cannot end (and take itself off) before.
        let mut measures = self.measures.lock();
        let running = measures.running.get(game_id).map(|(_, work)| work.clone());
        let after = match running {
            Some(work) if !after_running => return work,
            running => running,
        };
        let gen = measures.generation.get(game_id).copied().unwrap_or(0);
        measures.next += 1;
        let id = measures.next;
        let inner = self.clone();
        let (game, dir) = (game_id.to_string(), dir.to_string());
        let work = start_shared(
            async move {
                if let Some(after) = after {
                    after.await;
                }
                let measure = inner.measure_now(&game, &dir, gen).await;
                let mut measures = inner.measures.lock();
                if measures
                    .running
                    .get(&game)
                    .is_some_and(|(kept, _)| *kept == id)
                {
                    measures.running.remove(&game);
                }
                measure
            },
            None,
        );
        measures
            .running
            .insert(game_id.to_string(), (id, work.clone()));
        work
    }

    /// One measure per game at a time; later callers share it.
    fn measure(self: &Arc<Self>, game_id: &str, dir: &str) -> SharedWork<Option<Measure>> {
        self.start_measure(game_id, dir, false)
    }

    /// A compress or uncompress is about to change the game's files: a measure running now (started before) is not
    /// kept when it ends, so numbers read part way through are never saved as the folder's state.
    pub(super) fn folder_changing(&self, game_id: &str) {
        let mut measures = self.measures.lock();
        *measures.generation.entry(game_id.to_string()).or_default() += 1;
    }

    /// After a compress or uncompress ended in any way (done, failed or stopped): the kept measure no longer tells the
    /// folder's state, so it is dropped (the next status measures again) and a fresh measure starts, after any measure
    /// already running (whose answer is then not kept). Resolves once the kept measure is dropped, with the fresh
    /// measure still running (its handle is returned), so a caller can end its job without waiting for it.
    pub(super) async fn remeasure(
        self: &Arc<Self>,
        game_id: &str,
        dir: &str,
    ) -> SharedWork<Option<Measure>> {
        self.folder_changing(game_id);
        self.set_facts(game_id, |f| f.measure = None).await;
        self.start_measure(game_id, dir, true)
    }

    // --- DLSS AiO Swapper and SCSKiller already downloaded ---

    pub(super) async fn find_aio_exe(&self) -> anyhow::Result<Option<PathBuf>> {
        let dir = self.upgrades_dir().await?.join(AIO_FOLDER);
        // An unreadable (or missing) folder lists as empty.
        let mut exes: Vec<(String, String)> = list_dir(&dir)
            .await
            .into_iter()
            .filter_map(|entry| {
                let version = AIO_EXE.captures(&entry.name)?[1].to_string();
                Some((entry.name, version))
            })
            .collect();
        exes.sort_by(|a, b| compare_versions(&b.1, &a.1).cmp(&0));
        for (name, _) in exes {
            let exe = dir.join(name);
            if file_exists(&exe).await {
                return Ok(Some(exe));
            }
        }
        Ok(None)
    }

    pub(super) async fn find_scs_killer_exe(&self) -> anyhow::Result<Option<PathBuf>> {
        let exe = scs_killer_exe(self.upgrades_dir().await?.join(SCSKILLER_FOLDER));
        Ok(file_exists(&exe).await.then_some(exe))
    }

    // --- Status ---

    /// Why upgrades cannot be used for the game at all (the running game included), else None.
    pub(super) async fn blocked_reason(&self, game: &Game) -> Option<String> {
        if game.remote.is_some() {
            return Some(t_main("mainUpgrades.blocked.otherPc", None));
        }
        if game.source == SourceId::Rom {
            return Some(t_main("mainUpgrades.blocked.notPcGame", None));
        }
        let Some(dir) = install_dir_of(game).filter(|_| game.installed) else {
            return Some(t_main("mainUpgrades.blocked.notInstalled", None));
        };
        if !is_directory(Path::new(dir)).await {
            return Some(t_main("mainUpgrades.blocked.folderMissing", None));
        }
        if (self.is_game_running)(&game.id) {
            return Some(t_main("mainUpgrades.blocked.closeGame", None));
        }
        None
    }

    pub(super) fn forget_walks(&self, game_id: &str) {
        self.walk_gen.bump(game_id);
        self.anti_cheat_walks.forget(game_id);
        self.dll_walks.forget(game_id);
        self.opti_install_walks.forget(game_id);
        self.opti_files_walks.forget(game_id);
    }

    /// One folder walk of the status: the kept result when it is recent, else the walk (shared with a caller already
    /// waiting for it) for at most `scan_wait`; the last result of this folder (or None) when the walk takes longer. A
    /// failed walk is an error (the caller decides what that means).
    async fn walk<T: Clone + Send + Sync + 'static>(
        self: &Arc<Self>,
        cache: &WalkCache<T>,
        game_id: &str,
        dir: &str,
        load: impl FnOnce() -> Work<T>,
    ) -> Result<Option<T>, Arc<anyhow::Error>> {
        let (work, last) = {
            // Held until the walk is kept: it cannot end (and take itself off) before.
            let mut state = cache.state.lock();
            let gen = self.walk_gen.of(game_id);
            let kept = state
                .results
                .get(game_id)
                .filter(|kept| kept.gen == gen && same_path(&kept.dir, dir));
            if let Some(kept) = kept {
                if self.now() - kept.at < WALK_MAX_AGE_MS {
                    return Ok(Some(kept.value.clone()));
                }
            }
            let last = kept.map(|kept| kept.value.clone());
            let running = state
                .running
                .get(game_id)
                .filter(|r| r.gen == gen && same_path(&r.dir, dir))
                .map(|r| r.work.clone());
            let work = match running {
                Some(work) => work,
                None => {
                    state.next += 1;
                    let id = state.next;
                    let work = self.start_walk(cache, id, game_id, dir, gen, load());
                    state.running.insert(
                        game_id.to_string(),
                        RunningWalk {
                            id,
                            dir: dir.to_string(),
                            gen,
                            work: work.clone(),
                        },
                    );
                    work
                }
            };
            (work, last)
        };
        match tokio::time::timeout(Duration::from_millis(self.scan_wait), work).await {
            Ok(outcome) => outcome.map(Some),
            Err(_) => {
                self.log.info(format!(
                    "{dir}: {} takes long; showing the last result meanwhile",
                    cache.part
                ));
                Ok(last)
            }
        }
    }

    /// Runs a walk on its own; when it ends its result is kept (unless forget_walks came in between).
    fn start_walk<T: Clone + Send + Sync + 'static>(
        self: &Arc<Self>,
        cache: &WalkCache<T>,
        id: u64,
        game_id: &str,
        dir: &str,
        gen: u64,
        load: Work<T>,
    ) -> SharedWork<WalkOutcome<T>> {
        let (inner, state) = (self.clone(), cache.state.clone());
        let (game_id, dir) = (game_id.to_string(), dir.to_string());
        start_shared(
            async move {
                let outcome = guarded(load).await.map_err(Arc::new);
                let mut state = state.lock();
                if let (Ok(value), true) = (&outcome, inner.walk_gen.of(&game_id) == gen) {
                    let result = WalkResult {
                        value: value.clone(),
                        dir,
                        gen,
                        at: inner.now(),
                    };
                    state.results.insert(game_id.clone(), result);
                }
                if state.running.get(&game_id).is_some_and(|r| r.id == id) {
                    state.running.remove(&game_id);
                }
                outcome
            },
            Err(Arc::new(anyhow!("PlayOut is closing"))),
        )
    }

    async fn risk_of(self: &Arc<Self>, game: &Game, dir: &str) -> UpgradeRisk {
        let scan = self
            .walk(&self.anti_cheat_walks, &game.id, dir, || {
                (self.m.scan_anti_cheat)(Path::new(dir))
            })
            .await;
        let anti_cheat = match scan {
            Ok(Some(scan)) => anti_cheat_of(scan),
            // Not checked in time and never checked before: unknown, so the warning still shows.
            Ok(None) => vec![anti_cheat_unknown()],
            Err(err) => {
                if err.downcast_ref::<AntiCheatScanError>().is_none() {
                    self.log.warn(format!("{dir}: anti-cheat scan: {err}"));
                }
                vec![anti_cheat_unknown()]
            }
        };
        UpgradeRisk {
            tags: game_risk_tags(game),
            anti_cheat,
        }
    }

    fn empty_status(&self, game: &Game, gpu: Option<GpuInfo>, blocked: String) -> UpgradeStatus {
        UpgradeStatus {
            game_id: game.id.clone(),
            gpu,
            risk: UpgradeRisk {
                tags: game_risk_tags(game),
                anti_cheat: Vec::new(),
            },
            blocked: Some(blocked.clone()),
            dlls: DllUpgradeState::default(),
            dlss5: Dlss5State {
                unavailable: Some(blocked.clone()),
                app_ready: false,
            },
            shaders: ShaderState {
                unavailable: Some(blocked.clone()),
                ..ShaderState::default()
            },
            optiscaler: OptiScalerState::default(),
            compress: CompressState {
                state: CompressStateState::None,
                size: None,
                on_disk: None,
                estimated_saving: None,
                unavailable: Some(blocked),
            },
            busy: self.busy_for(&game.id),
            scanning: false,
        }
    }

    pub(super) async fn status_of(
        self: &Arc<Self>,
        game: &Game,
        fresh_measure: bool,
    ) -> UpgradeStatus {
        let gpu = self.detect_gpu().await;
        let blocked = self.blocked_reason(game).await;
        // A running game still shows what it has; anything else that blocks shows nothing more.
        if let Some(blocked) = &blocked {
            // PORT-NOTE: a running game without an install folder (another PC's) had none to read in TS either, and
            // failed on it; it shows why it is blocked.
            if !(self.is_game_running)(&game.id) || install_dir_of(game).is_none() {
                return self.empty_status(game, gpu, blocked.clone());
            }
        }
        let dir = install_dir_of(game).unwrap_or_default();
        let facts = self.facts_of(&game.id).await;
        let app_id = steam_app_id(game);
        // Read only now: an action may have started or ended while the graphics card was read. One that started must
        // not have its changing folder measured; one that ended must not leave the menu busy.
        let busy = self.busy_for(&game.id);

        let measured = async {
            // A measure from before the last compression does not tell its state.
            let last = facts.measure.clone().filter(|measure| {
                same_path(&measure.dir, dir) && measure.at >= facts.compressed_at.unwrap_or(0)
            });
            // While an action runs on the game its folder is changing: the action measures it when it ends.
            if busy.is_some() {
                return last;
            }
            // A measure of the folder as it is now, however long it takes (one already running is shared).
            if fresh_measure {
                return self.measure(&game.id, dir).await;
            }
            if let Some(last) = &last {
                if self.now() - last.at < MEASURE_MAX_AGE_MS {
                    return Some(last.clone());
                }
            }
            race_timeout(self.measure(&game.id, dir), self.measure_wait, None)
                .await
                .or(last)
        };
        let folder = Path::new(dir);
        let (
            risk,
            found,
            installed,
            opti_files,
            compress_blocked,
            vendor,
            opti,
            savings,
            measure,
            aio_exe,
        ) = tokio::join!(
            self.risk_of(game, dir),
            // None: a walk that has not answered yet (no earlier result). The rows it feeds wait (`scanning`).
            safe(
                self,
                "upscaler files",
                self.walk(&self.dll_walks, &game.id, dir, || (self.m.scan_dlls)(
                    folder
                )),
                Some(Vec::new()),
            ),
            safe(
                self,
                "OptiScaler",
                self.walk(&self.opti_install_walks, &game.id, dir, || {
                    (self.m.find_opti_scaler_install)(folder)
                }),
                Some(None),
            ),
            safe(
                self,
                "OptiScaler's files",
                self.walk(&self.opti_files_walks, &game.id, dir, || {
                    (self.m.opti_scaler_files)(folder)
                }),
                None,
            ),
            safe(
                self,
                "compression check",
                self.unavailable_to_compress(dir),
                None
            ),
            self.vendor_dlls.get(self.lookup_wait),
            self.optiscaler_release.get(self.lookup_wait),
            async {
                match &app_id {
                    Some(_) => self.compact_db().await.get(self.lookup_wait).await,
                    None => None,
                }
            },
            measured,
            safe(self, "DLSS AiO Swapper", self.find_aio_exe(), None),
        );

        let scanning = found.is_none() || installed.is_none();
        let found = found.unwrap_or_default();
        let vendor = vendor.map(|v| v.files).unwrap_or_default();
        let own = not_opti_scalers(&found, &opti_files.unwrap_or_default());
        let latest = found
            .iter()
            .map(|f| (f.kind, vendor.get(&f.kind).map(|v| v.version.clone())))
            .collect();
        let compressed = facts.compressed_at.is_some_and(|at| at != 0);
        UpgradeStatus {
            game_id: game.id.clone(),
            risk,
            blocked,
            dlls: DllUpgradeState {
                kinds: dll_kind_summaries(&found, &own, &vendor),
                latest,
                updatable: own.iter().any(|f| can_update(f, vendor.get(&f.kind))),
                restorable: found.iter().any(|f| f.swapped),
                found: found.iter().map(|f| f.dll.clone()).collect(),
            },
            dlss5: Dlss5State {
                unavailable: dlss5_unavailable(gpu.as_ref()),
                app_ready: aio_exe.is_some(),
            },
            shaders: ShaderState {
                unavailable: shaders_unavailable(gpu.as_ref()),
                compiled_at: facts.compiled_at,
                note: facts.shaders_unsupported,
            },
            optiscaler: OptiScalerState {
                installed: installed.flatten(),
                latest: opti.flatten().map(|release| release.version),
                has_inputs: !found.is_empty(),
            },
            compress: CompressState {
                state: match &measure {
                    Some(measure) => measure.state,
                    None if compressed => CompressStateState::Compressed,
                    None => CompressStateState::None,
                },
                size: measure
                    .as_ref()
                    .map(|measure| measure.size)
                    .or_else(|| game.install_size.as_ref().map(|size| size.bytes)),
                on_disk: measure.as_ref().map(|measure| measure.on_disk),
                estimated_saving: app_id
                    .and_then(|id| savings.as_ref().and_then(|all| all.get(&id).copied())),
                unavailable: compress_blocked,
            },
            gpu,
            busy,
            scanning,
        }
    }
}
