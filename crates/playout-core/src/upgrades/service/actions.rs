//! run_upgrade: the actions, and the job around one.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;

use playout_shared::translate_vars;
use playout_shared::types::Game;
use playout_shared::upgrades::{
    upgrade_of, CompressAlgorithm, GpuInfoVendor, UpgradeAction, UpgradeId, UpgradeProgress,
    UpgradeProgressState, UpscalerDllKind,
};

use super::status::{dlss5_unavailable, install_dir_of, is_intel, steam_app_id};
use super::{
    can_update, display_version, dll_name, format_size, not_opti_scalers, same_path, Inner,
    PROGRESS_THROTTLE_MS,
};
use crate::emulator_setup::types::ResolvedDownload;
use crate::i18n::t_main;
use crate::main_process::catch_panic_async;
use crate::upgrades::aio::{EnsureAioSwapperDeps, OpenAioSwapperDeps};
use crate::upgrades::compress::{
    CompactDeps, CompressFolderOptions, CompressOutcome, CompressProgress, CompressProgressReport,
    UncompressFolderOptions,
};
use crate::upgrades::dlls::{DllReplacement, VendorDllDeps};
use crate::upgrades::optiscaler::{
    EnsureOptiScalerDeps, InstallOptiScalerOptions, OptiScalerDownload,
};
use crate::upgrades::scskiller::{
    scs_killer_data_dir, CompileShadersDeps, EnsureScsKillerDeps, ShaderProgress, ShaderTarget,
};

/// A finished action: whether it worked and the one line for the player.
struct Outcome {
    ok: bool,
    message: String,
}

impl Outcome {
    fn done(message: String) -> Self {
        Outcome { ok: true, message }
    }

    fn failed(message: String) -> Self {
        Outcome { ok: false, message }
    }
}

impl From<CompressOutcome> for Outcome {
    fn from(result: CompressOutcome) -> Self {
        Outcome {
            ok: result.ok,
            message: result.message,
        }
    }
}

/// The error inside an action when the player stopped it.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Stopped(String);

fn stopped(key: &str) -> anyhow::Error {
    Stopped(t_main(key, None)).into()
}

fn check_stop(signal: &CancellationToken) -> anyhow::Result<()> {
    if signal.is_cancelled() {
        return Err(stopped("mainUpgrades.stopped"));
    }
    Ok(())
}

/// Tells the menu how far a running action is.
///
/// Running lines are sent at most every PROGRESS_THROTTLE_MS; one held back is sent when that time is up (or before the
/// final line), so the last running line always reaches the menu even when the action then pauses.
#[derive(Clone)]
struct Reporter {
    inner: Arc<Inner>,
    game_id: String,
    upgrade: UpgradeId,
    signal: CancellationToken,
    /// Held while a line is sent, so the lines of two threads (the action, the timer) go out in order.
    state: Arc<Mutex<ReporterState>>,
}

#[derive(Default)]
struct ReporterState {
    last_emit: i64,
    held: Option<(Option<f64>, String)>,
    timer: Option<AbortHandle>,
}

impl Reporter {
    fn send(&self, state: &mut ReporterState, progress: Option<f64>, message: String) {
        if let Some(timer) = state.timer.take() {
            timer.abort();
        }
        state.held = None;
        state.last_emit = self.inner.now();
        self.inner.emit(UpgradeProgress {
            game_id: self.game_id.clone(),
            upgrade: self.upgrade,
            state: UpgradeProgressState::Running,
            progress,
            message,
        });
    }

    fn flush_held(&self, state: &mut ReporterState) {
        if let Some((progress, message)) = state.held.take() {
            self.send(state, progress, message);
        }
    }

