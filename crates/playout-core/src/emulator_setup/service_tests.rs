//! Tests of the emulator setup service (service.rs), with fake module functions.
//!
//! PORT-NOTE: the TypeScript tests replaced `./presets` and `./presets/ryujinx` with `vi.mock`; here the presets and
//! Ryujinx's controller refresh are injected through the service's dependencies (an empty presets map by default).
//! The logger's `vi.fn()`s are a capture of the lines logged on the test's thread.

use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::defaults::default_settings;
use playout_shared::types::{EmulatorSetupProgress, Settings, SettingsPatch};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;
use tracing::Level;

use super::archive::flatten_single_root;
use super::drive_folder::DownloadDriveFolderResult;
use super::drive_folder::DriveFolderProgress;
use super::junction::symlink_junction;
use super::pcsx2_game_list::SleepFn;
use super::presets::ryujinx::RefreshRyujinxControllersOptions;
use super::presets::types::{
    HiddenProcess, PresetContext, PresetDeferredError, StartHidden, StartHiddenOptions,
};
use super::service::{
    create_emulator_setup_service, is_under, migrate_legacy_root, rebase_path, EmulatorSetupDeps,
    EmulatorSetupModules, EmulatorSetupService, EmulatorSetupSettings, PresetFn, RefreshRyujinxFn,
    DISPOSE_WAIT_MS,
};
use super::types::{
    EmulatorSpec, ResolvedDownload, Runner, RunnerOptions, RunnerResult, RuntimeId, SourceSpec,
};
use crate::launcher::launcher::BeforeLaunchContext;
use crate::logger::{create_logger, Logger};
use crate::system::registry::RegistryHive;
use crate::util::object::deep_merge_typed;

// --- what the tests share ------------------------------------------------------------------------------------------

/// The lines logged on this thread, by level.
pub(super) struct Logs {
    lines: Arc<Mutex<Vec<(Level, String)>>>,
    _guard: tracing::subscriber::DefaultGuard,
}

impl Logs {
    /// `expect(log.<level>).toHaveBeenCalledWith(expect.stringContaining(part))`.
    pub(super) fn has(&self, level: Level, part: &str) -> bool {
        self.lines
            .lock()
            .iter()
            .any(|(l, text)| *l == level && text.contains(part))
    }

    /// `expect(log.<level>).toHaveBeenCalled()`.
    pub(super) fn any(&self, level: Level) -> bool {
        self.lines.lock().iter().any(|(l, _)| *l == level)
    }
}

struct CaptureSubscriber {
    lines: Arc<Mutex<Vec<(Level, String)>>>,
}

struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        }
    }
}

impl tracing::Subscriber for CaptureSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.lines
            .lock()
            .push((*event.metadata().level(), visitor.0));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// A logger whose lines are collected (on this thread) until the capture is dropped.
pub(super) fn capture_logs() -> (Logger, Logs) {
    let log = create_logger("emulator-setup-test");
    let lines = Arc::new(Mutex::new(Vec::new()));
    let guard = tracing::subscriber::set_default(CaptureSubscriber {
        lines: lines.clone(),
    });
    (
        log,
        Logs {
            lines,
            _guard: guard,
        },
    )
}

pub(super) fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

pub(super) async fn read(path: impl AsRef<Path>) -> String {
    tokio::fs::read_to_string(path.as_ref())
        .await
        .unwrap_or_else(|err| panic!("{}: {err}", path.as_ref().display()))
}

pub(super) async fn read_json(path: impl AsRef<Path>) -> Value {
    serde_json::from_str(&read(path).await).expect("JSON")
}

pub(super) fn exists(path: impl AsRef<Path>) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// `(await fs.readdir(dir)).sort()`.
pub(super) fn ls(dir: impl AsRef<Path>) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir.as_ref())
        .unwrap_or_else(|err| panic!("{}: {err}", dir.as_ref().display()))
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