    fn report(&self, progress: Option<f64>, message: String) {
        if self.signal.is_cancelled() {
            return;
        }
        let mut state = self.state.lock();
        let wait = PROGRESS_THROTTLE_MS - (self.inner.now() - state.last_emit);
        if wait <= 0 || progress.is_none_or(|p| p >= 1.0) {
            self.send(&mut state, progress, message);
            return;
        }
        state.held = Some((progress, message));
        if state.timer.is_none() {
            let reporter = self.clone();
            let delay = Duration::from_millis(wait.unsigned_abs());
            let timer = tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let mut state = reporter.state.lock();
                // A line sent meanwhile left nothing held (and may have armed no other timer): nothing to do then.
                if !reporter.signal.is_cancelled() && state.held.is_some() {
                    // This task is the timer: it ends by itself.
                    state.timer = None;
                    reporter.flush_held(&mut state);
                }
            });
            state.timer = Some(timer.abort_handle());
        }
    }

    /// The action ended: a running line held back by the throttle goes out before the final one (unless the player
    /// stopped it).
    fn finish(&self) {
        let mut state = self.state.lock();
        if !self.signal.is_cancelled() {
            self.flush_held(&mut state);
        }
        state.held = None;
        if let Some(timer) = state.timer.take() {
            timer.abort();
        }
    }

    /// A line without a translation of its own values.
    fn say(&self, progress: Option<f64>, key: &str) {
        self.report(progress, t_main(key, None));
    }
}

/// One action on one game: everything its steps need.
struct Action {
    inner: Arc<Inner>,
    game: Game,
    /// The game's install folder.
    dir: String,
    report: Reporter,
    signal: CancellationToken,
}

impl Inner {
    /// Runs an action whose job is already kept in `jobs`; `done` is cancelled once it has ended.
    pub(super) fn start_job(
        self: &Arc<Self>,
        game: &Game,
        action: UpgradeAction,
        signal: CancellationToken,
        done: CancellationToken,
    ) {
        let kind = action.kind();
        self.log.info(match action {
            UpgradeAction::Compress { algorithm } => {
                format!("{}: {kind} ({algorithm})", game.title)
            }
            _ => format!("{}: {kind}", game.title),
        });
        let upgrade = upgrade_of(&action);
        self.emit(UpgradeProgress {
            game_id: game.id.clone(),
            upgrade,
            state: UpgradeProgressState::Running,
            progress: None,
            message: t_main("mainUpgrades.starting", None),
        });
        let report = Reporter {
            inner: self.clone(),
            game_id: game.id.clone(),
            upgrade,
            signal: signal.clone(),
            state: Arc::new(Mutex::new(ReporterState {
                last_emit: self.now(),
                ..ReporterState::default()
            })),
        };
        // The action may change the files the status's folder walks read: they are walked again afterwards.
        self.forget_walks(&game.id);
        let inner = self.clone();
        let run = Action {
            inner: self.clone(),
            game: game.clone(),
            dir: install_dir_of(game).unwrap_or_default().to_string(),
            report: report.clone(),
            signal,
        };
        tokio::spawn(async move {
            // Whatever happens below, whoever waits for the job's end is told.
            let _done = done.drop_guard();
            let title = run.game.title.clone();
            let game_id = run.game.id.clone();
            let ended = catch_panic_async(run.perform(action))
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("")));
            let outcome = ended.unwrap_or_else(|err| {
                let text = err.to_string();
                if err.downcast_ref::<Stopped>().is_some() {
                    return Outcome::failed(text);
                }
                inner.log.warn(format!("{title}: {kind} failed: {text}"));
                Outcome::failed(if text.is_empty() {
                    t_main("mainUpgrades.failed", None)
                } else {
                    text
                })
            });
            report.finish();
            inner.forget_walks(&game_id);
            inner.jobs.lock().shift_remove(&game_id);
            inner
                .log
                .info(format!("{title}: {kind}: {}", outcome.message));
            inner.emit(UpgradeProgress {
                game_id,
                upgrade,
                state: if outcome.ok {
                    UpgradeProgressState::Done
                } else {
                    UpgradeProgressState::Failed
                },
                progress: outcome.ok.then_some(1.0),
                message: outcome.message,
            });
        });
    }
}

type Download = Arc<
    dyn Fn(ResolvedDownload, &Path) -> BoxFuture<'static, anyhow::Result<PathBuf>> + Send + Sync,
>;
type Extract = Arc<dyn Fn(&Path, &Path) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