pub(super) fn write(path: impl AsRef<Path>, content: impl AsRef<[u8]>) {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

pub(super) fn ids(of: &[&str]) -> Vec<String> {
    of.iter().map(|id| id.to_string()).collect()
}

/// `{ code: 0, stdout, stderr: '' }`.
pub(super) fn ok(stdout: impl Into<String>) -> RunnerResult {
    RunnerResult {
        code: Some(0),
        stdout: stdout.into(),
        stderr: String::new(),
    }
}

/// A Runner made of a plain function of the program and its arguments.
pub(super) fn runner(
    f: impl Fn(&str, &[String]) -> RunnerResult + Send + Sync + 'static,
) -> Runner {
    Arc::new(
        move |file: &str, args: &[String], _options: Option<RunnerOptions>| {
            let result = f(file, args);
            async move { Ok(result) }.boxed()
        },
    )
}

/// `vi.waitFor`: polls until `check` holds, or panics after `timeout_ms`.
pub(super) async fn wait_until<F, Fut>(what: &str, timeout_ms: u64, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let began = Instant::now();
    loop {
        if check().await {
            return;
        }
        if began.elapsed() > Duration::from_millis(timeout_ms) {
            panic!("timed out waiting for: {what}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub(super) fn fixed(url: &str, version: &str, sha256: &str, file_name: &str) -> SourceSpec {
    SourceSpec::Fixed {
        url: url.to_string(),
        version: version.to_string(),
        sha256: sha256.to_string(),
        file_name: file_name.to_string(),
    }
}

pub(super) fn spec(id: &str, name: &str, exe: &str, source: SourceSpec) -> EmulatorSpec {
    EmulatorSpec {
        id: id.to_string(),
        name: name.to_string(),
        folder: name.to_string(),
        exe: exe.to_string(),
        source,
        runtimes: None,
        update: None,
        keep: None,
    }
}

fn catalog() -> Vec<EmulatorSpec> {
    vec![
        EmulatorSpec {
            runtimes: Some(vec![RuntimeId::Vcredist]),
            ..spec(
                "ALPHA",
                "Alpha",
                "alpha.exe",
                fixed("https://example.test/alpha.zip", "1.0", "x", "alpha.zip"),
            )
        },
        spec(
            "BETA",
            "Beta",
            "beta.exe",
            fixed("https://example.test/beta.7z", "2.0", "y", "beta.7z"),
        ),
    ]
}

type Listener = Arc<dyn Fn(&Settings) + Send + Sync>;

/// Settings in memory, with change listeners.
struct FakeSettings {
    current: Mutex<Settings>,
    listeners: Arc<Mutex<Vec<(u64, Listener)>>>,
    next: AtomicU64,
}

impl FakeSettings {
    fn new() -> Arc<Self> {
        Arc::new(FakeSettings {
            current: Mutex::new(default_settings()),
            listeners: Arc::default(),
            next: AtomicU64::new(0),
        })
    }

    /// `settings.update({ library: { emulationDir } })`.
    fn move_data_dir(&self, dir: &Path) {
        let patch: SettingsPatch =
            serde_json::from_value(json!({ "library": { "emulationDir": text(dir) } })).unwrap();
        self.update(patch);
    }

    /// `settings.get().library.emulationDir = dir` (changed while PlayOut was closed: no listener hears it).
    fn set_data_dir_quietly(&self, dir: &Path) {
        self.current.lock().library.emulation_dir = Some(text(dir));
    }
}

impl EmulatorSetupSettings for FakeSettings {
    fn get(&self) -> Settings {
        self.current.lock().clone()
    }

    fn update(&self, patch: SettingsPatch) {
        let current = self.get();
        let next: Settings =
            deep_merge_typed(&current, &serde_json::to_value(&patch).unwrap()).unwrap();
        *self.current.lock() = next.clone();
        let listeners: Vec<Listener> = self
            .listeners
            .lock()
            .iter()
            .map(|(_, listener)| listener.clone())
            .collect();
        for listener in listeners {
            listener(&next);
        }
    }

    fn on_change(&self, listener: Listener) -> Option<Unsubscribe> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        self.listeners.lock().push((id, listener));
        let listeners = self.listeners.clone();
        Some(Box::new(move || {
            listeners.lock().retain(|(other, _)| *other != id);
        }))
    }
}

/// Settings without change listeners (`{ get, update }`).
pub(super) struct PlainSettings(pub(super) Mutex<Settings>);

impl PlainSettings {
    pub(super) fn new(settings: Settings) -> Arc<Self> {
        Arc::new(PlainSettings(Mutex::new(settings)))
    }
}

impl EmulatorSetupSettings for PlainSettings {
    fn get(&self) -> Settings {
        self.0.lock().clone()
    }

    fn update(&self, patch: SettingsPatch) {
        let current = self.get();
        *self.0.lock() =
            deep_merge_typed(&current, &serde_json::to_value(&patch).unwrap()).unwrap();
    }
}

#[derive(Default)]
struct Calls {
    resolve: Vec<String>,
    /// `(id, emu_dir, data_dir)`.
    configure: Vec<(String, PathBuf, PathBuf)>,
    bios: usize,
    runtimes: Vec<Vec<RuntimeId>>,
    seven_zip: usize,
    /// Drive folder ids downloaded.
    drive: Vec<String>,
}

impl Calls {
    fn configured_ids(&self) -> Vec<String> {
        self.configure.iter().map(|c| c.0.clone()).collect()
    }

    /// `calls.configure.map((c) => [c.id, c.dataDir])`.
    fn configured_for(&self) -> Vec<(String, PathBuf)> {
        self.configure
            .iter()
            .map(|c| (c.0.clone(), c.2.clone()))
            .collect()
    }
}

type CallsRef = Arc<Mutex<Calls>>;

/// `basename(url).replace(/\.\w+$/, '.exe')`.
fn exe_name_of(url: &str) -> String {
    let base = url.rsplit('/').next().unwrap_or(url);
    match base.rsplit_once('.') {
        Some((stem, _)) => format!("{stem}.exe"),
        None => base.to_string(),
    }
}

/// Fake modules: the "archive" holds the exe name, the extractor writes it into the destination.
fn fake_modules(fail_id: Option<&str>) -> (EmulatorSetupModules, CallsRef) {
    let calls: CallsRef = Arc::default();
    let fail = fail_id.map(str::to_lowercase);
    let modules = EmulatorSetupModules {
        resolve_source: Some(Arc::new({
            let calls = calls.clone();
            move |spec: SourceSpec, _deps| {
                let (calls, fail) = (calls.clone(), fail.clone());
                async move {
                    let SourceSpec::Fixed {
                        url,
                        version,
                        file_name,
                        ..
                    } = spec
                    else {
                        anyhow::bail!("unexpected source");
                    };
                    calls.lock().resolve.push(url.clone());
                    if fail.is_some_and(|fail| url.contains(&fail)) {
                        anyhow::bail!("HTTP 404");
                    }
                    Ok(vec![ResolvedDownload {
                        version,
                        url,
                        file_name,
                        sha256: None,
                        size: Some(10),
                    }])
                }
                .boxed()
            }
        })),
        download_file: Some(Arc::new(
            |d: ResolvedDownload, dir: PathBuf, _deps, on_bytes| {
                async move {
                    let file = dir.join(&d.file_name);
                    tokio::fs::write(&file, exe_name_of(&d.url)).await?;
                    if let Some(on_bytes) = on_bytes {
                        on_bytes(5, 10);
                        on_bytes(10, 10);
                    }
                    Ok(file)
                }
                .boxed()
            },
        )),
        // A Drive folder: '<exe>' plus a settings file; folder id 'no-exe' has no exe.
        download_drive_folder: Some(Arc::new({
            let calls = calls.clone();
            move |source, dest: PathBuf, _deps, on_progress| {
                let calls = calls.clone();
                async move {
                    calls.lock().drive.push(source.folder_id.clone());
                    tokio::fs::create_dir_all(dest.join("config")).await?;
                    tokio::fs::write(dest.join("config").join("mine.yml"), "preconfigured").await?;
                    let progress = |files_done: usize, bytes_done: i64| {
                        if let Some(on_progress) = &on_progress {
                            on_progress(DriveFolderProgress {
                                files_done,
                                files_total: 2,
                                bytes_done,
                            });
                        }
                    };
                    progress(1, 13);
                    if source.folder_id != "no-exe" {
                        tokio::fs::write(dest.join("drive.exe"), "exe").await?;
                    }
                    progress(2, 16);
                    Ok(DownloadDriveFolderResult {
                        files: 2,
                        downloaded: 2,
                    })
                }
                .boxed()
            }
        })),
        ensure_seven_zip: Some(Arc::new({
            let calls = calls.clone();
            move |work_dir: PathBuf, _deps| {
                calls.lock().seven_zip += 1;
                async move { Ok(work_dir.join("7zr.exe")) }.boxed()
            }
        })),
        extract_archive: Some(Arc::new(
            |file: PathBuf, dest_dir: PathBuf, deps, _options| {
                async move {
                    if text(&file).ends_with(".7z") {
                        (deps.seven_zip)().await?;
                    }
                    let exe = tokio::fs::read_to_string(&file).await?;
                    tokio::fs::create_dir_all(&dest_dir).await?;
                    tokio::fs::write(dest_dir.join(exe), "exe").await?;
                    tokio::fs::write(dest_dir.join("readme.txt"), "new").await?;
                    Ok(())
                }
                .boxed()
            },
        )),
        configure_emulator: Some(Arc::new({
            let calls = calls.clone();
            move |id: String, ctx| {
                calls
                    .lock()
                    .configure
                    .push((id, ctx.emu_dir.clone(), ctx.data_dir.clone()));
                async { Ok(()) }.boxed()
            }
        })),
        sync_bios: Some(Arc::new({
            let calls = calls.clone();
            move |_ctx| {
                calls.lock().bios += 1;
                async { Ok(Vec::new()) }.boxed()
            }
        })),
        runtimes_missing: Some(Arc::new({
            let calls = calls.clone();
            move |needs: Vec<RuntimeId>, _deps| {
                calls.lock().runtimes.push(needs.clone());
                async move { needs }.boxed()
            }
        })),
        ensure_runtimes: Some(Arc::new(|_needs, _deps| {
            async { vec!["runtime notice".to_string()] }.boxed()
        })),
    };
    (modules, calls)
}

/// The folders of one test (`beforeEach` / `afterEach`) and its log.
pub(super) struct Fx {
    _tmp: TempDir,
    pub(super) dir: PathBuf,
    pub(super) exe_dir: PathBuf,
    pub(super) user_data: PathBuf,
    pub(super) log: Logger,
    pub(super) logs: Logs,
}

struct Made {
    service: EmulatorSetupService,
    emitted: Arc<Mutex<Vec<EmulatorSetupProgress>>>,
    on_installed: Arc<AtomicUsize>,
}

impl Fx {
    pub(super) fn new() -> Fx {
        let tmp = tempfile::Builder::new()
            .prefix("playout-emu-setup-")
            .tempdir()
            .unwrap();
        let dir = tmp.path().to_path_buf();
        let (exe_dir, user_data) = (dir.join("app"), dir.join("userData"));
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&user_data).unwrap();
        let (log, logs) = capture_logs();
        Fx {
            _tmp: tmp,
            dir,
            exe_dir,
            user_data,
            log,
            logs,
        }
    }

    pub(super) fn root(&self) -> PathBuf {
        self.exe_dir.join("Emulators")
    }

    fn fallback_root(&self) -> PathBuf {
        self.user_data.join("Emulators")
    }

    fn data_dir(&self) -> PathBuf {
        self.user_data.join("Emulation")
    }

    /// What every test's service gets, before its own changes.
    pub(super) fn deps(&self, settings: Arc<dyn EmulatorSetupSettings>) -> EmulatorSetupDeps {
        let mut deps = EmulatorSetupDeps::new(
            settings,
            self.user_data.clone(),
            self.exe_dir.clone(),
            Arc::new(|_progress: EmulatorSetupProgress| {}),
            self.log.clone(),
        );
        deps.catalog = Some(catalog());
        deps.run = Some(runner(|_, _| ok("")));
        deps.run_elevated = Some(Arc::new(|_: &str, _: &[String]| async { Some(0) }.boxed()));
        deps.read_registry = Some(Arc::new(|_: RegistryHive, _: &str, _: &str| {
            async { Ok(None) }.boxed()
        }));
        deps.debounce_ms = Some(10);
        deps.progress_interval_ms = Some(0);
        // The real presets are tested in presets/*_tests.rs (TypeScript: `vi.mock('./presets')`).
        deps.presets = Some(IndexMap::new());
        deps.presets_version = Some(1);
        deps
    }

    fn make(
        &self,
        modules: EmulatorSetupModules,
        settings: Arc<FakeSettings>,
        extra: impl FnOnce(&mut EmulatorSetupDeps),
    ) -> Made {
        let emitted: Arc<Mutex<Vec<EmulatorSetupProgress>>> = Arc::default();
        let on_installed = Arc::new(AtomicUsize::new(0));
        let mut deps = self.deps(settings);
        deps.emit = Arc::new({
            let emitted = emitted.clone();
            move |progress: EmulatorSetupProgress| emitted.lock().push(progress)
        });
        deps.on_installed = Some(Arc::new({
            let on_installed = on_installed.clone();
            move || {
                on_installed.fetch_add(1, Ordering::SeqCst);
            }
        }));
        deps.modules = Some(modules);
        extra(&mut deps);
        Made {
            service: create_emulator_setup_service(deps),
            emitted,
            on_installed,
        }
    }

    /// The `make` of the presets tests: fake modules, the given presets at version 1, and the programs run.
    fn make_presets(
        &self,
        presets: IndexMap<String, PresetFn>,
        extra: impl FnOnce(&mut EmulatorSetupDeps),
    ) -> (EmulatorSetupService, Arc<Mutex<Vec<Vec<String>>>>) {
        let run_calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
        let mut deps = self.deps(FakeSettings::new());
        deps.modules = Some(fake_modules(None).0);
        deps.run = Some(recording_runner(&run_calls, |_| String::new()));
        deps.presets = Some(presets);
        deps.presets_version = Some(1);
        extra(&mut deps);
        (create_emulator_setup_service(deps), run_calls)
    }

    async fn read_manifest(&self) -> Value {
        read_manifest_of(&self.root()).await
    }

    /// A manifest with nothing in it, overlaid with `patch`.
    fn write_manifest(&self, patch: Value, root: &Path) {
        let mut manifest = json!({
            "version": 1,
            "installed": {},
            "configuredFor": null,
            "configured": {},
            "completed": false,
            "presets": {}
        });
        for (key, value) in patch.as_object().unwrap() {
            manifest[key] = value.clone();
        }
        write(
            root.join(".playout").join("emulators.json"),
            manifest.to_string(),
        );
    }
}

/// A Runner that records `[file, ...args]` and answers `tasklist` with `tasklist(file)`'s text.
fn recording_runner(
    run_calls: &Arc<Mutex<Vec<Vec<String>>>>,
    stdout_of: impl Fn(&str) -> String + Send + Sync + 'static,
) -> Runner {
    let run_calls = run_calls.clone();
    runner(move |file, args| {
        let mut call = vec![file.to_string()];
        call.extend(args.iter().cloned());
        run_calls.lock().push(call);
        ok(stdout_of(file))
    })
}

async fn read_manifest_of(root: &Path) -> Value {
    read_json(root.join(".playout").join("emulators.json")).await
}

fn put_exe(root: &Path, folder: &str, exe: &str) -> PathBuf {
    let file = root.join(folder).join(exe);
    write(&file, "exe");
    file
}

fn installed(version: &str, exe: &Path) -> Value {
    json!({ "version": version, "exe": text(exe), "installedAt": "x" })
}

fn keys(value: &Value) -> Vec<String> {
    let mut keys: Vec<String> = value
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    keys
}

/// `status.items.map((i) => [i.id, i.state, i.version])`.
fn item_rows(
    status: &playout_shared::types::EmulatorSetupStatus,
) -> Vec<(String, String, Option<String>)> {
    status
        .items
        .iter()
        .map(|i| {
            (
                i.id.clone(),
                i.state.as_str().to_string(),
                i.version.clone(),
            )
        })
        .collect()
}

fn states(status: &playout_shared::types::EmulatorSetupStatus) -> Vec<String> {
    status
        .items
        .iter()
        .map(|i| i.state.as_str().to_string())
        .collect()
}

fn row(id: &str, state: &str, version: &str) -> (String, String, Option<String>) {
    (id.to_string(), state.to_string(), Some(version.to_string()))
}

/// A tasklist answer that depends on a flag or a text the test changes.
fn tasklist_runner(stdout: Arc<Mutex<String>>) -> Runner {
    runner(move |file, _| {
        ok(if file == "tasklist" {
            stdout.lock().clone()
        } else {
            String::new()
        })
    })
}

// --- emulator setup service ----------------------------------------------------------------------------------------

#[tokio::test]
async fn installs_every_missing_emulator_writes_the_manifest_and_cleans_up() {
    let fx = Fx::new();
    let (modules, calls) = fake_modules(None);
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    let status = made.service.setup(None).await;

    assert_eq!(status.root, text(fx.root()));
    assert_eq!(
        item_rows(&status),
        vec![
            row("ALPHA", "installed", "1.0"),
            row("BETA", "installed", "2.0")
        ]
    );
    assert_eq!(status.notices, vec!["runtime notice".to_string()]);
    assert_eq!(calls.lock().runtimes, vec![vec![RuntimeId::Vcredist]]);
    assert_eq!(calls.lock().seven_zip, 1);
    let mut configured = calls.lock().configured_ids();
    configured.sort();
    assert_eq!(configured, ids(&["ALPHA", "BETA"]));
    assert_eq!(calls.lock().bios, 1);
    assert_eq!(made.on_installed.load(Ordering::SeqCst), 1);

    let manifest = fx.read_manifest().await;
    assert_eq!(
        manifest["installed"]["ALPHA"]["exe"],
        json!(text(fx.root().join("Alpha").join("alpha.exe")))
    );
    assert_eq!(manifest["configuredFor"], json!(text(fx.data_dir())));
    assert_eq!(
        made.service.managed_exe("BETA"),
        Some(fx.root().join("Beta").join("beta.exe"))
    );
    assert_eq!(made.service.managed_exe("GAMMA"), None);

    // Archives and staging folders are gone.
    assert!(ls(fx.root().join(".playout").join("downloads")).is_empty());
    assert_eq!(ls(fx.root()), vec![".playout", "Alpha", "Beta"]);

    let emitted = made.emitted.lock().clone();
    assert_eq!(emitted.last(), Some(&EmulatorSetupProgress::default()));
    assert!(emitted
        .iter()
        .any(|p| p.stage.is_some_and(|s| s.as_str() == "emulators") && p.total == 2));
    assert!(emitted.iter().any(|p| p.bytes_done.unwrap_or(0) > 0));
    assert_eq!(manifest["completed"], json!(true));
}

#[tokio::test]
async fn records_a_failure_and_continues_with_the_others() {
    let fx = Fx::new();
    let (modules, _calls) = fake_modules(Some("ALPHA"));
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    let status = made.service.setup(None).await;
    let alpha = status.items.iter().find(|i| i.id == "ALPHA").unwrap();
    assert_eq!(alpha.state.as_str(), "failed");
    assert_eq!(alpha.error.as_deref(), Some("HTTP 404"));
    let beta = status.items.iter().find(|i| i.id == "BETA").unwrap();
    assert_eq!(beta.state.as_str(), "installed");
    let manifest = fx.read_manifest().await;
    assert_eq!(keys(&manifest["installed"]), ids(&["BETA"]));
    assert_eq!(manifest["completed"], json!(false));
}

#[tokio::test]
async fn startup_marks_the_manifest_completed_only_when_every_emulator_is_installed_then_resumes_the_missing_ones(
) {
    let fx = Fx::new();
    let (first, _) = fake_modules(Some("BETA"));
    let settings = FakeSettings::new();
    let a = fx.make(first, settings.clone(), |_| {});
    a.service.startup().await;
    drop(a.service.dispose());
    assert_eq!(fx.read_manifest().await["completed"], json!(false));

    // Next launch: Alpha is kept, Beta is retried.
    let (second, calls) = fake_modules(None);
    let b = fx.make(second, settings, |_| {});
    assert_eq!(
        b.service.managed_exe("ALPHA"),
        Some(fx.root().join("Alpha").join("alpha.exe"))
    );
    b.service.startup().await;
    drop(b.service.dispose());
    assert_eq!(calls.lock().resolve, vec!["https://example.test/beta.7z"]);
    assert!(calls.lock().runtimes.is_empty());
    let manifest = fx.read_manifest().await;
    assert_eq!(manifest["completed"], json!(true));
    assert_eq!(keys(&manifest["installed"]), ids(&["ALPHA", "BETA"]));
    // The BIOS files are synced once per startup.
    assert_eq!(calls.lock().bios, 1);
}

#[tokio::test]
async fn resumes_into_a_folder_left_by_an_interrupted_run_keeping_its_other_files() {
    let fx = Fx::new();
    write(fx.root().join("Alpha").join("user.ini"), "mine");
    write(fx.root().join(".Alpha.extracting").join("stale.bin"), "x");
    let (modules, _) = fake_modules(None);
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    made.service.setup(Some(&ids(&["ALPHA"]))).await;
    assert_eq!(read(fx.root().join("Alpha").join("user.ini")).await, "mine");
    assert_eq!(read(fx.root().join("Alpha").join("alpha.exe")).await, "exe");
    assert!(!exists(fx.root().join("Alpha").join("stale.bin")));
}

#[tokio::test]
async fn does_nothing_when_the_manifest_is_completed() {
    let fx = Fx::new();
    let (modules, calls) = fake_modules(None);
    fx.write_manifest(json!({ "completed": true }), &fx.root());
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    made.service.startup().await;
    drop(made.service.dispose());
    assert!(calls.lock().resolve.is_empty());
    assert!(calls.lock().configure.is_empty());
    assert_eq!(calls.lock().bios, 1);
}

#[tokio::test]
async fn reconfigures_the_installed_emulators_when_the_data_folder_changes() {
    let fx = Fx::new();
    let (modules, calls) = fake_modules(None);
    let settings = FakeSettings::new();
    let made = fx.make(modules, settings.clone(), |_| {});
    made.service.startup().await;
    calls.lock().configure.clear();
    let bios_before = calls.lock().bios;

    let new_dir = fx.dir.join("MyEmulation");
    settings.move_data_dir(&new_dir);
    wait_until("the manifest to name the new data folder", 5000, || async {
        fx.read_manifest().await["configuredFor"] == json!(text(&new_dir))
    })
    .await;
    let mut configured = calls.lock().configured_for();
    configured.sort();
    assert_eq!(
        configured,
        vec![
            ("ALPHA".to_string(), new_dir.clone()),
            ("BETA".to_string(), new_dir.clone())
        ]
    );
    wait_until("the BIOS sync", 5000, || async {
        calls.lock().bios == bios_before + 1
    })
    .await;
    let status = made.service.status().await;
    assert_eq!(status.emulation_dir, text(&new_dir));
    assert_eq!(status.bios_dir, text(new_dir.join("bios")));
    drop(made.service.dispose());
}

#[tokio::test]
async fn reconfigures_at_startup_when_the_manifest_points_at_another_data_folder() {
    let fx = Fx::new();
    let (modules, calls) = fake_modules(None);
    let settings = FakeSettings::new();
    let a = fx.make(modules.clone(), settings.clone(), |_| {});
    a.service.setup(None).await;
    drop(a.service.dispose());
    // Changed while PlayOut was closed.
    let new_dir = fx.dir.join("Elsewhere");
    settings.set_data_dir_quietly(&new_dir);
    calls.lock().configure.clear();
    let b = fx.make(modules, settings, |_| {});
    b.service.startup().await;
    drop(b.service.dispose());
    let dirs: Vec<PathBuf> = calls.lock().configure.iter().map(|c| c.2.clone()).collect();
    assert_eq!(dirs, vec![new_dir.clone(), new_dir.clone()]);
    assert_eq!(
        fx.read_manifest().await["configuredFor"],
        json!(text(&new_dir))
    );
}

#[tokio::test]
async fn falls_back_to_user_data_emulators_when_the_exe_folder_cannot_be_written() {
    let fx = Fx::new();
    // A file where the Emulators folder would be: it can be neither made nor written.
    write(fx.exe_dir.join("Emulators"), "not a folder");
    let (modules, _) = fake_modules(None);
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    let status = made.service.setup(Some(&ids(&["BETA"]))).await;
    assert_eq!(status.root, text(fx.fallback_root()));
    let beta = status.items.iter().find(|i| i.id == "BETA").unwrap();
    assert_eq!(beta.state.as_str(), "installed");
    assert!(read_manifest_of(&fx.fallback_root()).await["installed"]["BETA"].is_object());
}

#[tokio::test]
async fn points_emulators_recorded_in_a_folder_that_is_gone_at_the_moved_emulators_folder_playout_moved(
) {
    let fx = Fx::new();
    let alpha = put_exe(&fx.root(), "Alpha", "alpha.exe");
    let gone = std::env::temp_dir()
        .join("gone-playout")
        .join("Emulators")
        .join("Alpha")
        .join("alpha.exe");
    fx.write_manifest(
        json!({ "completed": true, "installed": { "ALPHA": installed("1.0", &gone) } }),
        &fx.root(),
    );
    let (modules, _) = fake_modules(None);
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    assert_eq!(made.service.managed_exe("ALPHA"), Some(alpha.clone()));
    made.service.status().await;
    wait_until("the manifest to name the moved exe", 5000, || async {
        fx.read_manifest().await["installed"]["ALPHA"]["exe"] == json!(text(&alpha))
    })
    .await;
    drop(made.service.dispose());
}

#[tokio::test]
async fn treats_a_corrupt_manifest_as_empty() {
    let fx = Fx::new();
    write(
        fx.root().join(".playout").join("emulators.json"),
        "{\"version\":7",
    );
    let (modules, _) = fake_modules(None);
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    assert_eq!(made.service.managed_exe("ALPHA"), None);
    let status = made.service.status().await;
    assert!(status.items.iter().all(|i| i.state.as_str() == "missing"));
    assert_eq!(status.progress, EmulatorSetupProgress::default());
}

#[tokio::test]
async fn merges_a_second_request_into_the_running_setup() {
    let fx = Fx::new();
    let (mut modules, calls) = fake_modules(None);
    let (release, gate) = oneshot::channel::<()>();
    let gate = gate.shared();
    let resolve_source = modules.resolve_source.clone().unwrap();
    modules.resolve_source = Some(Arc::new(move |spec, deps| {
        let (gate, resolve_source) = (gate.clone(), resolve_source.clone());
        async move {
            let _ = gate.await;
            resolve_source(spec, deps).await
        }
        .boxed()
    }));
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    let first = made.service.setup(Some(&ids(&["ALPHA"])));
    let second = made.service.setup(Some(&ids(&["ALPHA", "BETA"])));
    assert_eq!(
        states(&made.service.status().await),
        vec!["installing", "installing"]
    );
    release.send(()).unwrap();
    let (s1, s2) = tokio::join!(first, second);
    assert_eq!(states(&s2), vec!["installed", "installed"]);
    assert_eq!(s1.items[0].state.as_str(), "installed");
    let alpha_lookups = calls
        .lock()
        .resolve
        .iter()
        .filter(|url| url.contains("alpha"))
        .count();
    assert_eq!(alpha_lookups, 1);
}

#[tokio::test]
async fn never_lets_startup_throw() {
    let fx = Fx::new();
    let (mut modules, _) = fake_modules(None);
    modules.sync_bios = Some(Arc::new(|_ctx| {
        async { Err(anyhow::anyhow!("boom")) }.boxed()
    }));
    fx.write_manifest(json!({ "completed": true }), &fx.root());
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    made.service.startup().await;
    drop(made.service.dispose());
    assert!(fx.logs.any(Level::ERROR));
}

// --- port only: what Node did by itself -------------------------------------------------------------------------------

/// `fs.cp` with `force` puts a new file in the place of a read-only one.
#[tokio::test]
async fn resuming_replaces_a_read_only_file_of_the_earlier_run() {
    let fx = Fx::new();
    let readme = fx.root().join("Alpha").join("readme.txt");
    write(&readme, "old");
    let mut permissions = std::fs::metadata(&readme).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&readme, permissions).unwrap();
    let (modules, _) = fake_modules(None);
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    let status = made.service.setup(Some(&ids(&["ALPHA"]))).await;
    assert_eq!(status.items[0].error, None);
    assert_eq!(status.items[0].state.as_str(), "installed");
    assert_eq!(read(&readme).await, "new");
}

/// `fs.cp` refuses to copy a folder onto a junction: the user's files behind it stay as they are.
#[tokio::test]
async fn resuming_never_writes_through_a_junction_into_the_data_folder() {
    let fx = Fx::new();
    let cards = fx.data_dir().join("memcards");
    write(cards.join("card.ps2"), "my saves");
    let alpha = fx.root().join("Alpha");
    std::fs::create_dir_all(&alpha).unwrap();
    symlink_junction(&cards, &alpha.join("memcards"))
        .await
        .unwrap();
    let (mut modules, _) = fake_modules(None);
    let extract = modules.extract_archive.clone().unwrap();
    modules.extract_archive = Some(Arc::new(
        move |file: PathBuf, dest: PathBuf, deps, options| {
            let extract = extract.clone();
            async move {
                extract(file, dest.clone(), deps, options).await?;
                tokio::fs::create_dir_all(dest.join("memcards")).await?;
                tokio::fs::write(dest.join("memcards").join("card.ps2"), "empty").await?;
                Ok(())
            }
            .boxed()
        },
    ));
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    made.service.setup(Some(&ids(&["ALPHA"]))).await;
    assert_eq!(read(cards.join("card.ps2")).await, "my saves");
    assert!(fx.logs.has(
        Level::WARN,
        "Alpha could not be installed: Cannot overwrite non-directory with directory"
    ));
}

/// The emulators of a run share one promise for 7zr.exe: one that fails fails for each of them, once.
#[tokio::test]
async fn emulators_waiting_for_seven_zip_share_one_failed_attempt() {
    let fx = Fx::new();
    let (mut modules, _) = fake_modules(None);
    let asked = Arc::new(AtomicUsize::new(0));
    let attempts = Arc::new(AtomicUsize::new(0));
    modules.ensure_seven_zip = Some(Arc::new({
        let (asked, attempts) = (asked.clone(), attempts.clone());
        move |_work_dir: PathBuf, _deps| {
            let (asked, attempts) = (asked.clone(), attempts.clone());
            async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                wait_until("both emulators to ask", 5000, || async {
                    asked.load(Ordering::SeqCst) == 2
                })
                .await;
                Err(anyhow::anyhow!("HTTP 500"))
            }
            .boxed()
        }
    }));
    modules.extract_archive = Some(Arc::new({
        let asked = asked.clone();
        move |_file: PathBuf, _dest: PathBuf, deps, _options| {
            let asked = asked.clone();
            async move {
                let seven_zip = (deps.seven_zip)();
                asked.fetch_add(1, Ordering::SeqCst);
                seven_zip.await?;
                Ok(())
            }
            .boxed()
        }
    }));
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    let status = made.service.setup(None).await;
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    for item in &status.items {
        assert_eq!(item.state.as_str(), "failed");
        assert_eq!(item.error.as_deref(), Some("HTTP 500"));
    }
}