impl Action {
    async fn perform(&self, action: UpgradeAction) -> anyhow::Result<Outcome> {
        match action {
            UpgradeAction::DllsUpdate => self.update_dlls().await,
            UpgradeAction::DllsRestore => self.restore().await,
            UpgradeAction::Dlss5Open => self.open_dlss5().await,
            UpgradeAction::ShadersCompile => self.precompile().await,
            UpgradeAction::OptiscalerInstall => self.install_opti().await,
            UpgradeAction::OptiscalerRemove => self.remove_opti().await,
            UpgradeAction::Compress { algorithm } => self.compress_game(algorithm).await,
            UpgradeAction::Uncompress => self.uncompress_game().await,
        }
    }

    fn title(&self) -> &str {
        &self.game.title
    }

    fn folder(&self) -> &Path {
        Path::new(&self.dir)
    }

    /// `{ title: game.title }`'s line.
    fn titled(&self, key: &str) -> String {
        t_main(key, Some(&translate_vars! { "title" => self.title() }))
    }

    /// Downloads that stop with the action.
    fn downloader(&self) -> Download {
        let (download, signal) = (self.inner.http.download.clone(), self.signal.clone());
        Arc::new(move |d, dir: &Path| download(d, dir, Some(signal.clone())))
    }

    /// Unpacking with 7-Zip's extractor in the Upgrades folder's Tools.
    async fn extractor(&self) -> anyhow::Result<Extract> {
        let tools_dir = self.inner.upgrades_dir().await?.join("Tools");
        let extract = self.inner.archive.extract.clone();
        Ok(Arc::new(move |file: &Path, dest_dir: &Path| {
            extract(file, dest_dir, &tools_dir)
        }))
    }

    async fn update_dlls(&self) -> anyhow::Result<Outcome> {
        let (inner, m) = (&self.inner, &self.inner.m);
        self.report.say(None, "mainUpgrades.dlls.looking");
        let scanned = (m.scan_dlls)(self.folder()).await?;
        if scanned.is_empty() {
            return Ok(Outcome::failed(self.titled("mainUpgrades.dlls.none")));
        }
        // OptiScaler's files are its own to remove; when its manifests cannot be read the update stops (nothing
        // changed).
        let found = not_opti_scalers(&scanned, &(m.opti_scaler_files)(self.folder()).await?);
        self.report.say(None, "mainUpgrades.dlls.lookingUp");
        let Some(latest) = inner.vendor_dlls.current().await.map(|v| v.files) else {
            return Ok(Outcome::failed(t_main(
                "mainUpgrades.dlls.lookupFailed",
                None,
            )));
        };
        let kinds: IndexSet<UpscalerDllKind> = found
            .iter()
            .filter(|f| can_update(f, latest.get(&f.kind)))
            .map(|f| f.kind)
            .collect();
        if kinds.is_empty() {
            return Ok(Outcome::done(
                self.titled("mainUpgrades.dlls.alreadyNewest"),
            ));
        }
        let cache_dir = inner.upgrades_dir().await?.join("DLLs");
        let steps = (kinds.len() + 1) as f64;
        let mut files: IndexMap<UpscalerDllKind, DllReplacement> = IndexMap::new();
        for (i, kind) in kinds.iter().copied().enumerate() {
            check_stop(&self.signal)?;
            // Only kinds with a newest file are in the list.
            let Some(file) = latest.get(&kind) else {
                continue;
            };
            self.report.report(
                Some(i as f64 / steps),
                t_main(
                    "mainUpgrades.dlls.downloading",
                    Some(&translate_vars! {
                        "name" => dll_name(kind),
                        "version" => display_version(kind, &file.version),
                    }),
                ),
            );
            let deps = VendorDllDeps {
                download: self.downloader(),
                verify_signer: inner.verify_signer.clone(),
            };
            let path = (m.ensure_vendor_dll)(file, &cache_dir, deps).await?;
            let version = file.version.clone();
            files.insert(kind, DllReplacement { path, version });
        }
        check_stop(&self.signal)?;
        self.report.say(
            Some(kinds.len() as f64 / steps),
            "mainUpgrades.dlls.replacing",
        );
        let swapped = (m.swap_dlls)(self.folder(), &found, files.clone()).await?;
        let reason = swapped.skipped.first().map(|s| s.reason.as_str());
        if swapped.replaced.is_empty() {
            return Ok(Outcome::failed(match reason.filter(|r| !r.is_empty()) {
                Some(reason) => t_main(
                    "mainUpgrades.dlls.nothingReplacedWhy",
                    Some(&translate_vars! { "reason" => reason }),
                ),
                None => t_main("mainUpgrades.dlls.nothingReplaced", None),
            }));
        }
        let updated_at = inner.now_iso();
        inner
            .set_facts(&self.game.id, |f| f.dlls_updated_at = Some(updated_at))
            .await;
        let mut changes: IndexMap<UpscalerDllKind, String> = IndexMap::new();
        for rel in &swapped.replaced {
            let Some(f) = found.iter().find(|x| x.rel_path == *rel) else {
                continue;
            };
            let Some(file) = files.get(&f.kind) else {
                continue;
            };
            let (name, to) = (dll_name(f.kind), display_version(f.kind, &file.version));
            changes.entry(f.kind).or_insert_with(|| {
                match f.version.as_deref().filter(|v| !v.is_empty()) {
                    Some(from) => format!("{name} {} → {to}", display_version(f.kind, from)),
                    None => format!("{name} {to}"),
                }
            });
        }
        let mut vars = translate_vars! {
            "title" => self.title(),
            "changes" => changes.into_values().collect::<Vec<_>>().join(", "),
        };
        Ok(Outcome::done(match reason {
            Some(reason) => {
                vars.extend(translate_vars! {
                    "skipped" => swapped.skipped.len(),
                    "reason" => reason,
                });
                t_main("mainUpgrades.dlls.replacedSkipped", Some(&vars))
            }
            None => t_main("mainUpgrades.dlls.replaced", Some(&vars)),
        }))
    }

    async fn restore(&self) -> anyhow::Result<Outcome> {
        let m = &self.inner.m;
        self.report.say(None, "mainUpgrades.dlls.restoring");
        let found = (m.scan_dlls)(self.folder()).await?;
        let result = (m.restore_dlls)(self.folder(), &found).await?;
        let mut vars = translate_vars! {
            "title" => self.title(),
            "count" => result.restored.len(),
        };
        let Some(failure) = result.failed.first() else {
            return Ok(Outcome::done(t_main(
                "mainUpgrades.dlls.restored",
                Some(&vars),
            )));
        };
        let reason = failure.reason.as_str();
        if result.restored.is_empty() {
            return Ok(Outcome::failed(t_main(
                "mainUpgrades.dlls.restoreFailed",
                Some(&translate_vars! { "reason" => reason }),
            )));
        }
        vars.extend(translate_vars! {
            "failed" => result.failed.len(),
            "reason" => reason,
        });
        Ok(Outcome::done(t_main(
            "mainUpgrades.dlls.restoredSomeFailed",
            Some(&vars),
        )))
    }

    async fn open_dlss5(&self) -> anyhow::Result<Outcome> {
        let (inner, m) = (&self.inner, &self.inner.m);
        if let Some(unavailable) = dlss5_unavailable(inner.detect_gpu().await.as_ref()) {
            return Ok(Outcome::failed(t_main(
                "mainUpgrades.dlss5.unavailable",
                Some(&translate_vars! { "reason" => unavailable }),
            )));
        }
        let mut exe = inner.find_aio_exe().await?;
        self.report.say(None, "mainUpgrades.aio.lookingUp");
        let release = inner.aio_release.current().await.flatten();
        if let Some(release) = release {
            let have = exe.as_deref().map(|exe| file_name(exe).to_lowercase());
            if have != Some(release.file_name.to_lowercase()) {
                check_stop(&self.signal)?;
                self.report.report(
                    None,
                    t_main(
                        "mainUpgrades.aio.downloading",
                        Some(&translate_vars! { "version" => &release.version }),
                    ),
                );
                let ensured = async {
                    let deps = EnsureAioSwapperDeps {
                        download: self.downloader(),
                    };
                    (m.ensure_aio_swapper)(&release, inner.upgrades_dir().await?, deps).await
                }
                .await;
                match ensured {
                    Ok(path) => exe = Some(path),
                    Err(err) if exe.is_none() => return Err(err),
                    Err(err) => inner.log.warn(format!(
                        "DLSS AiO Swapper {}: {err}; opening the copy already here",
                        release.version
                    )),
                }
            }
        }
        let Some(exe) = exe else {
            return Ok(Outcome::failed(t_main(
                "mainUpgrades.aio.downloadFailed",
                None,
            )));
        };
        check_stop(&self.signal)?;
        let name = file_name(&exe);
        let deps = OpenAioSwapperDeps {
            spawn_detached: inner.spawn_detached.clone(),
            is_app_running: inner.is_process_running.clone().map(|is_running| {
                Arc::new(move || is_running(&name))
                    as Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>
            }),
            library_file: None,
        };
        (m.open_aio_swapper)(&exe, self.folder(), deps).await?;
        Ok(Outcome::done(self.titled("mainUpgrades.aio.opened")))
    }