/// zod's `z.number()` takes 1.0 and 1.5 too: such a manifest is not read as empty.
#[tokio::test]
async fn reads_a_manifest_whose_versions_are_not_written_as_whole_numbers() {
    let fx = Fx::new();
    let elsewhere = put_exe(&fx.dir.join("elsewhere"), "Alpha", "alpha.exe");
    fx.write_manifest(
        json!({
            "installed": { "ALPHA": installed("1.0", &elsewhere) },
            "configured": { "ALPHA": 1.0 },
            "presets": { "ALPHA": 1.5 }
        }),
        &fx.root(),
    );
    let (modules, _) = fake_modules(None);
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    assert_eq!(made.service.managed_exe("ALPHA"), Some(elsewhere));
}

// --- RetroArch (frontend + cores archives) ---------------------------------------------------------------------------

fn retroarch() -> EmulatorSpec {
    spec(
        "RETROARCH",
        "RetroArch",
        "retroarch.exe",
        SourceSpec::Retroarch,
    )
}

/// The buildbot's layout: RetroArch-Win64\retroarch.exe and RetroArch-Win64\cores\*.dll.
fn retroarch_modules(with_cores: bool) -> EmulatorSetupModules {
    let (mut modules, _) = fake_modules(None);
    modules.resolve_source = Some(Arc::new(|_spec, _deps| {
        async {
            let download = |file_name: &str| ResolvedDownload {
                version: "1.19.1".to_string(),
                url: format!("https://example.test/{file_name}"),
                file_name: file_name.to_string(),
                sha256: None,
                size: None,
            };
            Ok(vec![
                download("RetroArch.7z"),
                download("RetroArch_cores.7z"),
            ])
        }
        .boxed()
    }));
    modules.extract_archive = Some(Arc::new(
        move |file: PathBuf, dest: PathBuf, _deps, options| {
            async move {
                let top = dest.join("RetroArch-Win64");
                let name = file.file_name().unwrap().to_string_lossy().into_owned();
                if name.starts_with("RetroArch_cores") {
                    tokio::fs::create_dir_all(top.join("cores")).await?;
                    if with_cores {
                        tokio::fs::write(top.join("cores").join("snes9x_libretro.dll"), "dll")
                            .await?;
                    } else {
                        tokio::fs::write(top.join("cores").join("readme.txt"), "none").await?;
                    }
                } else {
                    tokio::fs::create_dir_all(&top).await?;
                    tokio::fs::write(top.join("retroarch.exe"), "exe").await?;
                }
                let levels = options.and_then(|o| o.flatten_levels).unwrap_or(2);
                flatten_single_root(&dest, Some(levels)).await
            }
            .boxed()
        },
    ));
    modules
}

#[tokio::test]
async fn retroarch_keeps_the_cores_in_retroarch_cores() {
    let fx = Fx::new();
    let made = fx.make(retroarch_modules(true), FakeSettings::new(), |d| {
        d.catalog = Some(vec![retroarch()]);
    });
    let status = made.service.setup(None).await;
    assert_eq!(status.items[0].id, "RETROARCH");
    assert_eq!(status.items[0].state.as_str(), "installed");
    let emu_dir = fx.root().join("RetroArch");
    assert_eq!(ls(&emu_dir), vec!["cores", "retroarch.exe"]);
    assert_eq!(ls(emu_dir.join("cores")), vec!["snes9x_libretro.dll"]);
}

#[tokio::test]
async fn retroarch_records_a_failure_when_the_cores_are_missing_after_unpacking() {
    let fx = Fx::new();
    let made = fx.make(retroarch_modules(false), FakeSettings::new(), |d| {
        d.catalog = Some(vec![retroarch()]);
    });
    let status = made.service.setup(None).await;
    assert_eq!(status.items[0].state.as_str(), "failed");
    assert_eq!(
        status.items[0].error.as_deref(),
        Some("RetroArch cores were not found after unpacking")
    );
    assert!(!exists(fx.root().join("RetroArch")));
}

// --- an exe the manifest does not know -------------------------------------------------------------------------------

#[tokio::test]
async fn an_unknown_exe_is_found_by_managed_exe_and_adopted_by_a_setup_run() {
    let fx = Fx::new();
    let alpha = put_exe(&fx.root(), "Alpha", "alpha.exe");
    let (modules, calls) = fake_modules(None);
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    assert_eq!(made.service.managed_exe("ALPHA"), Some(alpha.clone()));
    made.service.setup(Some(&ids(&["BETA"]))).await;
    assert_eq!(calls.lock().resolve, vec!["https://example.test/beta.7z"]);
    let data_dir = fx.data_dir();
    let mut configured = calls.lock().configured_for();
    configured.sort();
    assert_eq!(
        configured,
        vec![
            ("ALPHA".to_string(), data_dir.clone()),
            ("BETA".to_string(), data_dir.clone())
        ]
    );
    let manifest = fx.read_manifest().await;
    assert_eq!(manifest["installed"]["ALPHA"]["version"], json!("unknown"));
    assert_eq!(manifest["installed"]["ALPHA"]["exe"], json!(text(&alpha)));
    assert_eq!(manifest["configuredFor"], json!(text(&data_dir)));
    assert_eq!(manifest["completed"], json!(true));
}