    async fn precompile(&self) -> anyhow::Result<Outcome> {
        let (inner, m) = (&self.inner, &self.inner.m);
        if is_intel(inner.detect_gpu().await.as_ref()) {
            return Ok(Outcome::failed(t_main(
                "mainUpgrades.shaders.notIntel",
                None,
            )));
        }
        let mut exe = inner.find_scs_killer_exe().await?;
        self.report.say(None, "mainUpgrades.shaders.lookingUp");
        let release = inner.scs_killer_release.current().await.flatten();
        if let Some(release) = release {
            check_stop(&self.signal)?;
            self.report.report(
                None,
                if exe.is_some() {
                    t_main("mainUpgrades.shaders.gettingReady", None)
                } else {
                    t_main(
                        "mainUpgrades.shaders.downloading",
                        Some(&translate_vars! { "version" => &release.version }),
                    )
                },
            );
            let ensured = async {
                let deps = EnsureScsKillerDeps {
                    download: self.downloader(),
                    fetch_text: inner.http.fetch_text.clone(),
                    extract_zip: self.extractor().await?,
                    sha256: inner.sha256_file.clone(),
                };
                (m.ensure_scs_killer)(&release, inner.upgrades_dir().await?, deps).await
            }
            .await;
            match ensured {
                Ok(path) => exe = Some(path),
                Err(err) if exe.is_none() => return Err(err),
                Err(err) => inner.log.warn(format!(
                    "SCSKiller {}: {err}; using the copy already here",
                    release.version
                )),
            }
        }
        let Some(exe) = exe else {
            return Ok(Outcome::failed(t_main(
                "mainUpgrades.shaders.downloadFailed",
                None,
            )));
        };
        check_stop(&self.signal)?;
        (m.disable_recorder)(&scs_killer_data_dir(&exe)).await?;
        let target = ShaderTarget {
            steam_app_id: steam_app_id(&self.game),
            install_dir: self.folder().to_path_buf(),
            title: self.title().to_string(),
            exe_path: exe_path_of(&self.game).map(PathBuf::from),
        };
        let report = self.report.clone();
        let result = (m.compile_shaders)(
            &exe,
            target,
            Arc::new(move |p: ShaderProgress| report.report(p.progress, p.message)),
            self.signal.clone(),
            CompileShadersDeps {
                spawn: inner.spawn_tool.clone(),
                settings_io: None,
                kill_wait_ms: None,
            },
        )
        .await?;
        check_stop(&self.signal)?;
        if result.ok {
            let compiled_at = inner.now_iso();
            inner
                .set_facts(&self.game.id, |f| {
                    f.compiled_at = Some(compiled_at);
                    f.shaders_unsupported = None;
                })
                .await;
        } else if result.unsupported == Some(true) {
            let why = result.message.clone();
            inner
                .set_facts(&self.game.id, |f| f.shaders_unsupported = Some(why))
                .await;
        }
        Ok(Outcome {
            ok: result.ok,
            message: self.with_message("mainUpgrades.titled", &result.message),
        })
    }