#[tokio::test]
async fn an_unknown_exe_is_adopted_at_startup_when_setup_is_already_completed() {
    let fx = Fx::new();
    let data_dir = fx.data_dir();
    let beta = put_exe(&fx.root(), "Beta", "beta.exe");
    let alpha = put_exe(&fx.root(), "Alpha", "alpha.exe");
    fx.write_manifest(
        json!({
            "completed": true,
            "configuredFor": text(&data_dir),
            "installed": { "BETA": installed("2.0", &beta) }
        }),
        &fx.root(),
    );
    let (modules, calls) = fake_modules(None);
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    made.service.startup().await;
    drop(made.service.dispose());
    assert!(calls.lock().resolve.is_empty());
    assert_eq!(
        calls.lock().configured_for(),
        vec![("ALPHA".to_string(), data_dir.clone())]
    );
    let manifest = fx.read_manifest().await;
    assert_eq!(manifest["installed"]["ALPHA"]["version"], json!("unknown"));
    assert_eq!(manifest["installed"]["ALPHA"]["exe"], json!(text(&alpha)));
    assert_eq!(manifest["configuredFor"], json!(text(&data_dir)));
}

/// This PlayOut changed ALPHA's configurator only.
fn alpha_changed(d: &mut EmulatorSetupDeps) {
    d.configure_version_of = Some(Arc::new(|id: &str| if id == "ALPHA" { 2 } else { 1 }));
}

#[tokio::test]
async fn holds_a_running_outdated_emulator_on_a_data_folder_change_too_and_a_launch_waits_for_its_run(
) {
    let fx = Fx::new();
    let alpha = put_exe(&fx.root(), "Alpha", "alpha.exe");
    let beta = put_exe(&fx.root(), "Beta", "beta.exe");
    fx.write_manifest(
        json!({
            "completed": true,
            // Pointed at another folder: this start takes the data folder change path.
            "configuredFor": text(fx.user_data.join("Elsewhere")),
            "installed": { "ALPHA": installed("1.0", &alpha), "BETA": installed("1.0", &beta) }
        }),
        &fx.root(),
    );
    let running = Arc::new(Mutex::new("\"alpha.exe\",\"1\"\r\n".to_string()));
    let (first, first_calls) = fake_modules(None);
    let one = fx.make(first, FakeSettings::new(), |d| {
        alpha_changed(d);
        d.run = Some(tasklist_runner(running.clone()));
    });
    one.service.startup().await;
    drop(one.service.dispose());
    // BETA is pointed at the folder; ALPHA waits, so the folder is not recorded as done.
    assert_eq!(first_calls.lock().configured_ids(), ids(&["BETA"]));
    assert_eq!(fx.read_manifest().await["configuredFor"], Value::Null);

    // Next start, ALPHA closed: its run is slow, and a launch of ALPHA meanwhile waits for it.
    running.lock().clear();
    let (mut second, _) = fake_modules(None);
    let (finish, finished) = oneshot::channel::<()>();
    let finished = finished.shared();
    let order: Arc<Mutex<Vec<String>>> = Arc::default();
    second.configure_emulator = Some(Arc::new({
        let order = order.clone();
        move |id: String, _ctx| {
            let (order, finished) = (order.clone(), finished.clone());
            async move {
                order.lock().push(format!("configure {id}"));
                if id == "ALPHA" {
                    let _ = finished.await;
                }
                order.lock().push(format!("configured {id}"));
                Ok(())
            }
            .boxed()
        }
    }));
    let two = fx.make(second, FakeSettings::new(), |d| {
        alpha_changed(d);
        d.run = Some(tasklist_runner(running.clone()));
    });
    let has = |entry: &str| order.lock().iter().any(|o| o == entry);
    let started = two.service.startup();
    tokio::pin!(started);
    tokio::select! {
        _ = &mut started => panic!("startup ended before ALPHA was configured"),
        _ = wait_until("ALPHA's configure", 5000, || async { has("configure ALPHA") }) => {}
    }
    let launch = async {
        two.service
            .before_launch("ALPHA", &alpha, None, None)
            .await
            .unwrap();
        order.lock().push("launch".to_string());
    };
    tokio::pin!(launch);
    tokio::select! {
        _ = &mut started => panic!("startup ended before ALPHA was configured"),
        _ = &mut launch => panic!("the launch did not wait"),
        _ = tokio::time::sleep(Duration::from_millis(20)) => {}
    }
    assert!(!has("launch"));
    finish.send(()).unwrap();
    tokio::join!(&mut launch, &mut started);
    drop(two.service.dispose());
    let at = |entry: &str| order.lock().iter().position(|o| o == entry).unwrap();
    assert!(at("configured ALPHA") < at("launch"));
    assert_eq!(fx.read_manifest().await["configured"]["ALPHA"], json!(2));
}

#[tokio::test]
async fn configures_again_only_the_emulators_whose_configurator_changed_not_while_they_run() {
    let fx = Fx::new();
    let data_dir = fx.data_dir();
    let alpha = put_exe(&fx.root(), "Alpha", "alpha.exe");
    let beta = put_exe(&fx.root(), "Beta", "beta.exe");
    // Written by 0.1.108 or older: no configure versions, already pointed at this data folder.
    write(
        fx.root().join(".playout").join("emulators.json"),
        json!({
            "version": 1,
            "installed": { "ALPHA": installed("1.0", &alpha), "BETA": installed("1.0", &beta) },
            "configuredFor": text(&data_dir),
            "completed": true,
            "presets": {}
        })
        .to_string(),
    );
    let running = Arc::new(Mutex::new("\"alpha.exe\",\"1\"\r\n".to_string()));
    let extra = |d: &mut EmulatorSetupDeps| {
        alpha_changed(d);
        d.run = Some(tasklist_runner(running.clone()));
    };
    // ALPHA is running: left for the next start, its version not recorded.
    let (first, first_calls) = fake_modules(None);
    let one = fx.make(first, FakeSettings::new(), extra);
    one.service.startup().await;
    drop(one.service.dispose());
    assert!(first_calls.lock().configure.is_empty());
    assert!(fx.read_manifest().await["configured"]
        .get("ALPHA")
        .is_none());
    // Closed: ALPHA alone is configured again (BETA keeps the folder settings its user may have changed).
    running.lock().clear();
    let (second, second_calls) = fake_modules(None);
    let two = fx.make(second, FakeSettings::new(), extra);
    two.service.startup().await;
    drop(two.service.dispose());
    assert_eq!(
        second_calls.lock().configured_for(),
        vec![("ALPHA".to_string(), data_dir.clone())]
    );
    assert_eq!(
        fx.read_manifest().await["configured"],
        json!({ "ALPHA": 2 })
    );
    // Once done, the next start leaves them alone.
    let (third, third_calls) = fake_modules(None);
    let three = fx.make(third, FakeSettings::new(), extra);
    three.service.startup().await;
    drop(three.service.dispose());
    assert!(third_calls.lock().configure.is_empty());
}

#[tokio::test]
async fn updates_an_outdated_emulator_when_the_process_list_cannot_be_read_instead_of_holding_it_forever(
) {
    let fx = Fx::new();
    let data_dir = fx.data_dir();
    let alpha = put_exe(&fx.root(), "Alpha", "alpha.exe");
    fx.write_manifest(
        json!({
            "completed": true,
            "configuredFor": text(&data_dir),
            "installed": { "ALPHA": installed("1.0", &alpha) }
        }),
        &fx.root(),
    );
    let (modules, calls) = fake_modules(None);
    let made = fx.make(modules, FakeSettings::new(), |d| {
        alpha_changed(d);
        d.run = Some(runner(|_, _| RunnerResult {
            code: Some(1),
            stdout: String::new(),
            stderr: "tasklist failed".to_string(),
        }));
    });
    made.service.startup().await;
    drop(made.service.dispose());
    assert_eq!(calls.lock().configured_ids(), ids(&["ALPHA"]));
    assert_eq!(fx.read_manifest().await["configured"]["ALPHA"], json!(2));
}

#[tokio::test]
async fn uses_one_data_folder_for_a_whole_run_then_reconfigures_for_one_changed_meanwhile() {
    let fx = Fx::new();
    let (mut modules, calls) = fake_modules(None);
    let settings = FakeSettings::new();
    let bios_dirs: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    modules.sync_bios = Some(Arc::new({
        let bios_dirs = bios_dirs.clone();
        move |ctx| {
            bios_dirs.lock().push(ctx.data_dir.clone());
            async { Ok(Vec::new()) }.boxed()
        }
    }));
    let configure = modules.configure_emulator.clone().unwrap();
    let new_dir = fx.dir.join("Moved");
    modules.configure_emulator = Some(Arc::new({
        let (settings, new_dir) = (settings.clone(), new_dir.clone());
        move |id: String, ctx| {
            if settings.get().library.emulation_dir.is_none() {
                settings.move_data_dir(&new_dir);
            }
            configure(id, ctx)
        }
    }));
    let made = fx.make(modules, settings, |_| {});
    made.service.setup(None).await;
    let old_dir = fx.data_dir();
    let first_two: Vec<PathBuf> = calls
        .lock()
        .configure
        .iter()
        .take(2)
        .map(|c| c.2.clone())
        .collect();
    assert_eq!(first_two, vec![old_dir.clone(), old_dir.clone()]);
    assert_eq!(bios_dirs.lock()[0], old_dir);
    wait_until("the manifest to name the new data folder", 5000, || async {
        fx.read_manifest().await["configuredFor"] == json!(text(&new_dir))
    })
    .await;
    let mut moved: Vec<String> = calls
        .lock()
        .configure
        .iter()
        .filter(|c| c.2 == new_dir)
        .map(|c| c.0.clone())
        .collect();
    moved.sort();
    assert_eq!(moved, ids(&["ALPHA", "BETA"]));
    wait_until("the BIOS sync of the new folder", 5000, || async {
        bios_dirs.lock().contains(&new_dir)
    })
    .await;
    drop(made.service.dispose());
}

// --- root choice -----------------------------------------------------------------------------------------------------

#[tokio::test]
async fn root_choice_never_uses_a_folder_under_program_files() {
    let fx = Fx::new();
    let (modules, _) = fake_modules(None);
    let made = fx.make(modules, FakeSettings::new(), |d| {
        d.program_files_dirs = Some(vec![PathBuf::from(format!(
            "{}\\",
            text(&fx.exe_dir).to_uppercase()
        ))]);
    });
    let status = made.service.setup(Some(&ids(&["BETA"]))).await;
    assert_eq!(status.root, text(fx.fallback_root()));
    assert!(!exists(fx.root()));
}

#[tokio::test]
async fn root_choice_prefers_a_root_that_already_holds_an_install() {
    let fx = Fx::new();
    let fallback = fx.fallback_root();
    let alpha = put_exe(&fallback, "Alpha", "alpha.exe");
    fx.write_manifest(
        json!({ "installed": { "ALPHA": installed("1.0", &alpha) } }),
        &fallback,
    );
    let (modules, calls) = fake_modules(None);
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    let status = made.service.setup(None).await;
    assert_eq!(status.root, text(&fallback));
    assert_eq!(calls.lock().resolve, vec!["https://example.test/beta.7z"]);
    assert!(read_manifest_of(&fallback).await["installed"]["BETA"].is_object());
}

#[tokio::test]
async fn root_choice_keeps_the_manifest_found_at_creation_when_the_chosen_root_has_none() {
    let fx = Fx::new();
    let fallback = fx.fallback_root();
    let elsewhere = put_exe(&fx.dir.join("elsewhere"), "Alpha", "alpha.exe");
    // Its exe is not under the fallback root, so the preferred root is chosen.
    fx.write_manifest(
        json!({ "completed": true, "installed": { "ALPHA": installed("1.0", &elsewhere) } }),
        &fallback,
    );
    let (modules, calls) = fake_modules(None);
    let made = fx.make(modules, FakeSettings::new(), |_| {});
    assert_eq!(made.service.status().await.root, text(fx.root()));
    assert_eq!(made.service.managed_exe("ALPHA"), Some(elsewhere));
    // This root's setup is not done: startup installs here.
    made.service.startup().await;
    drop(made.service.dispose());
    let mut resolved = calls.lock().resolve.clone();
    resolved.sort();
    assert_eq!(
        resolved,
        vec![
            "https://example.test/alpha.zip",
            "https://example.test/beta.7z"
        ]
    );
    assert_eq!(fx.read_manifest().await["completed"], json!(true));
}

// --- fullscreen and controller presets -------------------------------------------------------------------------------

/// A manifest as PlayOut 0.1.82 wrote it (no presets field), with both emulators installed.
fn existing_install(fx: &Fx, extra: Value) {
    let mut installed = serde_json::Map::new();
    for spec in catalog() {
        let exe = put_exe(&fx.root(), &spec.folder, &spec.exe);
        installed.insert(
            spec.id.clone(),
            json!({ "version": "1", "exe": text(&exe), "installedAt": "then" }),
        );
    }
    let mut manifest = json!({
        "version": 1,
        "installed": installed,
        "configuredFor": text(fx.data_dir()),
        "completed": true
    });
    for (key, value) in extra.as_object().unwrap() {
        manifest[key] = value.clone();
    }
    write(
        fx.root().join(".playout").join("emulators.json"),
        manifest.to_string(),
    );
}

/// One emulator's presets made of a function of the context.
fn preset<F>(f: F) -> PresetFn
where
    F: for<'a> Fn(&'a PresetContext) -> BoxFuture<'a, anyhow::Result<()>> + Send + Sync + 'static,
{
    Arc::new(f)
}

type Applied = Arc<Mutex<Vec<(String, PresetContext)>>>;

/// Presets of `of` that record their calls; the ones in `fail` fail with 'locked file'.
fn presets_recorder(of: &[&str], fail: &[&str]) -> (IndexMap<String, PresetFn>, Applied) {
    let applied: Applied = Arc::default();
    let mut presets: IndexMap<String, PresetFn> = IndexMap::new();
    for id in of {
        let (id, applied) = (id.to_string(), applied.clone());
        let fails = fail.contains(&id.as_str());
        presets.insert(
            id.clone(),
            preset(move |ctx| {
                applied.lock().push((id.clone(), ctx.clone()));
                async move {
                    if fails {
                        anyhow::bail!("locked file");
                    }
                    Ok(())
                }
                .boxed()
            }),
        );
    }
    (presets, applied)
}

fn applied_ids(applied: &Applied) -> Vec<String> {
    applied.lock().iter().map(|(id, _)| id.clone()).collect()
}

/// `applied.map((a) => [a.id, a.ctx.firstTime])`.
fn applied_first_times(applied: &Applied) -> Vec<(String, bool)> {
    applied
        .lock()
        .iter()
        .map(|(id, ctx)| (id.clone(), ctx.first_time))
        .collect()
}

#[tokio::test]
async fn applies_the_presets_right_after_installing_with_first_time_and_records_the_version() {
    let fx = Fx::new();
    let (presets, applied) = presets_recorder(&["ALPHA", "BETA"], &[]);
    let start_hidden: StartHidden = Arc::new(
        |_: &Path, _: &[String], _: StartHiddenOptions| -> Box<dyn HiddenProcess> {
            panic!("no program is started")
        },
    );
    let (service, _) = fx.make_presets(presets, |d| d.start_hidden = Some(start_hidden.clone()));
    service.setup(None).await;
    drop(service.dispose());
    let mut applied_to = applied_ids(&applied);
    applied_to.sort();
    assert_eq!(applied_to, ids(&["ALPHA", "BETA"]));
    let alpha = applied
        .lock()
        .iter()
        .find(|(id, _)| id == "ALPHA")
        .unwrap()
        .1
        .clone();
    assert!(alpha.first_time);
    assert_eq!(alpha.emu_dir, fx.root().join("Alpha"));
    assert_eq!(alpha.data_dir, fx.data_dir());
    assert!(Arc::ptr_eq(&alpha.start_hidden, &start_hidden));
    assert_eq!(
        fx.read_manifest().await["presets"],
        json!({ "ALPHA": 1, "BETA": 1 })
    );
}

#[tokio::test]
async fn applies_them_once_at_startup_to_emulators_installed_before_the_presets_existed() {
    let fx = Fx::new();
    existing_install(&fx, json!({}));
    let (presets, applied) = presets_recorder(&["ALPHA", "BETA"], &[]);
    let (first, _) = fx.make_presets(presets.clone(), |_| {});
    first.startup().await;
    drop(first.dispose());
    assert_eq!(
        applied_first_times(&applied),
        vec![("ALPHA".to_string(), true), ("BETA".to_string(), true)]
    );
    assert_eq!(
        fx.read_manifest().await["presets"],
        json!({ "ALPHA": 1, "BETA": 1 })
    );

    // Idempotent across launches: nothing to do the second time.
    applied.lock().clear();
    let (second, _) = fx.make_presets(presets, |_| {});
    second.startup().await;
    drop(second.dispose());
    assert!(applied.lock().is_empty());
}

#[tokio::test]
async fn runs_again_with_first_time_false_when_the_presets_version_is_newer_than_the_recorded_one()
{
    let fx = Fx::new();
    existing_install(&fx, json!({ "presets": { "ALPHA": 1, "BETA": 2 } }));
    let (presets, applied) = presets_recorder(&["ALPHA", "BETA"], &[]);
    let (service, _) = fx.make_presets(presets, |d| d.presets_version = Some(2));
    service.startup().await;
    drop(service.dispose());
    assert_eq!(
        applied_first_times(&applied),
        vec![("ALPHA".to_string(), false)]
    );
    assert_eq!(
        fx.read_manifest().await["presets"],
        json!({ "ALPHA": 2, "BETA": 2 })
    );
}

#[tokio::test]
async fn turns_a_preset_failure_into_a_notice_keeps_the_install_and_retries_at_the_next_launch() {
    let fx = Fx::new();
    let (presets, applied) = presets_recorder(&["ALPHA", "BETA"], &["ALPHA"]);
    let (service, _) = fx.make_presets(presets, |_| {});
    let status = service.setup(None).await;
    assert_eq!(states(&status), vec!["installed", "installed"]);
    assert!(status.notices.contains(
        &"Alpha was set up, but its fullscreen and controller settings could not be applied: locked file"
            .to_string()
    ));
    assert_eq!(fx.read_manifest().await["presets"], json!({ "BETA": 1 }));
    applied.lock().clear();
    service.startup().await;
    drop(service.dispose());
    assert_eq!(
        applied_first_times(&applied),
        vec![("ALPHA".to_string(), true)]
    );
}

#[tokio::test]
async fn skips_an_emulator_whose_exe_name_is_running_and_applies_it_at_the_next_launch() {
    let fx = Fx::new();
    existing_install(&fx, json!({}));
    let (presets, applied) = presets_recorder(&["ALPHA", "BETA"], &[]);
    let running = Arc::new(Mutex::new(
        "\"ALPHA.EXE\",\"1234\",\"Console\",\"1\",\"10,000 K\"\r\n\"other.exe\",\"5\",\"Console\",\"1\",\"1 K\"\r\n"
            .to_string(),
    ));
    let run_calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let (service, _) = fx.make_presets(presets, |d| {
        let running = running.clone();
        d.run = Some(recording_runner(&run_calls, move |file| {
            if file == "tasklist" {
                running.lock().clone()
            } else {
                String::new()
            }
        }));
    });
    service.startup().await;
    assert_eq!(applied_ids(&applied), ids(&["BETA"]));
    // Read per emulator: before ALPHA, before BETA and after BETA.
    let tasklists = run_calls
        .lock()
        .iter()
        .filter(|call| call[0] == "tasklist")
        .count();
    assert_eq!(tasklists, 3);
    assert_eq!(fx.read_manifest().await["presets"], json!({ "BETA": 1 }));

    running.lock().clear();
    service.startup().await;
    drop(service.dispose());
    assert_eq!(applied_ids(&applied), ids(&["BETA", "ALPHA"]));
}

#[tokio::test]
async fn does_not_record_an_emulator_started_while_its_presets_ran_nor_a_deferred_one_no_notice() {
    let fx = Fx::new();
    existing_install(&fx, json!({}));
    let running = Arc::new(Mutex::new(String::new()));
    let alpha_started = Arc::new(AtomicBool::new(false));
    let applied: Arc<Mutex<Vec<String>>> = Arc::default();
    // PORT-NOTE: TypeScript replaced `presets.BETA` in the record the service holds; here BETA's preset changes its
    // behaviour when `beta_works` is set.
    let beta_works = Arc::new(AtomicBool::new(false));
    let first_times: Arc<Mutex<Vec<bool>>> = Arc::default();
    let mut presets: IndexMap<String, PresetFn> = IndexMap::new();
    presets.insert(
        "ALPHA".to_string(),
        preset({
            let (running, alpha_started, applied) =
                (running.clone(), alpha_started.clone(), applied.clone());
            move |_ctx| {
                // The user starts Alpha while its presets run (first pass only).
                if !alpha_started.swap(true, Ordering::SeqCst) {
                    *running.lock() =
                        "\"alpha.exe\",\"1\",\"Console\",\"1\",\"1 K\"\r\n".to_string();
                }
                applied.lock().push("ALPHA".to_string());
                async { Ok(()) }.boxed()
            }
        }),
    );
    presets.insert(
        "BETA".to_string(),
        preset({
            let (applied, beta_works, first_times) =
                (applied.clone(), beta_works.clone(), first_times.clone());
            move |ctx| {
                let works = beta_works.load(Ordering::SeqCst);
                if works {
                    first_times.lock().push(ctx.first_time);
                }
                applied.lock().push("BETA".to_string());
                async move {
                    if works {
                        Ok(())
                    } else {
                        Err(PresetDeferredError::new("Beta is running").into())
                    }
                }
                .boxed()
            }
        }),
    );
    let (service, _) = fx.make_presets(presets, |d| {
        d.run = Some(tasklist_runner(running.clone()));
    });
    service.startup().await;
    let status = service.status().await;
    assert_eq!(*applied.lock(), ids(&["ALPHA", "BETA"]));
    // Beta's deferred run is remembered (0): retried, but no longer as the first time.
    assert_eq!(fx.read_manifest().await["presets"], json!({ "BETA": 0 }));
    assert!(!status
        .notices
        .iter()
        .any(|n| n.contains("could not be applied")));

    running.lock().clear();
    applied.lock().clear();
    beta_works.store(true, Ordering::SeqCst);
    service.startup().await;
    assert_eq!(*first_times.lock(), vec![false]);
    drop(service.dispose());
    assert_eq!(*applied.lock(), ids(&["ALPHA", "BETA"]));
    assert_eq!(
        fx.read_manifest().await["presets"],
        json!({ "ALPHA": 1, "BETA": 1 })
    );
}

#[tokio::test]
async fn gives_a_reinstalled_deleted_emulator_folder_the_presets_again_with_first_time() {
    let fx = Fx::new();
    existing_install(&fx, json!({ "presets": { "ALPHA": 1, "BETA": 1 } }));
    std::fs::remove_dir_all(fx.root().join("Alpha")).unwrap();
    let (presets, applied) = presets_recorder(&["ALPHA", "BETA"], &[]);
    let (service, _) = fx.make_presets(presets, |_| {});
    service.setup(Some(&ids(&["ALPHA"]))).await;
    drop(service.dispose());
    assert_eq!(
        applied_first_times(&applied),
        vec![("ALPHA".to_string(), true)]
    );
}

// --- a preconfigured Drive folder source -----------------------------------------------------------------------------

fn drive_spec(folder_id: &str, skip: Option<Vec<String>>) -> EmulatorSpec {
    EmulatorSpec {
        runtimes: Some(vec![RuntimeId::Vcredist]),
        ..spec(
            "GAMMA",
            "Gamma",
            "drive.exe",
            SourceSpec::DriveFolder {
                folder_id: folder_id.to_string(),
                skip,
            },
        )
    }
}

fn drive_catalog(drive: EmulatorSpec) -> Vec<EmulatorSpec> {
    vec![catalog().remove(1), drive]
}

fn default_drive_catalog() -> Vec<EmulatorSpec> {
    drive_catalog(drive_spec("f1", Some(vec!["log".to_string()])))
}

/// `Date.parse('2026-11-14T10:00:00Z')`.
fn november_14() -> Arc<dyn Fn() -> i64 + Send + Sync> {
    let at = chrono::DateTime::parse_from_rfc3339("2026-11-14T10:00:00Z")
        .unwrap()
        .timestamp_millis();
    Arc::new(move || at)
}

#[tokio::test]
async fn drive_downloads_the_folder_into_place_configures_it_records_the_source_and_applies_no_presets(
) {
    let fx = Fx::new();
    let (modules, calls) = fake_modules(None);
    let (presets, applied) = presets_recorder(&["BETA", "GAMMA"], &[]);
    let emitted: Arc<Mutex<Vec<EmulatorSetupProgress>>> = Arc::default();
    let (service, _) = fx.make_presets(presets.clone(), |d| {
        d.catalog = Some(default_drive_catalog());
        d.modules = Some(modules.clone());
        let emitted = emitted.clone();
        d.emit = Arc::new(move |p: EmulatorSetupProgress| emitted.lock().push(p));
        d.now = Some(november_14());
    });
    let status = service.setup(None).await;
    drop(service.dispose());
    assert_eq!(
        item_rows(&status),
        vec![
            row("BETA", "installed", "2.0"),
            row("GAMMA", "installed", "drive-2026-11-14")
        ]
    );
    assert_eq!(calls.lock().drive, ids(&["f1"]));
    // Only BETA went through the archive route.
    assert_eq!(calls.lock().resolve, vec!["https://example.test/beta.7z"]);
    // The runtimes the Drive emulator needs are still ensured.
    assert_eq!(calls.lock().runtimes, vec![vec![RuntimeId::Vcredist]]);
    let gamma = fx.root().join("Gamma");
    assert_eq!(read(gamma.join("drive.exe")).await, "exe");
    assert_eq!(
        read(gamma.join("config").join("mine.yml")).await,
        "preconfigured"
    );
    assert_eq!(
        read_json(gamma.join(".playout-drive.json")).await,
        json!({ "folderId": "f1", "version": "drive-2026-11-14" })
    );
    assert!(calls
        .lock()
        .configure
        .iter()
        .any(|c| c.0 == "GAMMA" && c.1 == gamma));
    assert_eq!(ls(fx.root()), vec![".playout", "Beta", "Gamma"]);
    let manifest = fx.read_manifest().await;
    assert_eq!(
        manifest["installed"]["GAMMA"]["source"],
        json!("drive-folder")
    );
    assert_eq!(
        manifest["installed"]["GAMMA"]["exe"],
        json!(text(gamma.join("drive.exe")))
    );
    assert_eq!(applied_ids(&applied), ids(&["BETA"]));
    assert_eq!(manifest["presets"], json!({ "BETA": 1 }));
    let emitted = emitted.lock().clone();
    assert!(emitted
        .iter()
        .any(|p| p.files_total == Some(2) && p.files_done == Some(1)));
    assert_eq!(emitted.last(), Some(&EmulatorSetupProgress::default()));

    // A newer presets version still leaves the Drive install alone (and gives BETA its update).
    applied.lock().clear();
    let (later, _) = fx.make_presets(presets, |d| {
        d.catalog = Some(default_drive_catalog());
        d.modules = Some(modules.clone());
        d.presets_version = Some(2);
    });
    later.startup().await;
    drop(later.dispose());
    assert_eq!(applied_ids(&applied), ids(&["BETA"]));
    assert_eq!(calls.lock().drive, ids(&["f1"]));
}