    async fn install_opti(&self) -> anyhow::Result<Outcome> {
        let (inner, m) = (&self.inner, &self.inner.m);
        if (m.scan_dlls)(self.folder()).await?.is_empty() {
            return Ok(Outcome::failed(t_main(
                "mainUpgrades.opti.noUpscaler",
                None,
            )));
        }
        let Some(exe_dir) = (m.pick_exe_dir)(self.folder(), exe_path_of(&self.game)).await? else {
            return Ok(Outcome::failed(t_main("mainUpgrades.opti.noProgram", None)));
        };
        self.report.say(None, "mainUpgrades.opti.lookingUp");
        let Some(release) = inner.optiscaler_release.current().await.flatten() else {
            return Ok(Outcome::failed(t_main(
                "mainUpgrades.opti.lookupFailed",
                None,
            )));
        };
        check_stop(&self.signal)?;
        self.report.report(
            None,
            t_main(
                "mainUpgrades.opti.downloading",
                Some(&translate_vars! { "version" => &release.version }),
            ),
        );
        let cache_dir = inner.upgrades_dir().await?.join("OptiScaler");
        let (download, version) = (self.downloader(), release.version.clone());
        let verify_signer = inner.verify_signer.clone();
        let deps = EnsureOptiScalerDeps {
            download: Arc::new(move |file: OptiScalerDownload, into: &Path| {
                let d = ResolvedDownload {
                    version: version.clone(),
                    url: file.url,
                    file_name: file.file_name,
                    sha256: file.sha256.filter(|sha| !sha.is_empty()),
                    size: (file.size > 0).then_some(file.size),
                };
                download(d, into)
            }),
            extract7z: self.extractor().await?,
            verify_signer: Some(Arc::new(
                move |path: &Path, signer: &str, company: Option<&str>| {
                    verify_signer(path, signer, company).map(Ok).boxed()
                },
            )),
        };
        let package_dir = (m.ensure_opti_scaler)(&release, &cache_dir, deps).await?;
        check_stop(&self.signal)?;
        self.report.say(Some(0.8), "mainUpgrades.opti.installing");
        let gpu = inner.detect_gpu().await;
        let options = InstallOptiScalerOptions {
            gpu_vendor: gpu.map_or(GpuInfoVendor::Other, |gpu| gpu.vendor),
            version: release.version,
            install_dir: Some(self.folder().to_path_buf()),
        };
        let done = (m.install_opti_scaler)(&exe_dir, &package_dir, options).await?;
        Ok(Outcome::done(t_main(
            "mainUpgrades.opti.installed",
            Some(&translate_vars! {
                "title" => self.title(),
                "version" => done.version,
                "file" => done.as_name,
            }),
        )))
    }

    async fn remove_opti(&self) -> anyhow::Result<Outcome> {
        self.report.say(None, "mainUpgrades.opti.removing");
        let left = (self.inner.m.remove_opti_scaler)(self.folder()).await?;
        if left.is_empty() {
            return Ok(Outcome::done(self.titled("mainUpgrades.opti.removed")));
        }
        Ok(Outcome::done(t_main(
            "mainUpgrades.opti.removedKept",
            Some(&translate_vars! {
                "title" => self.title(),
                "count" => left.len(),
                "files" => left[..left.len().min(3)].join(", "),
            }),
        )))
    }

    /// What compress_folder and uncompress_folder report to and run with.
    fn compact_deps(&self) -> (CompressProgress, CompactDeps) {
        let report = self.report.clone();
        let progress: CompressProgress =
            Arc::new(move |p: CompressProgressReport| report.report(p.progress, p.message));
        let deps = CompactDeps {
            free_space: Some(self.inner.free_space.clone()),
            ..CompactDeps::new(self.inner.spawn_compact.clone())
        };
        (progress, deps)
    }

    /// `{ title, message }`'s line.
    fn with_message(&self, key: &str, message: &str) -> String {
        t_main(
            key,
            Some(&translate_vars! { "title" => self.title(), "message" => message }),
        )
    }