#[tokio::test]
async fn drive_fails_clearly_when_the_folder_has_no_exe_keeping_the_download_for_the_next_attempt()
{
    let fx = Fx::new();
    let (modules, _) = fake_modules(None);
    let (presets, _) = presets_recorder(&["BETA", "GAMMA"], &[]);
    let (service, _) = fx.make_presets(presets, |d| {
        d.catalog = Some(drive_catalog(drive_spec("no-exe", None)));
        d.modules = Some(modules);
    });
    let status = service.setup(Some(&ids(&["GAMMA"]))).await;
    drop(service.dispose());
    let gamma = status.items.iter().find(|i| i.id == "GAMMA").unwrap();
    assert_eq!(gamma.state.as_str(), "failed");
    assert_eq!(
        gamma.error.as_deref(),
        Some("drive.exe is not in the Drive folder")
    );
    assert!(!ls(fx.root()).contains(&"Gamma".to_string()));
    assert_eq!(
        read(
            fx.root()
                .join(".Gamma.drive")
                .join("config")
                .join("mine.yml")
        )
        .await,
        "preconfigured"
    );
    let manifest_file = fx.root().join(".playout").join("emulators.json");
    if exists(&manifest_file) {
        assert!(read_json(&manifest_file).await["installed"]
            .get("GAMMA")
            .is_none());
    }
}

#[tokio::test]
async fn drive_never_replaces_an_existing_install_which_keeps_getting_the_presets() {
    let fx = Fx::new();
    // GAMMA installed earlier from another source (a GitHub build): its exe is there, no Drive marker.
    write(fx.root().join("Gamma").join("drive.exe"), "github build");
    let (modules, calls) = fake_modules(None);
    let (presets, applied) = presets_recorder(&["BETA", "GAMMA"], &[]);
    let (service, _) = fx.make_presets(presets, |d| {
        d.catalog = Some(default_drive_catalog());
        d.modules = Some(modules);
    });
    service.startup().await;
    drop(service.dispose());
    assert!(calls.lock().drive.is_empty());
    assert_eq!(
        read(fx.root().join("Gamma").join("drive.exe")).await,
        "github build"
    );
    let manifest = fx.read_manifest().await;
    assert!(manifest["installed"]["GAMMA"].is_object());
    assert!(manifest["installed"]["GAMMA"].get("source").is_none());
    let mut applied_to = applied_ids(&applied);
    applied_to.sort();
    assert_eq!(applied_to, ids(&["BETA", "GAMMA"]));
}

#[tokio::test]
async fn drive_keeps_a_folder_of_the_users_own_install_that_lost_its_exe_aside_whole_before_the_drive_copy_goes_in(
) {
    let fx = Fx::new();
    // The user's GitHub build with its own settings; antivirus took its exe. No Drive marker.
    write(
        fx.root().join("Gamma").join("config").join("mine.yml"),
        "my own settings",
    );
    let (modules, calls) = fake_modules(None);
    let (presets, _) = presets_recorder(&["BETA", "GAMMA"], &[]);
    let (service, _) = fx.make_presets(presets, |d| {
        d.catalog = Some(default_drive_catalog());
        d.modules = Some(modules);
        d.now = Some(november_14());
    });
    service.setup(None).await;
    drop(service.dispose());
    assert_eq!(calls.lock().drive, ids(&["f1"]));
    assert_eq!(
        read(fx.root().join("Gamma").join("config").join("mine.yml")).await,
        "preconfigured"
    );
    assert_eq!(
        read(
            fx.root()
                .join("Gamma.playout-old-2026-11-14")
                .join("config")
                .join("mine.yml")
        )
        .await,
        "my own settings"
    );
}

#[tokio::test]
async fn drive_puts_the_drive_copy_over_an_earlier_drive_install_that_lost_its_exe_without_keeping_it_aside(
) {
    let fx = Fx::new();
    std::fs::create_dir_all(fx.root().join("Gamma").join("config")).unwrap();
    write(
        fx.root().join("Gamma").join(".playout-drive.json"),
        "{\"folderId\":\"f1\"}",
    );
    write(fx.root().join("Gamma").join("extra.txt"), "kept");
    let (modules, _) = fake_modules(None);
    let (presets, _) = presets_recorder(&["BETA", "GAMMA"], &[]);
    let (service, _) = fx.make_presets(presets, |d| {
        d.catalog = Some(default_drive_catalog());
        d.modules = Some(modules);
        d.now = Some(november_14());
    });
    service.setup(None).await;
    drop(service.dispose());
    assert_eq!(read(fx.root().join("Gamma").join("drive.exe")).await, "exe");
    assert_eq!(
        read(fx.root().join("Gamma").join("extra.txt")).await,
        "kept"
    );
    assert!(!ls(fx.root()).iter().any(|n| n.contains("playout-old")));
}

#[tokio::test]
async fn drive_recognises_a_drive_install_the_manifest_lost_by_its_marker() {
    let fx = Fx::new();
    write(fx.root().join("Gamma").join("drive.exe"), "exe");
    write(
        fx.root().join("Gamma").join(".playout-drive.json"),
        json!({ "folderId": "f1", "version": "drive-2026-11-01" }).to_string(),
    );
    let (modules, calls) = fake_modules(None);
    let (presets, applied) = presets_recorder(&["BETA", "GAMMA"], &[]);
    let (service, _) = fx.make_presets(presets, |d| {
        d.catalog = Some(default_drive_catalog());
        d.modules = Some(modules);
    });
    service.startup().await;
    drop(service.dispose());
    assert!(calls.lock().drive.is_empty());
    let manifest = fx.read_manifest().await;
    assert_eq!(
        manifest["installed"]["GAMMA"]["source"],
        json!("drive-folder")
    );
    assert_eq!(
        manifest["installed"]["GAMMA"]["version"],
        json!("drive-2026-11-01")
    );
    assert_eq!(applied_ids(&applied), ids(&["BETA"]));
}

// --- before_launch ---------------------------------------------------------------------------------------------------

fn ryujinx() -> EmulatorSpec {
    spec(
        "RYUJINX",
        "Ryujinx",
        "Ryujinx.exe",
        fixed("https://example.test/r.zip", "1", "z", "r.zip"),
    )
}

fn ryujinx_exe(fx: &Fx) -> PathBuf {
    fx.root().join("Ryujinx").join("Ryujinx.exe")
}

fn ryujinx_install(fx: &Fx) {
    write(ryujinx_exe(fx), "exe");
    write(
        fx.root().join(".playout").join("emulators.json"),
        json!({
            "version": 1,
            "installed": {
                "RYUJINX": { "version": "1", "exe": text(ryujinx_exe(fx)), "installedAt": "then" }
            },
            "configuredFor": null,
            "completed": true
        })
        .to_string(),
    );
}

fn no_presets() -> IndexMap<String, PresetFn> {
    IndexMap::new()
}

/// A `sleep` that returns at once and counts its calls.
fn counting_sleep() -> (SleepFn, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let sleep: SleepFn = Arc::new({
        let count = count.clone();
        move |_ms: u64| {
            count.fetch_add(1, Ordering::SeqCst);
            async {}.boxed()
        }
    });
    (sleep, count)
}

fn ended(ended_ms_ago: i64, pid: Option<u32>) -> Option<BeforeLaunchContext> {
    Some(BeforeLaunchContext {
        ended_ms_ago: Some(ended_ms_ago),
        pid,
    })
}

#[tokio::test]
async fn waits_for_a_pcsx2_that_is_still_closing_before_a_pcsx2_game_starts_its_memory_cards() {
    let fx = Fx::new();
    // `closing_checks`: how many more process lists still show PCSX2 (negative: every one).
    let closing_checks = Arc::new(AtomicI64::new(2));
    let tasklists = Arc::new(AtomicUsize::new(0));
    let (sleep, slept) = counting_sleep();
    let (service, _) = fx.make_presets(no_presets(), |d| {
        d.catalog = Some(Vec::new());
        d.sleep = Some(sleep);
        let (closing_checks, tasklists) = (closing_checks.clone(), tasklists.clone());
        d.run = Some(runner(move |file, _| {
            if file != "tasklist" {
                return ok("");
            }
            tasklists.fetch_add(1, Ordering::SeqCst);
            let left = closing_checks.load(Ordering::SeqCst);
            let still_there = left != 0;
            if left > 0 {
                closing_checks.store(left - 1, Ordering::SeqCst);
            }
            ok(if still_there {
                "\"pcsx2-qt.exe\",\"4242\",\"Console\",\"1\",\"90,000 K\"\r\n"
            } else {
                ""
            })
        }));
    });
    let exe = fx.dir.join("PCSX2").join("pcsx2-qt.exe");
    let rom = text(fx.dir.join("Game.chd"));
    // A PCSX2 game ended a moment ago: its PCSX2 is still saving to the memory cards.
    service
        .before_launch("PCSX2", &exe, Some(&rom), ended(0, None))
        .await
        .unwrap();
    assert_eq!(tasklists.load(Ordering::SeqCst), 3);
    assert_eq!(slept.load(Ordering::SeqCst), 2);
    assert!(!fx.logs.has(Level::WARN, "still running"));

    // One that never closes: launched anyway after what is left of the 15 s.
    closing_checks.store(-1, Ordering::SeqCst);
    slept.store(0, Ordering::SeqCst);
    service
        .before_launch("PCSX2", &exe, Some(&rom), ended(5000, None))
        .await
        .unwrap();
    assert_eq!(slept.load(Ordering::SeqCst), 20);
    assert!(fx
        .logs
        .has(Level::WARN, "still running 10000 ms after its game ended"));

    // No PCSX2 game ended lately (a PCSX2 the user opened, or one still playing): no wait at all.
    slept.store(0, Ordering::SeqCst);
    service
        .before_launch("PCSX2", &exe, Some(&rom), None)
        .await
        .unwrap();
    service
        .before_launch("PCSX2", &exe, Some(&rom), ended(60_000, None))
        .await
        .unwrap();
    assert_eq!(slept.load(Ordering::SeqCst), 0);
    drop(service.dispose());
}

#[tokio::test]
async fn probes_the_ended_game_own_process_instead_of_reading_the_process_list() {
    let fx = Fx::new();
    let tasklists = Arc::new(AtomicUsize::new(0));
    let alive = Arc::new(AtomicI64::new(2));
    let probes = Arc::new(AtomicUsize::new(0));
    let (sleep, slept) = counting_sleep();
    let (service, _) = fx.make_presets(no_presets(), |d| {
        d.catalog = Some(Vec::new());
        d.sleep = Some(sleep);
        let (alive, probes) = (alive.clone(), probes.clone());
        d.is_pid_alive = Some(Arc::new(move |pid: u32| {
            probes.fetch_add(1, Ordering::SeqCst);
            pid == 4242 && alive.fetch_sub(1, Ordering::SeqCst) > 0
        }));
        let tasklists = tasklists.clone();
        d.run = Some(runner(move |file, _| {
            if file == "tasklist" {
                tasklists.fetch_add(1, Ordering::SeqCst);
            }
            ok("")
        }));
    });
    let exe = fx.dir.join("PCSX2").join("pcsx2-qt.exe");
    let rom = text(fx.dir.join("Game.chd"));
    service
        .before_launch("PCSX2", &exe, Some(&rom), ended(0, Some(4242)))
        .await
        .unwrap();
    assert_eq!(probes.load(Ordering::SeqCst), 3);
    assert_eq!(slept.load(Ordering::SeqCst), 2);
    assert_eq!(tasklists.load(Ordering::SeqCst), 0);
    drop(service.dispose());
}

// --- before_launch: PCSX2 game list ----------------------------------------------------------------------------------

fn pcsx2() -> EmulatorSpec {
    spec(
        "PCSX2",
        "PCSX2",
        "pcsx2-qt.exe",
        fixed("https://example.test/p.7z", "1", "p", "p.7z"),
    )
}

/// The folders of the PCSX2 tests (their `beforeEach`).
struct Ps2 {
    fx: Fx,
    rom: PathBuf,
}

impl Ps2 {
    fn new() -> Ps2 {
        let fx = Fx::new();
        let emu_dir = fx.root().join("PCSX2");
        std::fs::create_dir_all(emu_dir.join("cache")).unwrap();
        write(emu_dir.join("pcsx2-qt.exe"), "exe");
        write(
            emu_dir.join("inis").join("PCSX2.ini"),
            "[UI]\nStartBigPictureMode = true\n\n[Folders]\nCache = cache\n",
        );
        write(
            fx.root().join(".playout").join("emulators.json"),
            json!({
                "version": 1,
                "installed": {
                    "PCSX2": {
                        "version": "1",
                        "exe": text(emu_dir.join("pcsx2-qt.exe")),
                        "installedAt": "then"
                    }
                },
                "configuredFor": null,
                "completed": true,
                "presets": { "PCSX2": 1 }
            })
            .to_string(),
        );
        let rom = fx.dir.join("roms").join("ps2").join("Game.chd");
        write(&rom, "disc");
        Ps2 { fx, rom }
    }

    fn emu_dir(&self) -> PathBuf {
        self.fx.root().join("PCSX2")
    }

    fn exe(&self) -> PathBuf {
        self.emu_dir().join("pcsx2-qt.exe")
    }

    fn rom_text(&self) -> String {
        text(&self.rom)
    }

    async fn ini(&self) -> String {
        read(self.emu_dir().join("inis").join("PCSX2.ini")).await
    }

    fn cache_file(&self) -> PathBuf {
        self.emu_dir().join("cache").join("gamelist.cache")
    }

    fn marker_file(&self) -> PathBuf {
        self.emu_dir().join(".playout-scan-restore.json")
    }

    /// A service with the PCSX2 catalog, the fake hidden PCSX2 and a 5 ms pre-warm delay.
    fn make(
        &self,
        fake: &FakeStart,
        extra: impl FnOnce(&mut EmulatorSetupDeps),
    ) -> EmulatorSetupService {
        let (service, _) = self.fx.make_presets(no_presets(), |d| {
            d.catalog = Some(vec![pcsx2()]);
            d.start_hidden = Some(fake.start_hidden.clone());
            d.now = Some(Arc::new(|| 60_000));
            d.prewarm_delay_ms = Some(5);
            extra(d);
        });
        service
    }

    fn roms_fn(&self) -> Arc<dyn Fn() -> Vec<String> + Send + Sync> {
        let rom = self.rom_text();
        Arc::new(move || vec![rom.clone()])
    }
}

fn len_str(s: &str) -> Vec<u8> {
    let mut out = (s.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(s.as_bytes());
    out
}

/// A gamelist.cache with one record of `path` (GameList.cpp WriteEntryToCache).
fn cache_of(path: &Path) -> Vec<u8> {
    let modified = std::fs::metadata(path)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut tail = [0u8; 23];
    tail[10..18].copy_from_slice(&modified.to_le_bytes());
    tail[18..22].copy_from_slice(&0x1234u32.to_le_bytes());
    let mut out = Vec::new();
    out.extend_from_slice(&0x4543_4c47u32.to_le_bytes());
    out.extend_from_slice(&34u32.to_le_bytes());
    out.extend(len_str(&text(path)));
    out.extend(len_str("SLUS-00001"));
    out.extend(len_str("Game"));
    out.extend(len_str(""));
    out.extend(len_str(""));
    out.extend_from_slice(&tail);
    out
}

struct FakeStart {
    start_hidden: StartHidden,
    started: Arc<AtomicUsize>,
    closed: Arc<AtomicUsize>,
}

impl FakeStart {
    fn started(&self) -> usize {
        self.started.load(Ordering::SeqCst)
    }

    fn closed(&self) -> usize {
        self.closed.load(Ordering::SeqCst)
    }

    async fn wait_started(&self, count: usize, timeout_ms: u64) {
        wait_until("the hidden PCSX2 to start", timeout_ms, || async {
            self.started() == count
        })
        .await;
    }
}

struct FakeProcess {
    /// `None` while it runs; then `Some(exit code)`.
    exit: watch::Sender<Option<Option<i32>>>,
    timer: CancellationToken,
    closed: Arc<AtomicUsize>,
}

impl FakeProcess {
    fn exit_with(&self, code: Option<i32>) {
        self.exit.send_if_modified(|exited| {
            if exited.is_some() {
                return false;
            }
            *exited = Some(code);
            true
        });
    }
}

#[async_trait]
impl HiddenProcess for FakeProcess {
    async fn exited(&self) -> Option<i32> {
        let mut exit = self.exit.subscribe();
        loop {
            if let Some(code) = *exit.borrow_and_update() {
                return code;
            }
            if exit.changed().await.is_err() {
                return None;
            }
        }
    }

    async fn stop(&self) {
        self.exit_with(None);
    }

    async fn close(&self) {
        self.timer.cancel();
        self.closed.fetch_add(1, Ordering::SeqCst);
        self.exit_with(Some(0));
    }
}

/// A hidden PCSX2 that lists the game after 10 ms (when `scans`) and exits when asked to close.
fn fake_start(ps2: &Ps2, scans: bool) -> FakeStart {
    let started = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(AtomicUsize::new(0));
    let (cache_file, rom) = (ps2.cache_file(), ps2.rom.clone());
    let start_hidden: StartHidden = Arc::new({
        let (started, closed) = (started.clone(), closed.clone());
        move |_: &Path, _: &[String], _: StartHiddenOptions| -> Box<dyn HiddenProcess> {
            started.fetch_add(1, Ordering::SeqCst);
            let timer = CancellationToken::new();
            if scans {
                let (timer, cache_file, rom) = (timer.clone(), cache_file.clone(), rom.clone());
                tokio::spawn(async move {
                    tokio::select! {
                        _ = timer.cancelled() => {}
                        _ = tokio::time::sleep(Duration::from_millis(10)) => {
                            std::fs::write(&cache_file, cache_of(&rom)).unwrap();
                        }
                    }
                });
            }
            Box::new(FakeProcess {
                exit: watch::channel(None).0,
                timer,
                closed: closed.clone(),
            })
        }
    });
    FakeStart {
        start_hidden,
        started,
        closed,
    }
}

#[tokio::test]
async fn starts_a_game_pcsx2_does_not_list_at_once_and_scans_it_in_the_background_once_nothing_runs(
) {
    let ps2 = Ps2::new();
    let t = Arc::new(AtomicI64::new(0));
    let game_running = Arc::new(AtomicBool::new(false));
    let fake = fake_start(&ps2, true);
    let tasklists = Arc::new(AtomicUsize::new(0));
    let service = ps2.make(&fake, |d| {
        let t = t.clone();
        d.now = Some(Arc::new(move || t.load(Ordering::SeqCst)));
        let game_running = game_running.clone();
        d.is_game_running = Some(Arc::new(move || game_running.load(Ordering::SeqCst)));
        let tasklists = tasklists.clone();
        d.run = Some(runner(move |file, _| {
            if file == "tasklist" {
                tasklists.fetch_add(1, Ordering::SeqCst);
            }
            ok("")
        }));
    });
    let rom = ps2.rom_text();
    service
        .before_launch("PCSX2", &ps2.exe(), Some(&rom), None)
        .await
        .unwrap();
    // The launch only added the folder (one process list before that write); no hidden PCSX2.
    assert_eq!(fake.started(), 0);
    assert_eq!(tasklists.load(Ordering::SeqCst), 1);
    assert!(ps2
        .ini()
        .await
        .contains(&format!("Paths = {}", text(ps2.rom.parent().unwrap()))));

    // Right after a launch, or while the game runs: no scan.
    game_running.store(true, Ordering::SeqCst);
    service.prewarm_pcsx2();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fake.started(), 0);
    game_running.store(false, Ordering::SeqCst);
    t.store(10_000, Ordering::SeqCst);
    service.prewarm_pcsx2();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fake.started(), 0);

    // The session ended and the launch is long past: the background scan lists the game.
    t.store(60_000, Ordering::SeqCst);
    service.prewarm_pcsx2();
    wait_until("the hidden PCSX2 to be closed", 5000, || async {
        fake.closed() == 1
    })
    .await;
    wait_until("the scan's settings to be put back", 5000, || async {
        ps2.ini().await.contains("StartBigPictureMode = true")
    })
    .await;
    // Listed now: the next launch takes no process list at all.
    tasklists.store(0, Ordering::SeqCst);
    service
        .before_launch("PCSX2", &ps2.exe(), Some(&rom), None)
        .await
        .unwrap();
    assert_eq!(tasklists.load(Ordering::SeqCst), 0);
    assert_eq!(fake.started(), 1);
    drop(service.dispose());
}

#[tokio::test]
async fn a_launch_stops_a_background_scan_and_its_settings_are_back_before_the_launch_step_ends() {
    let ps2 = Ps2::new();
    let t = Arc::new(AtomicI64::new(60_000));
    let fake = fake_start(&ps2, false);
    let service = ps2.make(&fake, |d| {
        let t = t.clone();
        d.now = Some(Arc::new(move || t.load(Ordering::SeqCst)));
        d.pcsx2_roms = Some(ps2.roms_fn());
    });
    service.prewarm_pcsx2();
    fake.wait_started(1, 5000).await;
    assert!(ps2.ini().await.contains("StartBigPictureMode = false"));
    t.fetch_add(1, Ordering::SeqCst);
    service
        .before_launch("PCSX2", &ps2.exe(), Some(&ps2.rom_text()), None)
        .await
        .unwrap();
    assert_eq!(fake.closed(), 1);
    assert!(ps2.ini().await.contains("StartBigPictureMode = true"));
    assert!(!exists(ps2.marker_file()));
    assert!(ps2.fx.logs.has(Level::INFO, "pre-warm stopped"));
    drop(service.dispose());
}

#[tokio::test]
async fn runs_another_pass_when_one_is_asked_for_while_a_pass_runs() {
    let ps2 = Ps2::new();
    let fake = fake_start(&ps2, false);
    let service = ps2.make(&fake, |d| {
        // The hidden scan gives up after its minimum (2 s).
        d.prewarm_scan_timeout_ms = Some(100);
        d.pcsx2_roms = Some(ps2.roms_fn());
    });
    service.prewarm_pcsx2();
    fake.wait_started(1, 5000).await;
    // Asked again (a library scan) while the first pass scans: not dropped.
    service.prewarm_pcsx2();
    fake.wait_started(2, 10_000).await;
    service.dispose().await;
}

#[tokio::test]
async fn setup_stops_a_background_scan_before_it_runs_and_the_pass_comes_back_once_setup_is_done() {
    let ps2 = Ps2::new();
    let fake = fake_start(&ps2, false);
    let service = ps2.make(&fake, |d| d.pcsx2_roms = Some(ps2.roms_fn()));
    service.prewarm_pcsx2();
    fake.wait_started(1, 5000).await;
    service.setup(Some(&ids(&["PCSX2"]))).await;
    assert_eq!(fake.closed(), 1);
    assert!(ps2.fx.logs.has(Level::INFO, "pre-warm stopped (setup)"));
    fake.wait_started(2, 5000).await;
    service.dispose().await;
    assert_eq!(fake.closed(), 2);
}

#[tokio::test]
async fn quitting_closes_a_background_scan_and_puts_its_settings_back_before_dispose_resolves() {
    let ps2 = Ps2::new();
    let fake = fake_start(&ps2, false);
    let service = ps2.make(&fake, |d| d.pcsx2_roms = Some(ps2.roms_fn()));
    service.prewarm_pcsx2();
    fake.wait_started(1, 5000).await;
    assert!(ps2.ini().await.contains("StartBigPictureMode = false"));
    let began = Instant::now();
    service.dispose().await;
    assert!(began.elapsed() < Duration::from_millis(DISPOSE_WAIT_MS));
    assert_eq!(fake.closed(), 1);
    assert!(ps2.ini().await.contains("StartBigPictureMode = true"));
    assert!(!exists(ps2.marker_file()));
}

const USER_PCSX2: &str = "\"pcsx2-qt.exe\",\"999\",\"Console\",\"1\",\"100,000 K\"\r\n";

#[tokio::test]
async fn a_pcsx2_the_user_starts_stops_the_background_scan_its_settings_go_back_at_the_next_pass_once_it_is_closed(
) {
    let ps2 = Ps2::new();
    let fake = fake_start(&ps2, false);
    let user_pcsx2 = Arc::new(AtomicBool::new(false));
    let roms = Arc::new(Mutex::new(vec![ps2.rom_text()]));
    let tasklist_args: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let service = ps2.make(&fake, |d| {
        let roms = roms.clone();
        d.pcsx2_roms = Some(Arc::new(move || roms.lock().clone()));
        let (user_pcsx2, tasklist_args) = (user_pcsx2.clone(), tasklist_args.clone());
        d.run = Some(runner(move |file, args| {
            if file == "tasklist" {
                tasklist_args.lock().push(args.to_vec());
            }
            ok(if file == "tasklist" && user_pcsx2.load(Ordering::SeqCst) {
                USER_PCSX2
            } else {
                ""
            })
        }));
    });
    service.prewarm_pcsx2();
    fake.wait_started(1, 5000).await;
    user_pcsx2.store(true, Ordering::SeqCst);
    wait_until("the hidden PCSX2 to be closed", 6000, || async {
        fake.closed() == 1
    })
    .await;
    wait_until("the pass to say why it stopped", 5000, || async {
        ps2.fx.logs.has(Level::INFO, "another PCSX2 runs")
    })
    .await;
    // The scan's check names the image only.
    assert!(tasklist_args.lock().contains(&ids(&[
        "/FO",
        "CSV",
        "/NH",
        "/FI",
        "IMAGENAME eq pcsx2-qt.exe"
    ])));
    assert!(ps2.ini().await.contains("StartBigPictureMode = false"));
    assert!(exists(ps2.marker_file()));
    // The user closed it; the next pass (a session's end, a library scan) puts the settings back first.
    user_pcsx2.store(false, Ordering::SeqCst);
    roms.lock().clear();
    service.prewarm_pcsx2();
    wait_until("the marker to be gone", 5000, || async {
        !exists(ps2.marker_file())
    })
    .await;
    assert!(ps2.ini().await.contains("StartBigPictureMode = true"));
    service.dispose().await;
}

/// A service whose background scan the user's PCSX2 stops (the marker stays); the restore check runs every 50 ms.
async fn stopped_by_user_pcsx2(
    ps2: &Ps2,
) -> (EmulatorSetupService, Arc<AtomicBool>, Arc<AtomicUsize>) {
    let fake = fake_start(ps2, false);
    let user_running = Arc::new(AtomicBool::new(false));
    let checks = Arc::new(AtomicUsize::new(0));
    let service = ps2.make(&fake, |d| {
        d.restore_check_ms = Some(50);
        d.pcsx2_roms = Some(ps2.roms_fn());
        let (user_running, checks) = (user_running.clone(), checks.clone());
        d.run = Some(runner(move |file, args| {
            // The follow-up's check: the plain image filter, without a PID filter.
            if file == "tasklist" && !args.iter().any(|a| a.starts_with("PID")) {
                checks.fetch_add(1, Ordering::SeqCst);
            }
            ok(
                if file == "tasklist" && user_running.load(Ordering::SeqCst) {
                    USER_PCSX2
                } else {
                    ""
                },
            )
        }));
    });
    service.prewarm_pcsx2();
    fake.wait_started(1, 5000).await;
    user_running.store(true, Ordering::SeqCst);
    wait_until("the pass to stop", 6000, || async {
        ps2.fx.logs.has(Level::INFO, "pre-warm stopped")
    })
    .await;
    assert!(exists(ps2.marker_file()));
    (service, user_running, checks)
}