    async fn compress_game(&self, algorithm: CompressAlgorithm) -> anyhow::Result<Outcome> {
        let (inner, id) = (&self.inner, self.game.id.as_str());
        self.report.say(None, "mainUpgrades.compress.checkingDrive");
        if let Some(unavailable) = inner.unavailable_to_compress(&self.dir).await? {
            return Ok(Outcome::failed(unavailable));
        }
        let facts = inner.facts_of(id).await;
        inner.folder_changing(id);
        let (progress, deps) = self.compact_deps();
        let options = CompressFolderOptions {
            force: None,
            previous_algorithm: facts.compress_algorithm,
        };
        let ended = (inner.m.compress_folder)(
            self.folder(),
            algorithm,
            progress,
            self.signal.clone(),
            deps,
            options,
        )
        .await;
        let result = match ended {
            Ok(result) => result,
            Err(err) => {
                // Some files may have changed before the error: measured again in the background.
                inner.remeasure(id, &self.dir).await;
                return Err(err);
            }
        };
        if self.signal.is_cancelled() || !result.ok {
            // Stopped or failed part way: the files done so far are compressed, the rest are not. The facts stay as
            // they were (the earlier compression time and algorithm, if any), so files the run did not reach are not
            // taken for compressed ones: a fresh measure reads a folder with uncompressed files as 'partial' and
            // Compress again is offered. The job ends now; the measure (minutes on a huge game) goes on in the
            // background.
            inner.remeasure(id, &self.dir).await;
            if self.signal.is_cancelled() {
                return Err(stopped("mainUpgrades.compress.stopped"));
            }
            return Ok(result.into());
        }
        let compressed_at = inner.now();
        inner
            .set_facts(id, |f| {
                f.compressed_at = Some(compressed_at);
                f.compress_algorithm = Some(algorithm);
            })
            .await;
        self.report.say(None, "mainUpgrades.compress.measuring");
        let Some(after) = inner.remeasure(id, &self.dir).await.await else {
            return Ok(Outcome::done(
                self.with_message("mainUpgrades.compress.done", &result.message),
            ));
        };
        Ok(Outcome::done(t_main(
            "mainUpgrades.compress.doneSize",
            Some(&translate_vars! {
                "title" => self.title(),
                "before" => format_size(after.size),
                "after" => format_size(after.on_disk),
            }),
        )))
    }

    async fn uncompress_game(&self) -> anyhow::Result<Outcome> {
        let (inner, id) = (&self.inner, self.game.id.as_str());
        let before = inner
            .facts_of(id)
            .await
            .measure
            .filter(|measure| same_path(&measure.dir, &self.dir));
        inner.folder_changing(id);
        let (progress, deps) = self.compact_deps();
        let options = UncompressFolderOptions {
            on_disk: before.as_ref().map(|before| before.on_disk),
        };
        let ended = (inner.m.uncompress_folder)(
            self.folder(),
            progress,
            self.signal.clone(),
            deps,
            options,
        )
        .await;
        let result = match ended {
            Ok(result) => result,
            Err(err) => {
                inner.remeasure(id, &self.dir).await;
                return Err(err);
            }
        };
        if self.signal.is_cancelled() || !result.ok {
            // Some files are uncompressed now: measured again in the background (the job ends at once).
            inner.remeasure(id, &self.dir).await;
            if self.signal.is_cancelled() {
                return Err(stopped("mainUpgrades.uncompress.stopped"));
            }
            return Ok(result.into());
        }
        inner
            .set_facts(id, |f| {
                f.compressed_at = None;
                f.compress_algorithm = None;
            })
            .await;
        self.report.say(None, "mainUpgrades.compress.measuring");
        let Some(after) = inner.remeasure(id, &self.dir).await.await else {
            return Ok(Outcome::done(
                self.with_message("mainUpgrades.uncompress.done", &result.message),
            ));
        };
        let after = format_size(after.on_disk);
        Ok(Outcome::done(match before {
            Some(before) => t_main(
                "mainUpgrades.uncompress.doneSize",
                Some(&translate_vars! {
                    "title" => self.title(),
                    "before" => format_size(before.on_disk),
                    "after" => after,
                }),
            ),
            None => t_main(
                "mainUpgrades.uncompress.doneAfter",
                Some(&translate_vars! { "title" => self.title(), "after" => after }),
            ),
        }))
    }
}

/// `basename(path)`.
fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn exe_path_of(game: &Game) -> Option<&str> {
    game.exe_path.as_deref().filter(|path| !path.is_empty())
}