#[tokio::test]
async fn puts_a_stopped_scan_settings_back_by_itself_once_the_user_closes_pcsx2_then_stops_checking(
) {
    let ps2 = Ps2::new();
    let (service, user_running, checks) = stopped_by_user_pcsx2(&ps2).await;
    // Checked again while the user's PCSX2 runs: nothing written.
    let at = checks.load(Ordering::SeqCst);
    wait_until("two more checks", 5000, || async {
        checks.load(Ordering::SeqCst) > at + 1
    })
    .await;
    assert!(ps2.ini().await.contains("StartBigPictureMode = false"));
    // Closed: put back at the next check, without another pass being asked for.
    user_running.store(false, Ordering::SeqCst);
    wait_until("the marker to be gone", 5000, || async {
        !exists(ps2.marker_file())
    })
    .await;
    assert!(ps2.ini().await.contains("StartBigPictureMode = true"));
    let done = checks.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(checks.load(Ordering::SeqCst), done);
    service.dispose().await;
}

#[tokio::test]
async fn stops_the_restore_check_on_dispose() {
    let ps2 = Ps2::new();
    let (service, _user_running, checks) = stopped_by_user_pcsx2(&ps2).await;
    service.dispose().await;
    let at = checks.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(checks.load(Ordering::SeqCst), at);
    assert!(exists(ps2.marker_file()));
}

// --- before_launch: Ryujinx ------------------------------------------------------------------------------------------

/// A controller refresh that records the contexts it got.
fn recording_refresh() -> (
    RefreshRyujinxFn,
    Arc<Mutex<Vec<RefreshRyujinxControllersOptions>>>,
) {
    let calls: Arc<Mutex<Vec<RefreshRyujinxControllersOptions>>> = Arc::default();
    let refresh: RefreshRyujinxFn = Arc::new({
        let calls = calls.clone();
        move |ctx| {
            calls.lock().push(ctx);
            async { Ok(()) }.boxed()
        }
    });
    (refresh, calls)
}

const NO_EXE: Option<&Path> = None;

#[tokio::test]
async fn refreshes_the_controllers_of_the_ryujinx_playout_installed_only() {
    let fx = Fx::new();
    ryujinx_install(&fx);
    let (refresh, calls) = recording_refresh();
    let (service, _) = fx.make_presets(no_presets(), |d| {
        d.catalog = Some(vec![ryujinx()]);
        d.refresh_ryujinx_controllers = Some(refresh);
    });
    let upper = PathBuf::from(text(ryujinx_exe(&fx)).to_uppercase());
    service
        .before_launch("RYUJINX", &upper, None, None)
        .await
        .unwrap();
    assert_eq!(calls.lock().len(), 1);
    assert_eq!(calls.lock()[0].emu_dir, fx.root().join("Ryujinx"));
    service
        .before_launch("DOLPHIN", &fx.dir.join("Dolphin.exe"), None, None)
        .await
        .unwrap();
    service
        .before_launch(
            "RYUJINX",
            &fx.dir.join("elsewhere").join("Ryujinx.exe"),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(calls.lock().len(), 1);
    drop(service.dispose());
}

#[tokio::test]
async fn never_blocks_the_launch_errors_are_logged_and_a_slow_refresh_is_cut_off() {
    let fx = Fx::new();
    ryujinx_install(&fx);
    let (failing, _) = fx.make_presets(no_presets(), |d| {
        d.catalog = Some(vec![ryujinx()]);
        d.refresh_ryujinx_controllers = Some(Arc::new(|_ctx| {
            async { Err(anyhow::anyhow!("SDL2.dll missing")) }.boxed()
        }));
    });
    failing
        .before_launch("RYUJINX", NO_EXE, None, None)
        .await
        .unwrap();
    assert!(fx.logs.has(
        Level::WARN,
        "Ryujinx controllers could not be refreshed: SDL2.dll missing"
    ));
    drop(failing.dispose());

    let (slow, _) = fx.make_presets(no_presets(), |d| {
        d.catalog = Some(vec![ryujinx()]);
        d.before_launch_timeout_ms = Some(20);
        d.refresh_ryujinx_controllers = Some(Arc::new(|_ctx| futures::future::pending().boxed()));
    });
    let started = Instant::now();
    slow.before_launch("RYUJINX", NO_EXE, None, None)
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_millis(2000));
    drop(slow.dispose());
}

#[tokio::test]
async fn aborts_the_refresh_when_the_timeout_wins_and_on_dispose() {
    let fx = Fx::new();
    ryujinx_install(&fx);
    let signals: Arc<Mutex<Vec<CancellationToken>>> = Arc::default();
    let (service, _) = fx.make_presets(no_presets(), |d| {
        d.catalog = Some(vec![ryujinx()]);
        d.before_launch_timeout_ms = Some(20);
        let signals = signals.clone();
        d.refresh_ryujinx_controllers = Some(Arc::new(move |ctx| {
            signals.lock().push(ctx.signal.clone().unwrap());
            futures::future::pending().boxed()
        }));
    });
    service
        .before_launch("RYUJINX", NO_EXE, None, None)
        .await
        .unwrap();
    assert!(signals.lock()[0].is_cancelled());

    let (pending, _) = fx.make_presets(no_presets(), |d| {
        d.catalog = Some(vec![ryujinx()]);
        d.before_launch_timeout_ms = Some(60_000);
        let signals = signals.clone();
        d.refresh_ryujinx_controllers = Some(Arc::new(move |ctx| {
            let signal = ctx.signal.clone().unwrap();
            signals.lock().push(signal.clone());
            async move {
                signal.cancelled().await;
                Ok(())
            }
            .boxed()
        }));
    });
    let launch = pending.before_launch("RYUJINX", NO_EXE, None, None);
    tokio::pin!(launch);
    tokio::select! {
        _ = &mut launch => panic!("the launch did not wait for the refresh"),
        _ = wait_until("the second refresh", 5000, || async { signals.lock().len() == 2 }) => {}
    }
    assert!(!signals.lock()[1].is_cancelled());
    drop(pending.dispose());
    launch.await.unwrap();
    assert!(signals.lock()[1].is_cancelled());
    drop(service.dispose());
}

#[tokio::test]
async fn does_nothing_when_playout_did_not_install_ryujinx() {
    let fx = Fx::new();
    let (refresh, calls) = recording_refresh();
    let (service, _) = fx.make_presets(no_presets(), |d| {
        d.catalog = Some(vec![ryujinx()]);
        d.refresh_ryujinx_controllers = Some(refresh);
    });
    service
        .before_launch("RYUJINX", NO_EXE, None, None)
        .await
        .unwrap();
    assert!(calls.lock().is_empty());
    drop(service.dispose());
}

// --- moving the 0.1.81 Emulation folder next to PlayOut.exe to Emulators ---------------------------------------------

struct Legacy {
    _tmp: TempDir,
    dir: PathBuf,
    legacy: PathBuf,
}

fn legacy_install() -> Legacy {
    let tmp = tempfile::Builder::new()
        .prefix("playout-migrate-")
        .tempdir()
        .unwrap();
    let dir = tmp.path().to_path_buf();
    let legacy = dir.join("app").join("Emulation");
    write(legacy.join("RetroArch").join("retroarch.exe"), "x");
    write(
        legacy.join(".playout").join("emulators.json"),
        json!({
            "version": 1,
            "installed": {
                "RETROARCH": {
                    "version": "1",
                    "exe": text(legacy.join("RetroArch").join("retroarch.exe")),
                    "installedAt": "now"
                }
            },
            "configuredFor": text(dir.join("userData").join("Emulation")),
            "configured": {},
            "completed": true,
            "presets": {}
        })
        .to_string(),
    );
    Legacy {
        _tmp: tmp,
        dir,
        legacy,
    }
}

#[tokio::test]
async fn migrate_renames_the_folder_and_rewrites_the_manifest_and_settings_paths() {
    let Legacy { _tmp, dir, legacy } = legacy_install();
    let old_exe = legacy.join("RetroArch").join("retroarch.exe");
    let settings = PlainSettings::new(
        deep_merge_typed(
            &default_settings(),
            &json!({ "emulators": { "overrides": { "RETROARCH": text(&old_exe) } } }),
        )
        .unwrap(),
    );
    let service = create_emulator_setup_service(EmulatorSetupDeps::new(
        settings.clone(),
        dir.join("userData"),
        dir.join("app"),
        Arc::new(|_progress: EmulatorSetupProgress| {}),
        Logger::silent(),
    ));
    let moved = dir
        .join("app")
        .join("Emulators")
        .join("RetroArch")
        .join("retroarch.exe");
    assert!(!exists(&legacy));
    assert_eq!(service.managed_exe("RETROARCH"), Some(moved.clone()));
    assert_eq!(
        settings.get().emulators.overrides.get("RETROARCH"),
        Some(&text(&moved))
    );
    let manifest = read_manifest_of(&dir.join("app").join("Emulators")).await;
    assert_eq!(
        manifest["installed"]["RETROARCH"]["exe"],
        json!(text(&moved))
    );
    // The data Emulation folder in the settings folder keeps its name.
    assert_eq!(
        manifest["configuredFor"],
        json!(text(dir.join("userData").join("Emulation")))
    );
    assert_eq!(
        service.status().await.root,
        text(dir.join("app").join("Emulators"))
    );
    drop(service.dispose());
}

#[test]
fn migrate_merges_into_an_emulators_folder_that_already_holds_something() {
    let Legacy { _tmp, dir, legacy } = legacy_install();
    std::fs::create_dir_all(dir.join("app").join("Emulators").join("Mine")).unwrap();
    assert!(migrate_legacy_root(dir.join("app"), &Logger::silent()));
    assert!(!exists(&legacy));
    assert!(exists(dir.join("app").join("Emulators").join("Mine")));
    assert!(exists(
        dir.join("app")
            .join("Emulators")
            .join("RetroArch")
            .join("retroarch.exe")
    ));
}

#[test]
fn migrate_leaves_an_emulation_folder_that_playout_did_not_make_alone() {
    let tmp = tempfile::Builder::new()
        .prefix("playout-migrate-")
        .tempdir()
        .unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("app").join("Emulation").join("stuff")).unwrap();
    assert!(!migrate_legacy_root(dir.join("app"), &Logger::silent()));
    assert!(exists(dir.join("app").join("Emulation").join("stuff")));
}

#[test]
fn migrate_rebases_paths_only_under_the_old_folder() {
    assert_eq!(
        rebase_path(
            "C:\\A\\Emulation\\X\\x.exe",
            "c:\\a\\emulation",
            "C:\\A\\Emulators"
        ),
        Some(PathBuf::from("C:\\A\\Emulators\\X\\x.exe"))
    );
    assert_eq!(
        rebase_path(
            "C:\\A\\EmulationOther\\x.exe",
            "C:\\A\\Emulation",
            "C:\\A\\Emulators"
        ),
        None
    );
}

// --- is_under --------------------------------------------------------------------------------------------------------

#[test]
fn is_under_compares_resolved_paths_case_insensitively() {
    assert!(is_under(
        "C:\\Program Files\\PlayOut\\Emulation",
        &["c:\\program files"]
    ));
    assert!(is_under("C:\\Program Files", &["C:\\Program Files\\"]));
    assert!(!is_under(
        "C:\\Program Files (x86)\\x",
        &["C:\\Program Files"]
    ));
    assert!(!is_under(
        "D:\\Games\\PlayOut",
        &["C:\\Program Files", "C:\\Program Files (x86)"]
    ));
}

#[tokio::test]
async fn says_when_configuring_rpcs3_brought_or_moved_installed_games_and_only_then() {
    use crate::emulation::ps3_hdd::ps3_hdd_dir;
    use crate::emulation::ps3_installed::ps3_game_dir;
    use crate::emulation::ps3_installed_tests::install;
    let fx = Fx::new();
    let rpcs3 = put_exe(&fx.root(), "RPCS3", "rpcs3.exe");
    fx.write_manifest(
        json!({
            "completed": true,
            "configuredFor": text(fx.data_dir()),
            "installed": { "RPCS3": installed("1.0", &rpcs3) }
        }),
        &fx.root(),
    );
    let moved = Arc::new(AtomicUsize::new(0));
    // Each start has a newer configurator; only the first one's run finds a game to bring in.
    for version in [2, 3] {
        let (mut modules, _) = fake_modules(None);
        modules.configure_emulator = Some(Arc::new(|_id: String, ctx| {
            install(
                &ps3_game_dir(ps3_hdd_dir(&ctx.data_dir)),
                "NPUA80088",
                "HG",
                "Cars",
            );
            async { Ok(()) }.boxed()
        }));
        let made = fx.make(modules, FakeSettings::new(), |d| {
            let source = fixed("https://example.test/rpcs3.zip", "1.0", "x", "rpcs3.zip");
            d.catalog = Some(vec![spec("RPCS3", "RPCS3", "rpcs3.exe", source)]);
            d.configure_version_of = Some(Arc::new(move |_: &str| version));
            d.run = Some(tasklist_runner(Arc::default()));
            let moved = moved.clone();
            d.on_ps3_games_moved = Some(Arc::new(move || {
                moved.fetch_add(1, Ordering::SeqCst);
            }));
        });
        made.service.startup().await;
        drop(made.service.dispose());
        assert_eq!(
            fx.read_manifest().await["configured"]["RPCS3"],
            json!(version)
        );
        assert_eq!(moved.load(Ordering::SeqCst), 1);
    }
}
