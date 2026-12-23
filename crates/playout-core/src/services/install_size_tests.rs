use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::{BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;
use playout_shared::types::{
    Game, GameInstallSize, GameInstallSizeHow, GameMetadata, GameMetadataStorage,
    GameMetadataStorageHow, GameUserDataPatch, GameUserPatch, InstallSizeProgressPayload,
    LibraryChangedReason, PlayOutEvent, PlayOutEventName, ScannedGame, SourceId,
};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::install_size::{
    create_install_size_service, describe_size, folder_size, is_shared_folder, is_shared_folder_in,
    EnvFn, EpicTokenFn, FolderSizeOptions, InstallSizeDeps, InstallSizeLibrary, InstallSizeOptions,
    InstallSizeService, PathSize, RecompDirFn, STEAM_SIZE_RULES,
};
use super::library_service::{
    ApplyMetadataOptions, ApplyMetadataUpdate, LibraryService, MergeScanOptions,
};
use crate::events::EventBus;
use crate::logger::Logger;
use crate::scrapers::epic_sizes::{EpicBuildSize, EpicGameRef};
use crate::scrapers::http::{HttpError, HttpErrorInfo};
use crate::scrapers::steam_store::SteamAppDetails;
use crate::store::library_store::LibraryStore;
use crate::store::sessions_store::SessionsStore;

const HOUR: i64 = 60 * 60 * 1000;
const DAY: i64 = 24 * HOUR;
const MB: i64 = 1024 * 1024;
const GB: i64 = 1024 * MB;

use GameInstallSizeHow as How;
use GameMetadataStorageHow as StoreHow;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

type Answer<R> = BoxFuture<'static, anyhow::Result<R>>;
type SpyFn<A, R> = Arc<dyn Fn(A) -> Answer<R> + Send + Sync>;

/// `vi.fn(...)`: a function that notes what it was called with.
struct Spy<A, R> {
    calls: Arc<Mutex<Vec<A>>>,
    body: Arc<Mutex<SpyFn<A, R>>>,
}

impl<A, R> Clone for Spy<A, R> {
    fn clone(&self) -> Self {
        Spy {
            calls: self.calls.clone(),
            body: self.body.clone(),
        }
    }
}

impl<A: Clone + Send + 'static, R: Send + 'static> Spy<A, R> {
    fn count(&self) -> usize {
        self.calls.lock().len()
    }

    fn calls(&self) -> Vec<A> {
        self.calls.lock().clone()
    }

    fn set(&self, body: impl Fn(A) -> anyhow::Result<R> + Send + Sync + 'static) {
        *self.body.lock() = Arc::new(move |arg| std::future::ready(body(arg)).boxed());
    }

    fn func(&self) -> SpyFn<A, R> {
        let spy = self.clone();
        Arc::new(move |arg: A| {
            spy.calls.lock().push(arg.clone());
            let body = spy.body.lock().clone();
            body(arg)
        })
    }
}

fn spy_async<A, R>(body: impl Fn(A) -> Answer<R> + Send + Sync + 'static) -> Spy<A, R> {
    Spy {
        calls: Arc::default(),
        body: Arc::new(Mutex::new(Arc::new(body))),
    }
}

fn spy<A, R: Send + 'static>(
    body: impl Fn(A) -> anyhow::Result<R> + Send + Sync + 'static,
) -> Spy<A, R> {
    spy_async(move |arg| std::future::ready(body(arg)).boxed())
}

/// A function that answers `value` every time.
fn gives<A, R: Clone + Send + Sync + 'static>(value: R) -> Spy<A, R> {
    spy(move |_| Ok(value.clone()))
}

fn throws<A, R: Send + 'static>(message: &'static str) -> Spy<A, R> {
    spy(move |_| Err(anyhow::anyhow!(message)))
}

type FolderSpy = Spy<String, Option<i64>>;
type PathSpy = Spy<String, Option<PathSize>>;
type DetailsSpy = Spy<i64, Option<SteamAppDetails>>;
type ExactSpy = Spy<i64, Option<i64>>;
type GogSpy = Spy<String, Option<i64>>;
type SearchSpy = Spy<String, Option<i64>>;
type EpicSpy = Spy<(String, EpicGameRef), Option<EpicBuildSize>>;

/// A promise settled from outside.
struct Deferred<T: Clone> {
    tx: Mutex<Option<oneshot::Sender<T>>>,
    rx: Shared<BoxFuture<'static, T>>,
}

fn deferred<T: Clone + Send + Sync + 'static>() -> Deferred<T> {
    let (tx, rx) = oneshot::channel();
    Deferred {
        tx: Mutex::new(Some(tx)),
        rx: async move { rx.await.expect("the gate was dropped") }
            .boxed()
            .shared(),
    }
}

impl<T: Clone + Send + Sync + 'static> Deferred<T> {
    fn resolve(&self, value: T) {
        let _ = self.tx.lock().take().expect("resolved once").send(value);
    }

    fn promise(&self) -> Answer<T> {
        let rx = self.rx.clone();
        async move { Ok(rx.await) }.boxed()
    }
}

/// The store lookups the last created service uses (injected or the harness's quiet defaults).
#[derive(Clone)]
struct Lookups {
    details: DetailsSpy,
    exact: ExactSpy,
    gog: GogSpy,
    search: SearchSpy,
}

impl Lookups {
    fn assert_quiet(&self) {
        assert_eq!(self.details.count(), 0, "steam details asked");
        assert_eq!(self.exact.count(), 0, "steam install size asked");
        assert_eq!(self.gog.count(), 0, "gog size asked");
        assert_eq!(self.search.count(), 0, "steam search asked");
    }
}

#[derive(Default)]
struct Setup {
    folder: Option<FolderSpy>,
    path: Option<PathSpy>,
    details: Option<DetailsSpy>,
    exact: Option<ExactSpy>,
    gog: Option<GogSpy>,
    search: Option<SearchSpy>,
    epic: Option<EpicSpy>,
    epic_timeout_ms: Option<u64>,
    env: Option<EnvFn>,
    events: bool,
    cache_file: Option<PathBuf>,
    recomp_dir: Option<RecompDirFn>,
}

struct Fixture {
    _temp: tempfile::TempDir,
    dir: PathBuf,
    store: Arc<LibraryStore>,
    sessions: Arc<SessionsStore>,
    library: Arc<LibraryService>,
    events: Arc<EventBus>,
    /// game ids of every `library:changed` with reason 'update' (set_install_sizes).
    updates: Arc<Mutex<Vec<Vec<String>>>>,
    /// game ids of every `library:changed` with reason 'metadata' (apply_metadata).
    metadata_changes: Arc<Mutex<Vec<Vec<String>>>>,
    /// Every 'install-size:progress'.
    progress: Arc<Mutex<Vec<InstallSizeProgressPayload>>>,
    service: Mutex<Option<Arc<InstallSizeService>>>,
    lookups: Mutex<Option<Lookups>>,
    /// Asked when a test injects no Epic lookup: nothing may fall through to the real network.
    network: EpicSpy,
    /// Added to the clock (`vi.spyOn(Date, 'now')`).
    clock_ahead: Arc<AtomicI64>,
}

async fn fixture() -> Fixture {
    let temp = tempfile::Builder::new()
        .prefix("playout-size-")
        .tempdir()
        .expect("temp dir");
    let dir = temp.path().to_path_buf();
    let events = Arc::new(EventBus::default());
    let updates: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let metadata_changes: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let progress: Arc<Mutex<Vec<InstallSizeProgressPayload>>> = Arc::default();
    {
        let updates = updates.clone();
        let metadata_changes = metadata_changes.clone();
        let _ = events.on(PlayOutEventName::LibraryChanged, move |event| {
            if let PlayOutEvent::LibraryChanged(p) = event {
                let ids = p.game_ids.clone().unwrap_or_default();
                match p.reason {
                    LibraryChangedReason::Update => updates.lock().push(ids),
                    LibraryChangedReason::Metadata => metadata_changes.lock().push(ids),
                    _ => {}
                }
            }
        });
        let progress = progress.clone();
        let _ = events.on(PlayOutEventName::InstallSizeProgress, move |event| {
            if let PlayOutEvent::InstallSizeProgress(p) = event {
                progress.lock().push(p.clone());
            }
        });
    }
    let store = Arc::new(LibraryStore::new(dir.join("library.json")));
    let sessions = Arc::new(SessionsStore::new(dir.join("sessions.json")));
    store.load().await.expect("library");
    sessions.load().await.expect("sessions");
    let library = Arc::new(LibraryService::new(
        store.clone(),
        sessions.clone(),
        events.clone(),
    ));
    Fixture {
        _temp: temp,
        dir,
        store,
        sessions,
        library,
        events,
        updates,
        metadata_changes,
        progress,
        service: Mutex::new(None),
        lookups: Mutex::new(None),
        network: throws("unexpected network call"),
        clock_ahead: Arc::default(),
    }
}

fn title_or(title: Option<&str>, fallback: String) -> String {
    title.map_or(fallback, str::to_string)
}

fn scanned(value: Value) -> ScannedGame {
    serde_json::from_value(value).expect("a scanned game")
}

impl Fixture {
    /// `afterEach`.
    async fn close(self) {
        let service = self.service.lock().take();
        if let Some(service) = service {
            service.dispose().await;
        }
        assert_eq!(self.network.count(), 0, "unexpected network call");
        // The stores' debounced saves would otherwise land in the folder while it is being removed.
        self.store.flush().await;
        self.sessions.flush().await;
    }

    /// A service whose store lookups answer "nothing" unless a test injects its own.
    fn create(&self, setup: Setup) -> Arc<InstallSizeService> {
        let lookups = Lookups {
            details: setup.details.unwrap_or_else(|| gives(None)),
            exact: setup.exact.unwrap_or_else(|| gives(None)),
            gog: setup.gog.unwrap_or_else(|| gives(None)),
            search: setup.search.unwrap_or_else(|| gives(None)),
        };
        let epic = setup.epic.unwrap_or_else(|| self.network.clone()).func();
        let ahead = self.clock_ahead.clone();
        let service = Arc::new(create_install_size_service(
            InstallSizeDeps {
                library: self.library.clone(),
                log: Logger::silent(),
                cache_file: setup.cache_file,
                events: setup.events.then(|| self.events.clone()),
                trace: None,
                recomp_dir: setup.recomp_dir,
            },
            InstallSizeOptions {
                folder_size: setup.folder.map(|f| f.func()),
                path_size: setup.path.map(|f| f.func()),
                steam_details: Some(lookups.details.func()),
                steam_install_size: Some(lookups.exact.func()),
                gog_install_size: Some(lookups.gog.func()),
                steam_app_id_by_title: Some(lookups.search.func()),
                epic_install_size: Some(Arc::new(move |token, game| epic((token, game)))),
                epic_timeout_ms: setup.epic_timeout_ms,
                now: Some(Arc::new(move || {
                    Utc::now().timestamp_millis() + ahead.load(Ordering::SeqCst)
                })),
                env: setup.env,
            },
        ));
        *self.lookups.lock() = Some(lookups);
        *self.service.lock() = Some(service.clone());
        service
    }

    fn lookups(&self) -> Lookups {
        self.lookups.lock().clone().expect("a service")
    }

    fn at(&self, parts: &[&str]) -> String {
        let mut path = self.dir.clone();
        path.extend(parts);
        path.to_string_lossy().into_owned()
    }

    fn steam_as(&self, app_id: i64, extra: Value, title: Option<&str>) -> ScannedGame {
        let install_dir = self.at(&["steam", &app_id.to_string()]);
        let mut all = json!({ "steamAppId": app_id });
        for (key, value) in extra.as_object().expect("an object") {
            all[key] = value.clone();
        }
        scanned(json!({
            "source": "steam",
            "externalId": app_id.to_string(),
            "platformId": "steam",
            "title": title_or(title, format!("Steam {app_id}")),
            "installDir": install_dir,
            "launch": { "kind": "uri", "uri": format!("steam://rungameid/{app_id}") },
            "tracking": { "mode": "installDir", "installDir": install_dir },
            "extra": all
        }))
    }

    fn steam(&self, app_id: i64) -> ScannedGame {
        self.steam_as(app_id, json!({}), None)
    }

    fn steam_sized(&self, app_id: i64, size_on_disk: i64) -> ScannedGame {
        self.steam_as(app_id, json!({ "sizeOnDisk": size_on_disk }), None)
    }

    fn epic(&self, id: &str, extra: Value, title: Option<&str>) -> ScannedGame {
        let install_dir = self.at(&["epic", id]);
        scanned(json!({
            "source": "epic",
            "externalId": id,
            "platformId": "epic",
            "title": title_or(title, format!("Epic {id}")),
            "installDir": install_dir,
            "launch": { "kind": "uri", "uri": format!("com.epicgames.launcher://apps/{id}") },
            "tracking": { "mode": "installDir", "installDir": install_dir },
            "extra": extra
        }))
    }

    /// A GOG game installed in the folder `name` of the temp dir.
    fn gog(&self, id: &str, name: &str) -> ScannedGame {
        gog_at(id, &self.at(&[name]), json!({}))
    }

    /// Add scan entries for their sources and return their ids in order.
    fn add<const N: usize>(&self, scans: [ScannedGame; N]) -> [String; N] {
        scans.map(|scan| {
            let (source, external_id) = (scan.source, scan.external_id.clone());
            self.merge(source, vec![scan], false);
            self.library
                .games()
                .into_iter()
                .find(|g| g.source == source && g.external_id == external_id)
                .expect("the added game")
                .id
        })
    }

    fn merge(&self, source: SourceId, scans: Vec<ScannedGame>, mark_missing: bool) {
        let _ = self.library.merge_scan(
            source,
            &scans,
            MergeScanOptions {
                mark_missing: Some(mark_missing),
                ..Default::default()
            },
        );
    }

    /// Mark every installed game of `source` not installed (a scan that reports none).
    fn uninstall_all(&self, source: SourceId) {
        // A deleted ROM without user state is removed rather than greyed out: a favourite keeps the record.
        if source == SourceId::Rom {
            for game in self.library.games() {
                if game.source == SourceId::Rom {
                    self.update(
                        &game.id,
                        GameUserPatch {
                            favorite: Some(true),
                            ..Default::default()
                        },
                    );
                }
            }
        }
        self.merge(source, Vec::new(), true);
    }

    fn update(&self, id: &str, patch: GameUserPatch) {
        let _ = self.library.update_game(id, patch, None);
    }

    fn set_title(&self, id: &str, title: &str) {
        self.update(
            id,
            GameUserPatch {
                user: Some(GameUserDataPatch {
                    title_override: Some(Some(title.to_string())),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
    }

    fn set_release_date(&self, id: &str, date: &str) {
        let _ = self.library.apply_metadata(
            id,
            ApplyMetadataUpdate {
                metadata: Some(GameMetadata {
                    release_date: Some(date.to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ApplyMetadataOptions::default(),
        );
    }

    fn set_storage(&self, id: &str, storage: GameMetadataStorage) {
        InstallSizeLibrary::apply_storage(&*self.library, id, storage, false);
    }

    fn set_sizes(&self, items: Vec<(&String, GameInstallSize)>) {
        let items = items
            .into_iter()
            .map(|(id, size)| (id.clone(), size))
            .collect();
        InstallSizeLibrary::set_install_sizes(&*self.library, items);
    }

    fn try_game(&self, id: &str) -> Option<Game> {
        self.library.get_game(id)
    }

    fn game(&self, id: &str) -> Game {
        self.try_game(id).expect("the game")
    }

    fn try_size(&self, id: &str) -> Option<GameInstallSize> {
        self.game(id).install_size
    }

    fn size(&self, id: &str) -> GameInstallSize {
        self.try_size(id).expect("an install size")
    }

    fn bytes(&self, id: &str) -> i64 {
        self.size(id).bytes
    }

    fn try_storage(&self, id: &str) -> Option<GameMetadataStorage> {
        self.game(id).metadata.storage
    }

    fn storage(&self, id: &str) -> GameMetadataStorage {
        self.try_storage(id).expect("a store size")
    }

    fn updates(&self) -> Vec<Vec<String>> {
        self.updates.lock().clone()
    }

    fn metadata_changes(&self) -> Vec<Vec<String>> {
        self.metadata_changes.lock().clone()
    }

    fn progress(&self) -> Vec<InstallSizeProgressPayload> {
        self.progress.lock().clone()
    }
}

/// Refreshes a game and gives the store size of the game it answers.
async fn refresh_storage(service: &InstallSizeService, id: &str) -> GameMetadataStorage {
    service
        .refresh(id)
        .await
        .expect("the game")
        .metadata
        .storage
        .expect("a store size")
}

async fn refresh_size(service: &InstallSizeService, id: &str) -> GameInstallSize {
    service
        .refresh(id)
        .await
        .expect("the game")
        .install_size
        .expect("an install size")
}

fn gog_at(id: &str, install_dir: &str, extra: Value) -> ScannedGame {
    scanned(json!({
        "source": "gog",
        "externalId": id,
        "platformId": "gog",
        "title": format!("GOG {id}"),
        "installDir": install_dir,
        "launch": { "kind": "exec", "file": join(install_dir, "game.exe"), "args": [] },
        "tracking": { "mode": "installDir", "installDir": install_dir },
        "extra": extra
    }))
}

fn rom(rom_path: &str, name: &str) -> ScannedGame {
    scanned(json!({
        "source": "rom",
        "externalId": format!("snes/{name}"),
        "platformId": "snes",
        "title": name,
        "romPath": rom_path,
        "launch": { "kind": "emulator", "systemId": "snes", "romPath": rom_path },
        "tracking": { "mode": "spawned" }
    }))
}

/// A game added by hand: its install folder is its exe's folder.
fn manual(install_dir: &str, title: &str) -> ScannedGame {
    let exe_path = join(install_dir, "game.exe");
    scanned(json!({
        "source": "manual",
        "externalId": exe_path.to_lowercase(),
        "platformId": "pc",
        "title": title,
        "installDir": install_dir,
        "exePath": exe_path,
        "launch": { "kind": "exec", "file": exe_path, "args": [], "cwd": install_dir },
        "tracking": { "mode": "spawned" }
    }))
}

fn join(dir: &str, name: &str) -> String {
    Path::new(dir).join(name).to_string_lossy().into_owned()
}

fn write_text(root: &str, rel: &str, content: &str) {
    let path = Path::new(root).join(rel);
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
    std::fs::write(path, content).expect("write");
}

fn write_tree(root: &str, files: &[(&str, usize)]) {
    for (rel, bytes) in files {
        write_text(root, rel, &"\u{1}".repeat(*bytes));
    }
}

/// The time `age_ms` ago.
fn ago(age_ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(Utc::now().timestamp_millis() - age_ms)
        .expect("a time")
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn size(bytes: i64, path: &str, how: How, age_ms: i64) -> GameInstallSize {
    GameInstallSize {
        bytes,
        how,
        path: Some(path.to_string()),
        measured_at: ago(age_ms),
        unmeasurable: None,
    }
}

fn unmeasurable(path: &str, age_ms: i64) -> GameInstallSize {
    GameInstallSize {
        unmeasurable: Some(true),
        ..size(0, path, How::Folder, age_ms)
    }
}

fn recent(iso: &str) -> bool {
    DateTime::parse_from_rfc3339(iso)
        .is_ok_and(|at| at.timestamp_millis() > Utc::now().timestamp_millis() - 60_000)
}

fn details(minimum: &str) -> Option<SteamAppDetails> {
    details_with(json!({ "pc_requirements": { "minimum": minimum } }))
}

fn details_with(value: Value) -> Option<SteamAppDetails> {
    Some(serde_json::from_value(value).expect("app details"))
}

/// `vi.waitFor`.
async fn wait_for(what: &str, condition: impl Fn() -> bool) {
    for _ in 0..1000 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for {what}");
}

/// `toMatchObject`: only the named fields.
macro_rules! assert_fields {
    ($value:expr, $($field:ident: $expected:expr),+ $(,)?) => {
        // A match keeps the temporaries of `$value` alive.
        match $value {
            value => {
                $(assert_eq!(value.$field, $expected, stringify!($field));)+
            }
        }
    };
}

/// `toEqual({ ..., checkedAt: expect.any(String) })`.
fn assert_storage(got: GameMetadataStorage, expected: GameMetadataStorage) {
    assert!(DateTime::parse_from_rfc3339(&got.checked_at).is_ok());
    assert_eq!(
        GameMetadataStorage {
            checked_at: String::new(),
            ..got
        },
        expected
    );
}

fn none() -> GameMetadataStorage {
    GameMetadataStorage::default()
}

fn text(value: &str) -> Option<String> {
    Some(value.to_string())
}

fn home() -> PathBuf {
    crate::util::paths::home_dir()
}

/// The process's environment with some variables replaced (None: unset).
fn env_with(vars: Vec<(&'static str, Option<String>)>) -> EnvFn {
    Arc::new(
        move |name| match vars.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
            Some((_, value)) => value.clone(),
            None => std::env::var(name).ok(),
        },
    )
}

fn token(value: Option<&'static str>) -> EpicTokenFn {
    Arc::new(move |_| std::future::ready(value.map(str::to_string)).boxed())
}

fn build(bytes: i64, optional: i64) -> Option<EpicBuildSize> {
    Some(EpicBuildSize { bytes, optional })
}

// ---------------------------------------------------------------------------
// folder_size
// ---------------------------------------------------------------------------

async fn measure_folder(dir: &str) -> Option<i64> {
    folder_size(dir, FolderSizeOptions::default()).await
}

fn temp() -> (tempfile::TempDir, String) {
    let temp = tempfile::Builder::new()
        .prefix("playout-size-")
        .tempdir()
        .expect("temp dir");
    let dir = temp.path().to_string_lossy().into_owned();
    (temp, dir)
}

#[tokio::test]
async fn folder_size_adds_up_the_files_of_a_nested_tree() {
    let (_temp, dir) = temp();
    let root = join(&dir, "game");
    write_tree(
        &root,
        &[
            ("game.exe", 1000),
            ("data/a.pak", 2048),
            ("data/b.pak", 10),
            ("data/deep/deeper/c.bin", 7),
            ("empty.txt", 0),
        ],
    );
    std::fs::create_dir(join(&root, "empty-dir")).unwrap();
    assert_eq!(measure_folder(&root).await, Some(1000 + 2048 + 10 + 7));
}

#[tokio::test]
async fn folder_size_adds_up_a_folder_with_more_files_than_one_stat_batch() {
    let (_temp, dir) = temp();
    let root = join(&dir, "many");
    for i in 0..37 {
        write_tree(&root, &[(&format!("f{i}.bin"), i + 1)]);
    }
    assert_eq!(measure_folder(&root).await, Some(37 * 38 / 2));
}

#[tokio::test]
async fn folder_size_is_0_for_an_empty_folder() {
    let (_temp, dir) = temp();
    let root = join(&dir, "empty");
    std::fs::create_dir(&root).unwrap();
    assert_eq!(measure_folder(&root).await, Some(0));
}

/// A junction on Windows (no rights needed), a symlink elsewhere; false when it could not be made.
fn link_folder(target: &str, link: &str) -> bool {
    #[cfg(windows)]
    {
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J", link, target])
            .output()
            .is_ok_and(|out| out.status.success())
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
}

fn link_file(target: &str, link: &str) -> bool {
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
}

#[tokio::test]
async fn folder_size_does_not_follow_a_junction_or_symlink_to_another_folder() {
    let (_temp, dir) = temp();
    let (root, outside) = (join(&dir, "game"), join(&dir, "outside"));
    write_tree(&root, &[("game.exe", 100)]);
    write_tree(&outside, &[("huge.bin", 50_000)]);
    if !link_folder(&outside, &join(&root, "link")) {
        return; // links not creatable here
    }
    assert_eq!(measure_folder(&root).await, Some(100));
}

#[tokio::test]
async fn folder_size_does_not_count_a_file_symlink() {
    let (_temp, dir) = temp();
    let (root, outside) = (join(&dir, "game"), join(&dir, "outside"));
    write_tree(&root, &[("game.exe", 100)]);
    write_tree(&outside, &[("huge.bin", 50_000)]);
    if !link_file(&join(&outside, "huge.bin"), &join(&root, "huge.lnk")) {
        return; // file symlinks need Developer Mode or admin on Windows
    }
    assert_eq!(measure_folder(&root).await, Some(100));
}

#[tokio::test]
async fn folder_size_is_none_when_the_root_cannot_be_read() {
    let (_temp, dir) = temp();
    assert_eq!(measure_folder(&join(&dir, "missing")).await, None);
    std::fs::write(join(&dir, "file.bin"), "x").unwrap();
    assert_eq!(measure_folder(&join(&dir, "file.bin")).await, None);
}

#[tokio::test]
async fn folder_size_gives_up_once_the_deadline_has_passed() {
    let (_temp, dir) = temp();
    let root = join(&dir, "game");
    write_tree(&root, &[("game.exe", 100), ("data/a.pak", 5)]);
    let within = |ms| FolderSizeOptions {
        deadline_ms: Some(ms),
    };
    assert_eq!(folder_size(&root, within(-1)).await, None);
    assert_eq!(folder_size(&root, within(60_000)).await, Some(105));
}

// ---------------------------------------------------------------------------
// is_shared_folder
// ---------------------------------------------------------------------------

#[test]
fn is_shared_folder_knows_the_home_folder_and_its_well_known_folders() {
    let home = home();
    assert!(is_shared_folder(&home));
    assert!(is_shared_folder(home.join("Desktop")));
    assert!(is_shared_folder(home.join("Downloads")));
    assert!(is_shared_folder(home.join("Documents")));
    assert!(is_shared_folder(home.join("OneDrive")));
    assert!(is_shared_folder(home.join("OneDrive").join("Desktop")));
}

#[test]
fn is_shared_folder_ignores_case_and_trailing_separators() {
    let desktop = home().join("Desktop").to_string_lossy().into_owned();
    if cfg!(windows) {
        assert!(is_shared_folder(format!("{}\\", desktop.to_uppercase())));
    }
    assert!(is_shared_folder(format!("{desktop}/")));
}

#[test]
fn is_shared_folder_knows_a_drive_root() {
    let temp = std::env::temp_dir();
    assert!(is_shared_folder(temp.ancestors().last().expect("the root")));
    assert_eq!(is_shared_folder("D:\\"), cfg!(windows));
}

#[test]
fn is_shared_folder_knows_program_files_when_the_environment_names_it() {
    let Ok(pf) = std::env::var("ProgramFiles") else {
        return;
    };
    assert!(is_shared_folder(&pf));
    assert!(!is_shared_folder(join(&pf, "Some Game")));
}

#[test]
fn is_shared_folder_knows_the_folders_the_environment_names_but_not_the_games_inside_them() {
    let (_temp, dir) = temp();
    let names = [
        ("ProgramFiles", "PF"),
        ("ProgramFiles(x86)", "PF86"),
        ("ProgramW6432", "PF64"),
        ("ProgramData", "PD"),
        ("APPDATA", "Roaming"),
        ("LOCALAPPDATA", "Local"),
        ("PUBLIC", "Public"),
    ];
    let env = env_with(
        names
            .iter()
            .map(|(name, folder)| (*name, Some(join(&dir, folder))))
            .collect(),
    );
    let shared = |path: &str| is_shared_folder_in(Path::new(path), &*env);
    for (_, folder) in names {
        assert!(shared(&join(&dir, folder)), "{folder}");
        assert!(!shared(&join(&join(&dir, folder), "Some Game")), "{folder}");
    }
    let programs = join(&join(&dir, "Local"), "Programs");
    assert!(shared(&programs));
    assert!(!shared(&join(&programs, "itch-game")));
    let desktop = join(&join(&dir, "Public"), "Desktop");
    assert!(shared(&desktop));
    assert!(!shared(&join(&desktop, "Game")));
}

#[test]
fn is_shared_folder_knows_everything_under_system_root_but_not_a_sibling_with_the_same_prefix() {
    let (_temp, dir) = temp();
    let windows = Path::new(&dir).join("Windows");
    let env = env_with(vec![(
        "SystemRoot",
        Some(windows.to_string_lossy().into_owned()),
    )]);
    let shared = |path: &Path| is_shared_folder_in(path, &*env);
    assert!(shared(&windows));
    assert!(shared(&windows.join("System32")));
    assert!(shared(&windows.join("SysWOW64").join("deep").join("tool")));
    assert!(shared(Path::new(
        &windows.join("System32").to_string_lossy().to_uppercase()
    )));
    assert!(!shared(&Path::new(&dir).join("WindowsApps")));
    assert!(!shared(&Path::new(&dir).join("Windows.old").join("x")));

    let win_dir = Path::new(&dir).join("WinDir");
    let env = env_with(vec![
        ("SystemRoot", None),
        ("windir", Some(win_dir.to_string_lossy().into_owned())),
    ]);
    assert!(is_shared_folder_in(&win_dir.join("System32"), &*env));
    assert!(!is_shared_folder_in(&windows.join("System32"), &*env));
}

#[test]
fn is_shared_folder_does_not_flag_a_normal_game_folder() {
    let (_temp, dir) = temp();
    assert!(!is_shared_folder(
        Path::new(&dir).join("Games").join("Hollow Knight")
    ));
    assert!(!is_shared_folder(home().join("Desktop").join("Celeste")));
    assert!(!is_shared_folder(home().join("Downloads").join("PlayOut")));
}

// ---------------------------------------------------------------------------
// measure
// ---------------------------------------------------------------------------

#[tokio::test]
async fn measure_takes_steams_and_epics_own_record_without_walking_the_folder() {
    let fx = fixture().await;
    let [s, e] = fx.add([
        fx.steam_sized(620, 12_345_678),
        fx.epic("hades", json!({ "epicInstallSize": 9_999 }), None),
    ]);
    let folder: FolderSpy = gives(Some(1));
    fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(folder.count(), 0);
    assert_fields!(fx.size(&s), bytes: 12_345_678, how: How::Store,
        path: Some(fx.at(&["steam", "620"])), unmeasurable: None);
    assert_fields!(fx.size(&e), bytes: 9_999, how: How::Store,
        path: Some(fx.at(&["epic", "hades"])));
    assert!(recent(&fx.size(&s).measured_at));
    fx.close().await;
}

#[tokio::test]
async fn measure_walks_the_folder_of_a_game_without_a_usable_record() {
    let fx = fixture().await;
    let [s, e] = fx.add([
        fx.steam_sized(10, 0),
        fx.epic("fn", json!({ "epicInstallSize": 0 }), None),
    ]);
    let folder: FolderSpy = spy(|d: String| Ok(Some(if d.ends_with("10") { 500 } else { 700 })));
    fx.create(Setup {
        folder: Some(folder),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_fields!(fx.size(&s), bytes: 500, how: How::Folder);
    assert_fields!(fx.size(&e), bytes: 700, how: How::Folder);
    fx.close().await;
}

#[tokio::test]
async fn measure_measures_a_rom_file_and_a_rom_folder_on_disk_and_a_missing_rom_is_unmeasurable() {
    let fx = fixture().await;
    let roms = fx.at(&["roms"]);
    let file = join(&roms, "smw.sfc");
    write_tree(&roms, &[("smw.sfc", 4096)]);
    let folder_rom = join(&roms, "FF7 (USA)");
    write_tree(
        &folder_rom,
        &[("disc1.bin", 300), ("disc2.bin", 200), ("game.cue", 5)],
    );
    let gone_path = join(&roms, "gone.sfc");
    let [a, b, gone] = fx.add([
        rom(&file, "smw"),
        rom(&folder_rom, "ff7"),
        rom(&gone_path, "gone"),
    ]);
    fx.create(Setup::default()).measure(None).await;
    assert_fields!(fx.size(&a), bytes: 4096, how: How::File, path: Some(file.clone()));
    assert_fields!(fx.size(&b), bytes: 505, how: How::Folder, path: Some(folder_rom.clone()));
    assert_fields!(fx.size(&gone), bytes: 0, how: How::Folder, path: Some(gone_path.clone()),
        unmeasurable: Some(true));
    fx.close().await;
}

#[tokio::test]
async fn measure_adds_up_the_discs_an_m3u_names_and_the_tracks_of_each_cue_it_lists() {
    let fx = fixture().await;
    let roms = fx.at(&["roms"]);
    let cue1 =
        "FILE \"FF7 (Disc 1).bin\" BINARY\r\n  TRACK 01 MODE2/2352\r\n    INDEX 01 00:00:00\r\n";
    let cue2 = [
        "REM a comment",
        "FILE \"FF7 (Disc 2) (Track 1).bin\" BINARY",
        "  TRACK 01 MODE2/2352",
        "FILE FF7_Disc2_Track2.bin BINARY",
        "  TRACK 02 AUDIO",
    ]
    .join("\n");
    let m3u = [
        "#EXTM3U",
        "FF7 (Disc 1).cue",
        "",
        "FF7 (Disc 2).cue",
        "FF7 (Disc 1).cue",
        "FF7 (Disc 3).chd",
        "missing.cue",
    ]
    .join("\n");
    write_text(&roms, "FF7.m3u", &m3u);
    write_text(&roms, "FF7 (Disc 1).cue", cue1);
    write_text(&roms, "FF7 (Disc 2).cue", &cue2);
    write_tree(
        &roms,
        &[
            ("FF7 (Disc 1).bin", 1000),
            ("FF7 (Disc 2) (Track 1).bin", 2000),
            ("FF7_Disc2_Track2.bin", 300),
            ("FF7 (Disc 3).chd", 40),
            ("unrelated.bin", 99_999),
        ],
    );
    let playlist = join(&roms, "FF7.m3u");
    let [id] = fx.add([rom(&playlist, "ff7")]);
    fx.create(Setup::default()).measure(None).await;
    let total = m3u.len() + cue1.len() + 1000 + cue2.len() + 2000 + 300 + 40;
    assert_fields!(fx.size(&id), bytes: total as i64, how: How::File, path: Some(playlist.clone()));
    fx.close().await;
}

#[tokio::test]
async fn measure_adds_up_the_data_tracks_a_cue_sheet_names() {
    let fx = fixture().await;
    let roms = fx.at(&["roms"]);
    let cue = "FILE \"Game (Track 1).bin\" BINARY\nFILE \"Game (Track 2).bin\" BINARY\nFILE \"gone.bin\" BINARY\n";
    write_text(&roms, "Game.cue", cue);
    write_tree(
        &roms,
        &[("Game (Track 1).bin", 700), ("Game (Track 2).bin", 70)],
    );
    let [id] = fx.add([rom(&join(&roms, "Game.cue"), "game")]);
    fx.create(Setup::default()).measure(None).await;
    assert_fields!(fx.size(&id), bytes: cue.len() as i64 + 770, how: How::File);
    fx.close().await;
}

#[tokio::test]
async fn measure_adds_up_a_gog_like_install_folder_for_real() {
    let fx = fixture().await;
    let root = fx.at(&["GOG Games", "Witcher"]);
    write_tree(&root, &[("witcher.exe", 1234), ("data/x.dat", 66)]);
    let [id] = fx.add([gog_at("witcher", &root, json!({}))]);
    fx.create(Setup::default()).measure(None).await;
    assert_fields!(fx.size(&id), bytes: 1300, how: How::Folder, path: Some(root.clone()));
    fx.close().await;
}

#[tokio::test]
async fn measure_records_a_shared_install_folder_as_unmeasurable_without_walking() {
    let fx = fixture().await;
    let windows = fx.at(&["Windows"]);
    let desktop = home().join("Desktop").to_string_lossy().into_owned();
    let root = fx
        .dir
        .ancestors()
        .last()
        .expect("the root")
        .to_string_lossy()
        .into_owned();
    let system32 = join(&windows, "System32");
    let ids = fx.add([
        gog_at("desk", &desktop, json!({})),
        gog_at("root", &root, json!({})),
        gog_at("sys", &system32, json!({})),
    ]);
    let folder: FolderSpy = gives(Some(1));
    fx.create(Setup {
        folder: Some(folder.clone()),
        env: Some(env_with(vec![("SystemRoot", Some(windows))])),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(folder.count(), 0);
    for (id, path) in ids.iter().zip([desktop, root, system32]) {
        assert_fields!(fx.size(id), bytes: 0, path: Some(path), unmeasurable: Some(true));
    }
    fx.close().await;
}

#[tokio::test]
async fn measure_records_an_unmeasurable_entry_when_the_walk_gives_up() {
    let fx = fixture().await;
    let [id] = fx.add([fx.gog("big", "big")]);
    fx.create(Setup {
        folder: Some(gives(None)),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_fields!(fx.size(&id), bytes: 0, how: How::Folder, path: Some(fx.at(&["big"])),
        unmeasurable: Some(true));
    assert!(recent(&fx.size(&id).measured_at));
    assert_eq!(fx.updates(), [[id]]);
    fx.close().await;
}

#[tokio::test]
async fn measure_tries_an_unmeasurable_folder_again_only_after_7_days_and_quietly() {
    let fx = fixture().await;
    let big = fx.at(&["big"]);
    let [id] = fx.add([fx.gog("big", "big")]);
    fx.set_sizes(vec![(&id, unmeasurable(&big, 6 * DAY))]);
    fx.updates.lock().clear();
    let folder: FolderSpy = gives(None);
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    });
    svc.measure(None).await;
    assert_eq!(folder.count(), 0);

    fx.set_sizes(vec![(&id, unmeasurable(&big, 8 * DAY))]);
    svc.measure(None).await;
    assert_eq!(folder.count(), 1);
    assert_eq!(fx.size(&id).unmeasurable, Some(true));
    assert!(recent(&fx.size(&id).measured_at));
    // Same result as before: measured_at moved, nothing announced.
    assert!(fx.updates().is_empty());
    fx.close().await;
}

#[tokio::test]
async fn measure_replaces_an_unmeasurable_entry_once_the_folder_can_be_added_up() {
    let fx = fixture().await;
    let big = fx.at(&["big"]);
    let [id] = fx.add([fx.gog("big", "big")]);
    fx.set_sizes(vec![(&id, unmeasurable(&big, 8 * DAY))]);
    fx.updates.lock().clear();
    fx.create(Setup {
        folder: Some(gives(Some(5 * GB))),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_fields!(fx.size(&id), bytes: 5 * GB, how: How::Folder, path: Some(big.clone()),
        unmeasurable: None);
    assert_eq!(fx.updates(), [[id]]);
    fx.close().await;
}

#[tokio::test]
async fn measure_keeps_going_after_one_game_fails() {
    let fx = fixture().await;
    let [bad, good] = fx.add([fx.gog("bad", "bad"), fx.gog("good", "good")]);
    let folder: FolderSpy = spy(|d: String| {
        if d.ends_with("bad") {
            anyhow::bail!("EPERM");
        }
        Ok(Some(42))
    });
    fx.create(Setup {
        folder: Some(folder),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(fx.try_size(&bad), None);
    assert_eq!(fx.bytes(&good), 42);
    fx.close().await;
}

#[tokio::test]
async fn measure_reuses_a_folder_measurement_of_the_same_path_for_7_days() {
    let fx = fixture().await;
    let [id] = fx.add([fx.gog("w", "w")]);
    fx.set_sizes(vec![(&id, size(111, &fx.at(&["w"]), How::Folder, 6 * DAY))]);
    let folder: FolderSpy = gives(Some(222));
    fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(folder.count(), 0);
    assert_eq!(fx.bytes(&id), 111);
    fx.close().await;
}

#[tokio::test]
async fn measure_keeps_a_found_folder_size_of_the_same_path_for_good_however_old() {
    let fx = fixture().await;
    let [id] = fx.add([fx.gog("w", "w")]);
    fx.set_sizes(vec![(
        &id,
        size(111, &fx.at(&["w"]), How::Folder, 400 * DAY),
    )]);
    fx.updates.lock().clear();
    let folder: FolderSpy = gives(Some(222));
    fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(folder.count(), 0);
    assert_eq!(fx.bytes(&id), 111);
    assert!(fx.updates().is_empty());
    fx.close().await;
}

#[tokio::test]
async fn measure_does_not_walk_a_found_folder_size_again_on_later_passes() {
    let fx = fixture().await;
    let [id] = fx.add([fx.gog("w", "w")]);
    let folder: FolderSpy = gives(Some(222));
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    });
    svc.measure(None).await;
    svc.measure(None).await;
    svc.measure(Some(vec![id.clone()])).await;
    svc.refresh(&id).await;
    assert_eq!(folder.count(), 1);
    assert_eq!(fx.bytes(&id), 222);
    fx.close().await;
}

#[tokio::test]
async fn measure_measures_a_game_installed_after_the_first_pass_and_only_that_one() {
    let fx = fixture().await;
    let [first] = fx.add([fx.gog("a", "a")]);
    let folder: FolderSpy = spy(|d: String| Ok(Some(if d.ends_with('a') { 1 } else { 2 })));
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    });
    svc.measure(None).await;
    let [added] = fx.add([fx.gog("b", "b")]);
    svc.measure(None).await;
    assert_eq!(folder.calls(), [fx.at(&["a"]), fx.at(&["b"])]);
    assert_eq!(fx.bytes(&first), 1);
    assert_eq!(fx.bytes(&added), 2);
    fx.close().await;
}

#[tokio::test]
async fn measure_measures_a_found_size_again_once_the_install_moved() {
    let fx = fixture().await;
    let [id] = fx.add([fx.gog("w", "old")]);
    let folder: FolderSpy = spy(|d: String| Ok(Some(if d.ends_with("old") { 1 } else { 2 })));
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    });
    svc.measure(None).await;
    fx.merge(SourceId::Gog, vec![fx.gog("w", "new")], true);
    svc.measure(None).await;
    assert_eq!(folder.calls(), [fx.at(&["old"]), fx.at(&["new"])]);
    assert_fields!(fx.size(&id), bytes: 2, path: Some(fx.at(&["new"])));
    fx.close().await;
}

#[tokio::test]
async fn measure_measures_again_when_the_install_moved_to_another_folder() {
    let fx = fixture().await;
    let [id] = fx.add([fx.gog("w", "new")]);
    fx.set_sizes(vec![(&id, size(111, &fx.at(&["old"]), How::Folder, 0))]);
    let folder: FolderSpy = gives(Some(333));
    fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert!(folder.calls().contains(&fx.at(&["new"])));
    assert_fields!(fx.size(&id), bytes: 333, path: Some(fx.at(&["new"])));
    fx.close().await;
}

#[tokio::test]
async fn measure_takes_the_client_record_once_it_has_one_over_an_earlier_folder_walk() {
    let fx = fixture().await;
    let [id] = fx.add([fx.steam_sized(10, 0)]);
    fx.set_sizes(vec![(
        &id,
        size(111, &fx.at(&["steam", "10"]), How::Folder, 0),
    )]);
    fx.merge(SourceId::Steam, vec![fx.steam_sized(10, 999)], true);
    let folder: FolderSpy = gives(Some(1));
    fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(folder.count(), 0);
    assert_fields!(fx.size(&id), bytes: 999, how: How::Store);
    fx.close().await;
}

#[tokio::test]
async fn measure_walks_a_game_whose_client_record_went_away() {
    let fx = fixture().await;
    let [id] = fx.add([fx.steam_sized(10, 999)]);
    let folder: FolderSpy = gives(Some(444));
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    });
    svc.measure(None).await;
    assert_fields!(fx.size(&id), bytes: 999, how: How::Store);
    fx.merge(SourceId::Steam, vec![fx.steam_sized(10, 0)], true);
    svc.measure(None).await;
    assert_eq!(folder.count(), 1);
    assert_fields!(fx.size(&id), bytes: 444, how: How::Folder);
    fx.close().await;
}

#[tokio::test]
async fn measure_reuses_rom_measurements_of_the_same_path_and_re_stats_a_moved_one() {
    let fx = fixture().await;
    let f = fx.at(&["roms", "a.sfc"]);
    let d = fx.at(&["roms", "b"]);
    let moved = fx.at(&["roms", "c.sfc"]);
    let [a, b, c] = fx.add([rom(&f, "a"), rom(&d, "b"), rom(&moved, "c")]);
    fx.set_sizes(vec![
        (&a, size(10, &f, How::File, 30 * DAY)),
        (&b, size(20, &d, How::Folder, 30 * DAY)),
        (&c, size(30, &fx.at(&["old", "c.sfc"]), How::File, 0)),
    ]);
    let path: PathSpy = gives(Some(PathSize {
        bytes: 31,
        folder: false,
    }));
    fx.create(Setup {
        path: Some(path.clone()),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(path.calls(), [moved]);
    assert_eq!(fx.bytes(&a), 10);
    assert_eq!(fx.bytes(&b), 20);
    assert_eq!(fx.bytes(&c), 31);
    fx.close().await;
}

#[tokio::test]
async fn measure_measures_a_dumped_ps4_game_as_its_whole_folder_correcting_its_eboot_size() {
    let fx = fixture().await;
    let folder = fx.at(&["roms", "ps4", "GRAVITY RUSH 2"]);
    write_tree(
        &folder,
        &[
            ("eboot.bin", 100),
            ("sce_sys/param.sfo", 20),
            ("sce_module/libc.prx", 300),
            ("data/a.pak", 4000),
        ],
    );
    let eboot = join(&folder, "eboot.bin");
    let [id] = fx.add([scanned(json!({
        "source": "rom",
        "externalId": "ps4/GRAVITY RUSH 2/eboot.bin",
        "platformId": "ps4",
        "title": "x",
        "romPath": eboot,
        "launch": { "kind": "emulator", "systemId": "ps4", "romPath": eboot },
        "tracking": { "mode": "spawned" },
        "extra": { "fileSize": 100, "gameFolder": folder }
    }))]);
    // What earlier versions stored: the eboot.bin's own size.
    fx.set_sizes(vec![(&id, size(100, &eboot, How::File, 30 * DAY))]);
    fx.create(Setup::default()).measure(None).await;
    assert_fields!(fx.size(&id), bytes: 4420, how: How::Folder, path: Some(folder.clone()));
    // Measured once: the next pass keeps it.
    let path: PathSpy = gives(Some(PathSize {
        bytes: 1,
        folder: true,
    }));
    fx.create(Setup {
        path: Some(path.clone()),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(path.count(), 0);
    fx.close().await;
}

#[tokio::test]
async fn measure_skips_games_that_are_not_installed() {
    let fx = fixture().await;
    let [id] = fx.add([fx.gog("w", "w")]);
    fx.uninstall_all(SourceId::Gog);
    let folder: FolderSpy = gives(Some(1));
    fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(folder.count(), 0);
    assert_eq!(fx.try_size(&id), None);
    fx.close().await;
}

#[tokio::test]
async fn measure_does_not_write_a_game_uninstalled_while_its_folder_was_walked() {
    let fx = Arc::new(fixture().await);
    let [id] = fx.add([fx.gog("w", "w")]);
    let folder: FolderSpy = {
        let weak = Arc::downgrade(&fx);
        spy(move |_| {
            weak.upgrade()
                .expect("the fixture")
                .uninstall_all(SourceId::Gog);
            Ok(Some(99))
        })
    };
    fx.create(Setup {
        folder: Some(folder),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(fx.try_size(&id), None);
    assert!(fx.updates().is_empty());
    Arc::into_inner(fx).expect("the fixture").close().await;
}

#[tokio::test]
async fn measure_measures_only_the_asked_games_when_ids_are_given() {
    let fx = fixture().await;
    let [a, b] = fx.add([fx.steam_sized(1, 5), fx.steam_sized(2, 6)]);
    fx.create(Setup::default())
        .measure(Some(vec![b.clone()]))
        .await;
    assert_eq!(fx.try_size(&a), None);
    assert_eq!(fx.bytes(&b), 6);
    fx.close().await;
}

#[tokio::test]
async fn measure_writes_client_records_in_batches_of_25_with_one_library_changed_each() {
    let fx = fixture().await;
    let ids: [String; 30] = fx.add(std::array::from_fn(|i| {
        fx.steam_sized(100 + i as i64, 1000 + i as i64)
    }));
    fx.create(Setup::default()).measure(None).await;
    let updates = fx.updates();
    assert_eq!(updates.iter().map(Vec::len).collect::<Vec<_>>(), [25, 5]);
    let announced: BTreeSet<String> = updates.into_iter().flatten().collect();
    assert_eq!(announced, ids.iter().cloned().collect());
    for (i, id) in ids.iter().enumerate() {
        assert_eq!(fx.bytes(id), 1000 + i as i64);
    }
    fx.close().await;
}

/// A folder lookup that waits on `gate` for the folders ending in `slow`, and answers `quick` for the others.
fn gated_folder(gate: &Arc<Deferred<Option<i64>>>, slow: &'static str, quick: i64) -> FolderSpy {
    let gate = gate.clone();
    spy_async(move |d: String| {
        if d.ends_with(slow) {
            gate.promise()
        } else {
            std::future::ready(Ok(Some(quick))).boxed()
        }
    })
}

#[tokio::test]
async fn measure_measures_the_records_before_the_walks_and_writes_each_walk_as_it_is_done() {
    let fx = fixture().await;
    let [w1, rec, w2] = fx.add([
        fx.gog("w1", "w1"),
        fx.steam_sized(5, 55),
        fx.gog("w2", "w2"),
    ]);
    let gate = Arc::new(deferred::<Option<i64>>());
    let folder = gated_folder(&gate, "w2", 11);
    let run = fx
        .create(Setup {
            folder: Some(folder.clone()),
            ..Default::default()
        })
        .measure(None);
    wait_for("the second walk", || folder.count() == 2).await;
    // The second walk is still running: the first one's size is already in the library.
    assert_eq!(fx.bytes(&w1), 11);
    assert_eq!(fx.bytes(&rec), 55);
    assert_eq!(fx.try_size(&w2), None);
    gate.resolve(Some(22));
    run.await;
    assert_eq!(folder.calls(), [fx.at(&["w1"]), fx.at(&["w2"])]);
    assert_eq!(fx.updates().concat(), [rec, w1, w2.clone()]);
    assert_eq!(fx.updates().last(), Some(&vec![w2.clone()]));
    assert_eq!(fx.bytes(&w2), 22);
    fx.close().await;
}

#[tokio::test]
async fn measure_writes_the_client_records_before_the_first_walk_starts() {
    let fx = fixture().await;
    let [w1, rec] = fx.add([fx.gog("w1", "w1"), fx.steam_sized(5, 55)]);
    let gate = Arc::new(deferred::<Option<i64>>());
    let folder = gated_folder(&gate, "w1", 0);
    let run = fx
        .create(Setup {
            folder: Some(folder.clone()),
            ..Default::default()
        })
        .measure(None);
    wait_for("the walk", || folder.count() == 1).await;
    assert_eq!(fx.bytes(&rec), 55);
    gate.resolve(Some(11));
    run.await;
    assert_eq!(fx.updates(), [[rec], [w1]]);
    fx.close().await;
}

#[tokio::test]
async fn measure_does_not_rewrite_or_announce_unchanged_sizes() {
    let fx = fixture().await;
    fx.add([fx.steam_sized(1, 5), fx.steam_sized(2, 6)]);
    let svc = fx.create(Setup::default());
    svc.measure(None).await;
    assert_eq!(fx.updates().len(), 1);
    let times = || -> Vec<Option<String>> {
        fx.library
            .games()
            .into_iter()
            .map(|g| g.install_size.map(|s| s.measured_at))
            .collect()
    };
    let before = times();
    svc.measure(None).await;
    assert_eq!(fx.updates().len(), 1);
    assert_eq!(times(), before);
    fx.close().await;
}

#[tokio::test]
async fn measure_leaves_measured_at_of_a_found_folder_size_as_it_was() {
    let fx = fixture().await;
    let [id] = fx.add([fx.gog("w", "w")]);
    let before = size(111, &fx.at(&["w"]), How::Folder, 8 * DAY);
    fx.set_sizes(vec![(&id, before.clone())]);
    fx.updates.lock().clear();
    fx.create(Setup {
        folder: Some(gives(Some(111))),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert!(fx.updates().is_empty());
    assert_eq!(fx.size(&id).measured_at, before.measured_at);
    fx.close().await;
}

#[tokio::test]
async fn measure_announces_only_the_games_whose_size_changed() {
    let fx = fixture().await;
    let [a, _] = fx.add([fx.steam_sized(1, 5), fx.steam_sized(2, 6)]);
    let svc = fx.create(Setup::default());
    svc.measure(None).await;
    fx.merge(
        SourceId::Steam,
        vec![fx.steam_sized(1, 50), fx.steam_sized(2, 6)],
        true,
    );
    svc.measure(None).await;
    assert_eq!(fx.updates()[1], [a.clone()]);
    assert_eq!(fx.bytes(&a), 50);
    fx.close().await;
}

#[tokio::test]
async fn measure_queues_ids_asked_for_while_a_pass_runs_into_one_more_pass() {
    let fx = fixture().await;
    let [a, b, c] = fx.add([fx.gog("a", "a"), fx.gog("b", "b"), fx.gog("c", "c")]);
    let gate = Arc::new(deferred::<Option<i64>>());
    let folder = gated_folder(&gate, "a", 7);
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    });
    let first = svc.measure(Some(vec![a.clone()]));
    wait_for("the first walk", || folder.count() == 1).await;
    let second = svc.measure(Some(vec![b.clone()]));
    let third = svc.measure(Some(vec![c.clone()]));
    // While running, every caller waits on the same run.
    assert!(second.ptr_eq(&first));
    assert!(third.ptr_eq(&first));
    assert_eq!(folder.count(), 1);
    gate.resolve(Some(3));
    first.clone().await;
    assert_eq!(
        folder.calls(),
        [fx.at(&["a"]), fx.at(&["b"]), fx.at(&["c"])]
    );
    assert_eq!(fx.bytes(&a), 3);
    assert_eq!(fx.bytes(&b), 7);
    assert_eq!(fx.bytes(&c), 7);
    // The run is over: a new call starts a new one.
    let next = svc.measure(Some(vec![a]));
    assert!(!next.ptr_eq(&first));
    next.await;
    fx.close().await;
}

/// Not in the TS tests, where a pass starts inside the call: here its task has not had a turn yet.
#[tokio::test]
async fn measure_keeps_ids_asked_for_before_the_pass_gets_its_first_turn() {
    let fx = fixture().await;
    let [a, b] = fx.add([fx.gog("a", "a"), fx.gog("b", "b")]);
    let folder: FolderSpy = gives(Some(7));
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    });
    let first = svc.measure(Some(vec![a.clone()]));
    let second = svc.measure(Some(vec![b.clone()]));
    assert!(second.ptr_eq(&first));
    first.await;
    assert_eq!(folder.calls(), [fx.at(&["a"]), fx.at(&["b"])]);
    assert_eq!(fx.bytes(&a), 7);
    assert_eq!(fx.bytes(&b), 7);
    fx.close().await;
}

#[tokio::test]
async fn measure_of_the_whole_library_while_running_widens_the_queued_pass_to_all() {
    let fx = fixture().await;
    let [a, b] = fx.add([fx.gog("a", "a"), fx.gog("b", "b")]);
    let gate = Arc::new(deferred::<Option<i64>>());
    let folder = gated_folder(&gate, "a", 8);
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    });
    let run = svc.measure(Some(vec![a.clone()]));
    wait_for("the first walk", || folder.count() == 1).await;
    drop(svc.measure(Some(vec![b.clone()])));
    drop(svc.measure(None));
    gate.resolve(Some(4));
    run.await;
    assert_eq!(fx.bytes(&a), 4);
    assert_eq!(fx.bytes(&b), 8);
    fx.close().await;
}

#[tokio::test]
async fn measure_does_nothing_after_dispose() {
    let fx = fixture().await;
    let [id] = fx.add([fx.steam_sized(1, 5)]);
    let svc = fx.create(Setup::default());
    drop(svc.dispose());
    svc.measure(None).await;
    assert_eq!(fx.try_size(&id), None);
    fx.close().await;
}

#[tokio::test]
async fn measure_flushes_the_record_batch_before_the_first_walk() {
    let fx = fixture().await;
    let [w1, w2, r1, r2] = fx.add([
        fx.gog("w1", "w1"),
        fx.gog("w2", "w2"),
        fx.steam_sized(5, 55),
        fx.epic("e", json!({ "epicInstallSize": 66 }), None),
    ]);
    fx.create(Setup {
        folder: Some(gives(Some(1))),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(fx.updates(), [vec![r1, r2], vec![w1], vec![w2]]);
    fx.close().await;
}

#[tokio::test]
async fn measure_records_a_manual_game_whose_folder_holds_several_games_as_unmeasurable() {
    let fx = fixture().await;
    let games = fx.at(&["Games"]);
    write_tree(
        &games,
        &[
            ("game.exe", 1),
            ("Celeste/Celeste.exe", 10),
            ("Hollow Knight/hollow_knight.exe", 20),
        ],
    );
    let [id] = fx.add([manual(&games, "Games")]);
    let folder: FolderSpy = gives(Some(1));
    fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(folder.count(), 0);
    assert_fields!(fx.size(&id), bytes: 0, path: Some(games.clone()), unmeasurable: Some(true));
    fx.close().await;
}

#[tokio::test]
async fn measure_walks_a_manual_folder_with_only_one_game_subfolder_or_exes_deeper_down() {
    let fx = fixture().await;
    let one = fx.at(&["One"]);
    write_tree(
        &one,
        &[
            ("game.exe", 1),
            ("Tools/tool.exe", 2),
            ("Data/readme.txt", 3),
        ],
    );
    let deep = fx.at(&["Deep"]);
    write_tree(
        &deep,
        &[
            ("game.exe", 1),
            ("A/bin/a.exe", 2),
            ("B/bin/b.exe", 3),
            ("C/c.EXE.txt", 4),
        ],
    );
    let [a, b] = fx.add([manual(&one, "One"), manual(&deep, "Deep")]);
    let folder: FolderSpy = gives(Some(77));
    fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(folder.count(), 2);
    assert_fields!(fx.size(&a), bytes: 77, how: How::Folder);
    assert_fields!(fx.size(&b), bytes: 77, how: How::Folder);
    fx.close().await;
}

#[tokio::test]
async fn measure_counts_a_subfolder_exe_whatever_the_case_of_its_extension() {
    let fx = fixture().await;
    let games = fx.at(&["Games"]);
    write_tree(&games, &[("A/A.EXE", 1), ("B/b.Exe", 2)]);
    let [id] = fx.add([manual(&games, "Games")]);
    fx.create(Setup {
        folder: Some(gives(Some(1))),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(fx.size(&id).unmeasurable, Some(true));
    fx.close().await;
}

#[tokio::test]
async fn measure_records_a_manual_game_in_a_steam_library_folder_as_unmeasurable() {
    let fx = fixture().await;
    let apps = fx.at(&["SteamLibrary", "steamapps"]);
    let common = join(&apps, "common");
    std::fs::create_dir_all(&common).unwrap();
    let [a, c] = fx.add([manual(&apps, "Apps"), manual(&common, "Common")]);
    let folder: FolderSpy = gives(Some(1));
    fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(folder.count(), 0);
    assert_eq!(fx.size(&a).unmeasurable, Some(true));
    assert_eq!(fx.size(&c).unmeasurable, Some(true));
    fx.close().await;
}

#[tokio::test]
async fn measure_still_walks_a_store_game_whose_folder_holds_several_game_folders() {
    let fx = fixture().await;
    let root = fx.at(&["GOG Games", "Collection"]);
    write_tree(&root, &[("A/a.exe", 1), ("B/b.exe", 2)]);
    let [id] = fx.add([gog_at("coll", &root, json!({}))]);
    let folder: FolderSpy = gives(Some(3));
    fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(folder.calls(), [root]);
    assert_fields!(fx.size(&id), bytes: 3, how: How::Folder);
    fx.close().await;
}

#[tokio::test]
async fn measure_never_asks_a_store_while_measuring_installed_games() {
    let fx = fixture().await;
    fx.add([
        fx.steam_sized(1, 5),
        fx.gog("g", "g"),
        fx.epic("e", json!({}), None),
    ]);
    fx.create(Setup {
        folder: Some(gives(Some(3))),
        ..Default::default()
    })
    .measure(None)
    .await;
    fx.lookups().assert_quiet();
    fx.close().await;
}

// ---------------------------------------------------------------------------
// refresh: installed games
// ---------------------------------------------------------------------------

#[tokio::test]
async fn refresh_returns_none_for_an_unknown_game() {
    let fx = fixture().await;
    assert_eq!(fx.create(Setup::default()).refresh("nope").await, None);
    fx.close().await;
}

#[tokio::test]
async fn refresh_measures_an_installed_game_that_has_no_size_yet() {
    let fx = fixture().await;
    let root = fx.at(&["w"]);
    write_tree(&root, &[("a.bin", 321)]);
    let [id] = fx.add([fx.gog("w", "w")]);
    let got = refresh_size(&fx.create(Setup::default()), &id).await;
    assert_fields!(got, bytes: 321, how: How::Folder, path: Some(root.clone()));
    assert_eq!(fx.bytes(&id), 321);
    assert_eq!(fx.updates(), [[id]]);
    fx.lookups().assert_quiet();
    fx.close().await;
}

#[tokio::test]
async fn refresh_leaves_an_installed_game_with_a_current_size_alone() {
    let fx = fixture().await;
    let [id, s] = fx.add([fx.gog("w", "w"), fx.steam_sized(7, 70)]);
    fx.set_sizes(vec![
        // A found folder size does not age either.
        (&id, size(5, &fx.at(&["w"]), How::Folder, 60 * DAY)),
        (&s, size(70, &fx.at(&["steam", "7"]), How::Store, 90 * DAY)),
    ]);
    let folder: FolderSpy = gives(Some(9));
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    });
    assert_eq!(refresh_size(&svc, &id).await.bytes, 5);
    // A client record does not age.
    assert_eq!(refresh_size(&svc, &s).await.bytes, 70);
    assert_eq!(folder.count(), 0);
    fx.close().await;
}

#[tokio::test]
async fn refresh_measures_again_an_old_unmeasurable_entry_another_path_or_an_outdated_record() {
    let fx = fixture().await;
    let [id, moved, s] = fx.add([
        fx.gog("w", "w"),
        fx.gog("m", "m-new"),
        fx.steam_sized(7, 71),
    ]);
    fx.set_sizes(vec![
        (&id, unmeasurable(&fx.at(&["w"]), 8 * DAY)),
        (&moved, size(5, &fx.at(&["m-old"]), How::Folder, 0)),
        (&s, size(70, &fx.at(&["steam", "7"]), How::Store, 0)),
    ]);
    fx.updates.lock().clear();
    let folder: FolderSpy = gives(Some(9));
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    });
    assert_eq!(refresh_size(&svc, &id).await.bytes, 9);
    assert_fields!(refresh_size(&svc, &moved).await, bytes: 9, path: Some(fx.at(&["m-new"])));
    assert_fields!(refresh_size(&svc, &s).await, bytes: 71, how: How::Store);
    assert_eq!(folder.count(), 2);
    assert_eq!(fx.updates(), [[id], [moved], [s]]);
    fx.close().await;
}

#[tokio::test]
async fn refresh_returns_the_game_unchanged_when_the_installed_measurement_fails() {
    let fx = fixture().await;
    let [id] = fx.add([fx.gog("w", "w")]);
    let svc = fx.create(Setup {
        folder: Some(throws("EPERM")),
        ..Default::default()
    });
    let got = svc.refresh(&id).await.expect("the game");
    assert_eq!(got.id, id);
    assert_eq!(got.install_size, None);
    assert_eq!(got.metadata.storage, None);
    fx.close().await;
}

#[tokio::test]
async fn refresh_falls_back_to_the_stores_size_when_the_installed_folder_cannot_be_measured() {
    let fx = fixture().await;
    let desktop = home().join("Desktop").to_string_lossy().into_owned();
    let product = json!({ "gogProductId": "1207658924" });
    let [id] = fx.add([gog_at("1207658924", &desktop, product)]);
    let gog: GogSpy = gives(Some(3 * GB));
    let folder: FolderSpy = gives(Some(1));
    let got = fx
        .create(Setup {
            folder: Some(folder.clone()),
            gog: Some(gog.clone()),
            ..Default::default()
        })
        .refresh(&id)
        .await
        .expect("the game");
    assert_eq!(folder.count(), 0);
    assert_eq!(gog.calls(), ["1207658924"]);
    assert_fields!(got.install_size.expect("a size"), bytes: 0, path: Some(desktop.clone()),
        unmeasurable: Some(true));
    assert_fields!(got.metadata.storage.expect("a store size"), bytes: Some(3 * GB),
        how: Some(StoreHow::Gog));
    assert_eq!(fx.storage(&id).bytes, Some(3 * GB));
    assert_eq!(fx.updates(), [[id.clone()]]);
    assert_eq!(fx.metadata_changes(), [[id]]);
    fx.close().await;
}

#[tokio::test]
async fn refresh_falls_back_to_the_store_size_for_an_unmeasurable_entry_that_is_still_current() {
    let fx = fixture().await;
    let [id] = fx.add([fx.steam_sized(9, 0)]);
    fx.set_sizes(vec![(&id, unmeasurable(&fx.at(&["steam", "9"]), DAY))]);
    let folder: FolderSpy = gives(Some(1));
    let exact: ExactSpy = gives(Some(12 * GB));
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        exact: Some(exact.clone()),
        ..Default::default()
    });
    let got = refresh_storage(&svc, &id).await;
    assert_eq!(folder.count(), 0);
    assert_eq!(exact.calls(), [9]);
    assert_fields!(got, bytes: Some(12 * GB), how: Some(StoreHow::Steam));
    fx.close().await;
}

#[tokio::test]
async fn refresh_does_not_ask_the_store_for_an_installed_measured_game() {
    let fx = fixture().await;
    let [id] = fx.add([fx.steam_sized(9, 99)]);
    fx.create(Setup::default()).refresh(&id).await;
    fx.lookups().assert_quiet();
    assert_eq!(fx.try_storage(&id), None);
    fx.close().await;
}

// ---------------------------------------------------------------------------
// refresh: store sizes of games that are not installed
// ---------------------------------------------------------------------------

/// A library with Steam's game `app_id`, not installed.
async fn with_steam(app_id: i64) -> (Fixture, String) {
    let fx = fixture().await;
    let [id] = fx.add([fx.steam(app_id)]);
    fx.uninstall_all(SourceId::Steam);
    (fx, id)
}

/// A library with one Epic game, not installed.
async fn with_epic(id: &str, extra: Value, title: Option<&str>) -> (Fixture, String) {
    let fx = fixture().await;
    let [game] = fx.add([fx.epic(id, extra, title)]);
    fx.uninstall_all(SourceId::Epic);
    (fx, game)
}

const EIGHT_GB: &str = "<strong>Storage:</strong> 8 GB";

#[tokio::test]
async fn refresh_records_what_steam_installs_for_the_games_own_steam_app_exactly() {
    let (fx, id) = with_steam(620).await;
    let exact: ExactSpy = gives(Some(11 * GB));
    let svc = fx.create(Setup {
        exact: Some(exact.clone()),
        ..Default::default()
    });
    let got = refresh_storage(&svc, &id).await;
    assert_eq!(exact.calls(), [620]);
    assert_eq!(fx.lookups().details.count(), 0);
    assert_eq!(fx.lookups().search.count(), 0);
    assert_fields!(got, bytes: Some(11 * GB), how: Some(StoreHow::Steam), steam_app_id: None);
    assert!(recent(&fx.storage(&id).checked_at));
    assert_eq!(fx.try_size(&id), None);
    assert_eq!(fx.metadata_changes(), [[id]]);
    fx.close().await;
}

#[tokio::test]
async fn refresh_records_steams_storage_requirement_when_steam_lists_no_depots() {
    let (fx, id) = with_steam(620).await;
    let store: DetailsSpy = gives(details(
        "<ul><li><strong>Storage:</strong> 8 GB available space</li></ul>",
    ));
    let svc = fx.create(Setup {
        details: Some(store.clone()),
        ..Default::default()
    });
    let got = refresh_storage(&svc, &id).await;
    assert_eq!(fx.lookups().exact.calls(), [620]);
    assert_eq!(store.calls(), [620]);
    assert_fields!(got, bytes: Some(8 * GB), how: Some(StoreHow::Requirement), steam_app_id: None);
    assert_eq!(fx.storage(&id).bytes, Some(8 * GB));
    assert_eq!(fx.try_size(&id), None);
    assert_eq!(fx.metadata_changes(), [[id]]);
    fx.close().await;
}

#[tokio::test]
async fn refresh_falls_back_to_the_requirement_when_the_exact_lookup_fails() {
    let (fx, id) = with_steam(620).await;
    let svc = fx.create(Setup {
        exact: Some(throws("503")),
        details: Some(gives(details("<strong>Storage:</strong> 1,200 MB"))),
        ..Default::default()
    });
    assert_fields!(refresh_storage(&svc, &id).await, bytes: Some(1200 * MB),
        how: Some(StoreHow::Requirement));
    fx.close().await;
}

#[tokio::test]
async fn refresh_prefers_the_recommended_requirement_over_the_minimum() {
    let (fx, id) = with_steam(620).await;
    let svc = fx.create(Setup {
        details: Some(gives(details_with(json!({ "pc_requirements": {
            "minimum": "<strong>Storage:</strong> 4 GB",
            "recommended": "<strong>Storage:</strong> 12 GB"
        } })))),
        ..Default::default()
    });
    assert_eq!(refresh_storage(&svc, &id).await.bytes, Some(12 * GB));
    fx.close().await;
}

#[tokio::test]
async fn refresh_records_the_check_without_bytes_when_steam_names_no_size() {
    let fx = fixture().await;
    let [a, b] = fx.add([fx.steam(1), fx.steam(2)]);
    fx.uninstall_all(SourceId::Steam);
    let svc = fx.create(Setup {
        details: Some(spy(|app_id: i64| {
            Ok(if app_id == 1 {
                details("<strong>OS:</strong> Windows 10")
            } else {
                None
            })
        })),
        ..Default::default()
    });
    for id in [&a, &b] {
        let got = refresh_storage(&svc, id).await;
        assert_fields!(&got, bytes: None, how: None);
        assert!(recent(&got.checked_at));
    }
    assert_eq!(fx.metadata_changes(), [[a], [b]]);
    fx.close().await;
}

#[tokio::test]
async fn refresh_never_asks_again_for_a_size_it_found_however_old() {
    let (fx, id) = with_steam(620).await;
    let store: DetailsSpy = gives(details("Storage: 2 GB"));
    let svc = fx.create(Setup {
        details: Some(store.clone()),
        ..Default::default()
    });
    for age in [29 * DAY, 31 * DAY, 400 * DAY] {
        fx.set_storage(
            &id,
            GameMetadataStorage {
                bytes: Some(GB),
                checked_at: ago(age),
                ..none()
            },
        );
        assert_eq!(refresh_storage(&svc, &id).await.bytes, Some(GB));
        svc.fill_store_sizes().await;
    }
    assert_eq!(store.count(), 0);
    assert_eq!(fx.lookups().exact.count(), 0);
    fx.close().await;
}

#[tokio::test]
async fn refresh_asks_a_check_that_found_no_size_again_after_30_days_not_before() {
    let (fx, id) = with_steam(620).await;
    let store: DetailsSpy = gives(details("Storage: 2 GB"));
    let svc = fx.create(Setup {
        details: Some(store.clone()),
        ..Default::default()
    });
    let checked = |age| GameMetadataStorage {
        checked_at: ago(age),
        ..none()
    };
    fx.set_storage(&id, checked(29 * DAY));
    assert_eq!(refresh_storage(&svc, &id).await.bytes, None);
    svc.fill_store_sizes().await;
    assert_eq!(store.count(), 0);
    assert_eq!(fx.lookups().exact.count(), 0);

    fx.set_storage(&id, checked(31 * DAY));
    assert_eq!(refresh_storage(&svc, &id).await.bytes, Some(2 * GB));
    assert_eq!(store.count(), 1);
    fx.close().await;
}

#[tokio::test]
async fn refresh_records_nothing_when_every_steam_lookup_fails_so_the_next_open_asks_again() {
    let (fx, id) = with_steam(620).await;
    let store: DetailsSpy = throws("429");
    let exact: ExactSpy = throws("429");
    let svc = fx.create(Setup {
        details: Some(store.clone()),
        exact: Some(exact.clone()),
        ..Default::default()
    });
    assert_eq!(svc.refresh(&id).await.expect("the game").id, id);
    assert_eq!(fx.try_storage(&id), None);
    assert!(fx.metadata_changes().is_empty());
    svc.refresh(&id).await;
    assert_eq!(store.count(), 2);
    assert_eq!(exact.count(), 2);
    fx.close().await;
}

#[tokio::test]
async fn refresh_records_a_partial_empty_check_when_one_source_had_nothing_and_another_failed() {
    let (fx, id) = with_steam(620).await;
    let svc = fx.create(Setup {
        details: Some(throws("429")),
        ..Default::default()
    });
    assert_storage(
        refresh_storage(&svc, &id).await,
        GameMetadataStorage {
            partial: Some(true),
            ..none()
        },
    );
    assert_eq!(fx.metadata_changes(), [[id]]);
    fx.close().await;
}

#[tokio::test]
async fn refresh_marks_a_requirement_found_while_the_exact_lookup_failed_as_partial() {
    let (fx, id) = with_steam(620).await;
    let svc = fx.create(Setup {
        exact: Some(throws("503")),
        details: Some(gives(details(EIGHT_GB))),
        ..Default::default()
    });
    assert_storage(
        refresh_storage(&svc, &id).await,
        GameMetadataStorage {
            bytes: Some(8 * GB),
            how: Some(StoreHow::Requirement),
            partial: Some(true),
            ..none()
        },
    );
    fx.close().await;
}

#[tokio::test]
async fn refresh_does_not_mark_a_result_partial_when_no_source_failed() {
    let (fx, id) = with_steam(620).await;
    let svc = fx.create(Setup {
        details: Some(gives(details(EIGHT_GB))),
        ..Default::default()
    });
    assert_storage(
        refresh_storage(&svc, &id).await,
        GameMetadataStorage {
            bytes: Some(8 * GB),
            how: Some(StoreHow::Requirement),
            ..none()
        },
    );
    fx.close().await;
}

#[tokio::test]
async fn refresh_keeps_a_partial_result_that_found_a_size_however_old() {
    let (fx, id) = with_steam(620).await;
    fx.set_storage(
        &id,
        GameMetadataStorage {
            bytes: Some(GB),
            how: Some(StoreHow::Requirement),
            partial: Some(true),
            checked_at: ago(40 * DAY),
            ..none()
        },
    );
    let svc = fx.create(Setup::default());
    assert_fields!(refresh_storage(&svc, &id).await, bytes: Some(GB), partial: Some(true));
    fx.lookups().assert_quiet();
    fx.close().await;
}

#[tokio::test]
async fn refresh_looks_a_steam_size_from_older_depot_rules_up_once_more_then_keeps_it() {
    let (fx, id) = with_steam(582660).await;
    // 709.73 GB: Black Desert counted nine copies.
    let (wrong, right) = (762_066_784_747, 94_639_604_039);
    fx.set_storage(
        &id,
        GameMetadataStorage {
            bytes: Some(wrong),
            how: Some(StoreHow::Steam),
            checked_at: ago(0),
            ..none()
        },
    );
    let exact: ExactSpy = gives(Some(right));
    let svc = fx.create(Setup {
        exact: Some(exact.clone()),
        ..Default::default()
    });
    let got = refresh_storage(&svc, &id).await;
    assert_eq!(exact.count(), 1);
    assert_fields!(got, bytes: Some(right), how: Some(StoreHow::Steam),
        steam_rules: Some(STEAM_SIZE_RULES));
    svc.refresh(&id).await;
    assert_eq!(exact.count(), 1);
    fx.close().await;
}

#[tokio::test]
async fn refresh_keeps_an_older_rules_steam_size_when_the_new_lookup_fails() {
    let (fx, id) = with_steam(620).await;
    let old = GameMetadataStorage {
        bytes: Some(11 * GB),
        how: Some(StoreHow::Steam),
        checked_at: ago(0),
        ..none()
    };
    fx.set_storage(&id, old.clone());
    let exact: ExactSpy = throws("HTTP 429");
    let store: DetailsSpy = gives(details(
        "<ul><li><strong>Storage:</strong> 40 GB available space</li></ul>",
    ));
    let svc = fx.create(Setup {
        exact: Some(exact.clone()),
        details: Some(store.clone()),
        ..Default::default()
    });
    assert_eq!(refresh_storage(&svc, &id).await, old);
    // Never the store estimate in its place.
    assert_eq!(store.count(), 0);
    // Still due: the next lookup that works updates it.
    exact.set(|_| Ok(Some(11 * GB)));
    assert_fields!(refresh_storage(&svc, &id).await, bytes: Some(11 * GB),
        how: Some(StoreHow::Steam), steam_rules: Some(STEAM_SIZE_RULES));
    fx.close().await;
}

#[tokio::test]
async fn refresh_re_checks_an_older_rules_steam_match_by_the_matched_app() {
    let (fx, id) = with_epic("hades", json!({}), Some("Hades")).await;
    fx.set_storage(
        &id,
        GameMetadataStorage {
            bytes: Some(15 * GB),
            how: Some(StoreHow::SteamMatch),
            steam_app_id: Some(1145360),
            match_key: text("hades"),
            checked_at: ago(0),
            ..none()
        },
    );
    let exact: ExactSpy = gives(None);
    let svc = fx.create(Setup {
        exact: Some(exact.clone()),
        ..Default::default()
    });
    // Kept when Steam lists no size now.
    assert_fields!(refresh_storage(&svc, &id).await, bytes: Some(15 * GB),
        how: Some(StoreHow::SteamMatch), steam_app_id: Some(1145360),
        steam_rules: Some(STEAM_SIZE_RULES));
    assert_eq!(exact.calls(), [1145360]);
    svc.refresh(&id).await;
    assert_eq!(exact.count(), 1);
    fx.close().await;
}

#[tokio::test]
async fn refresh_asks_a_partial_check_without_a_size_again_after_a_day_and_drops_the_flag() {
    let (fx, id) = with_steam(620).await;
    let exact: ExactSpy = gives(Some(11 * GB));
    let svc = fx.create(Setup {
        exact: Some(exact.clone()),
        ..Default::default()
    });
    let partial = |age| GameMetadataStorage {
        partial: Some(true),
        checked_at: ago(age),
        ..none()
    };
    fx.set_storage(&id, partial(23 * HOUR));
    assert_eq!(refresh_storage(&svc, &id).await.bytes, None);
    assert_eq!(exact.count(), 0);

    fx.set_storage(&id, partial(25 * HOUR));
    let got = refresh_storage(&svc, &id).await;
    assert_eq!(exact.count(), 1);
    assert!(recent(&got.checked_at));
    assert_storage(
        got,
        GameMetadataStorage {
            bytes: Some(11 * GB),
            how: Some(StoreHow::Steam),
            steam_rules: Some(STEAM_SIZE_RULES),
            ..none()
        },
    );
    fx.close().await;
}

/// A Steam size by the current rules, checked `age` ago.
fn steam_storage(bytes: i64, age: i64) -> GameMetadataStorage {
    GameMetadataStorage {
        bytes: Some(bytes),
        how: Some(StoreHow::Steam),
        steam_rules: Some(STEAM_SIZE_RULES),
        checked_at: ago(age),
        ..none()
    }
}

#[tokio::test]
async fn refresh_keeps_a_complete_result_even_when_it_is_older_than_a_day() {
    let (fx, id) = with_steam(620).await;
    let svc = fx.create(Setup::default());
    fx.set_storage(&id, steam_storage(GB, 2 * DAY));
    svc.refresh(&id).await;
    fx.lookups().assert_quiet();
    fx.close().await;
}

#[tokio::test]
async fn refresh_uses_the_steam_app_id_an_epic_game_carries_without_searching_by_title() {
    let (fx, id) = with_epic("hades", json!({ "steamAppId": 1145360 }), None).await;
    let exact: ExactSpy = gives(Some(15 * GB));
    let svc = fx.create(Setup {
        exact: Some(exact.clone()),
        ..Default::default()
    });
    let got = refresh_storage(&svc, &id).await;
    assert_eq!(exact.calls(), [1145360]);
    assert_eq!(fx.lookups().search.count(), 0);
    assert_fields!(got, bytes: Some(15 * GB), how: Some(StoreHow::Steam));
    fx.close().await;
}

#[tokio::test]
async fn refresh_uses_the_requirement_of_an_epic_games_own_steam_app() {
    let (fx, id) = with_epic("hades", json!({ "steamAppId": 1145360 }), None).await;
    let store: DetailsSpy = gives(details("Storage: 15 GB"));
    let svc = fx.create(Setup {
        details: Some(store.clone()),
        ..Default::default()
    });
    let got = refresh_storage(&svc, &id).await;
    assert_eq!(store.calls(), [1145360]);
    assert_fields!(got, bytes: Some(15 * GB), how: Some(StoreHow::Requirement),
        steam_app_id: None);
    fx.close().await;
}

#[tokio::test]
async fn refresh_records_a_gog_games_installer_size_by_its_product_id() {
    let fx = fixture().await;
    let product = json!({ "gogProductId": "1207658924" });
    let [id] = fx.add([gog_at("witcher", &fx.at(&["w"]), product)]);
    fx.uninstall_all(SourceId::Gog);
    let gog: GogSpy = gives(Some(2 * GB));
    let svc = fx.create(Setup {
        gog: Some(gog.clone()),
        ..Default::default()
    });
    let got = refresh_storage(&svc, &id).await;
    assert_eq!(gog.calls(), ["1207658924"]);
    assert_eq!(fx.lookups().search.count(), 0);
    assert_fields!(got, bytes: Some(2 * GB), how: Some(StoreHow::Gog));
    fx.close().await;
}

#[tokio::test]
async fn refresh_uses_the_gog_external_id_when_the_game_carries_no_product_id() {
    let fx = fixture().await;
    let [id] = fx.add([fx.gog("1495134320", "w")]);
    fx.uninstall_all(SourceId::Gog);
    let gog: GogSpy = gives(Some(GB));
    fx.create(Setup {
        gog: Some(gog.clone()),
        ..Default::default()
    })
    .refresh(&id)
    .await;
    assert_eq!(gog.calls(), ["1495134320"]);
    fx.close().await;
}

#[tokio::test]
async fn refresh_takes_the_size_of_the_same_game_from_a_steam_copy_in_the_library() {
    let fx = fixture().await;
    let [copy, id] = fx.add([
        fx.steam_as(782330, json!({}), Some("DOOM: Eternal®")),
        fx.epic("doom", json!({}), Some("Doom Eternal")),
    ]);
    fx.uninstall_all(SourceId::Steam);
    fx.uninstall_all(SourceId::Epic);
    let exact: ExactSpy = gives(Some(80 * GB));
    let svc = fx.create(Setup {
        exact: Some(exact.clone()),
        ..Default::default()
    });
    let got = refresh_storage(&svc, &id).await;
    assert_eq!(fx.lookups().search.count(), 0);
    assert_eq!(exact.calls(), [782330]);
    assert_fields!(got, bytes: Some(80 * GB), how: Some(StoreHow::SteamMatch),
        steam_app_id: Some(782330));
    assert_eq!(fx.try_storage(&copy), None);
    fx.close().await;
}

#[tokio::test]
async fn refresh_matches_a_steam_copy_whose_title_carries_a_trademark_sign() {
    let fx = fixture().await;
    let [_, id] = fx.add([
        fx.steam_as(782330, json!({}), Some("DOOM Eternal™")),
        fx.epic("doom", json!({}), Some("Doom Eternal")),
    ]);
    fx.uninstall_all(SourceId::Epic);
    let svc = fx.create(Setup {
        exact: Some(gives(Some(80 * GB))),
        ..Default::default()
    });
    let got = refresh_storage(&svc, &id).await;
    assert_eq!(fx.lookups().search.count(), 0);
    assert_fields!(got, how: Some(StoreHow::SteamMatch), steam_app_id: Some(782330));
    fx.close().await;
}

#[tokio::test]
async fn refresh_searches_steam_by_the_games_title_override_first_without_a_steam_copy() {
    let fx = fixture().await;
    // "Hades II" in the library is another game, not a copy.
    let [_, id] = fx.add([
        fx.steam_as(1, json!({}), Some("Hades II")),
        fx.epic("hades", json!({}), Some("Hades (Epic)")),
    ]);
    fx.uninstall_all(SourceId::Epic);
    fx.set_title(&id, "  Hades  ");
    let search: SearchSpy = gives(Some(1145360));
    let exact: ExactSpy = spy(|app_id| Ok(Some(if app_id == 1145360 { 15 * GB } else { 1 })));
    let svc = fx.create(Setup {
        search: Some(search.clone()),
        exact: Some(exact.clone()),
        ..Default::default()
    });
    let got = refresh_storage(&svc, &id).await;
    assert_eq!(search.calls(), ["Hades"]);
    assert_eq!(exact.calls(), [1145360]);
    assert_fields!(got, bytes: Some(15 * GB), how: Some(StoreHow::SteamMatch),
        steam_app_id: Some(1145360));
    fx.close().await;
}

#[tokio::test]
async fn refresh_uses_the_matched_steam_apps_requirement_when_steam_lists_no_depots_for_it() {
    let (fx, id) = with_epic("fn", json!({}), Some("Some Game")).await;
    let store: DetailsSpy = gives(details("Storage: 1,5 GB"));
    let svc = fx.create(Setup {
        search: Some(gives(Some(42))),
        details: Some(store.clone()),
        ..Default::default()
    });
    let got = refresh_storage(&svc, &id).await;
    assert_eq!(fx.lookups().exact.calls(), [42]);
    assert_eq!(store.calls(), [42]);
    assert_fields!(got, bytes: Some(GB * 3 / 2), how: Some(StoreHow::Requirement),
        steam_app_id: Some(42));
    fx.close().await;
}

#[tokio::test]
async fn refresh_tries_the_gog_installer_before_the_steam_match() {
    let fx = fixture().await;
    let [id] = fx.add([fx.gog("1", "g")]);
    fx.uninstall_all(SourceId::Gog);
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let gog: GogSpy = {
        let order = order.clone();
        spy(move |_| {
            order.lock().push("gog");
            Ok(None)
        })
    };
    let search: SearchSpy = {
        let order = order.clone();
        spy(move |_| {
            order.lock().push("search");
            Ok(Some(77))
        })
    };
    let svc = fx.create(Setup {
        gog: Some(gog),
        search: Some(search.clone()),
        exact: Some(gives(Some(7 * GB))),
        ..Default::default()
    });
    let got = refresh_storage(&svc, &id).await;
    assert_eq!(*order.lock(), ["gog", "search"]);
    assert_eq!(search.calls(), ["GOG 1"]);
    assert_fields!(got, bytes: Some(7 * GB), how: Some(StoreHow::SteamMatch));
    fx.close().await;
}

#[tokio::test]
async fn refresh_records_an_empty_check_when_steam_has_no_game_by_that_title() {
    let (fx, id) = with_epic("fortnite", json!({}), None).await;
    let svc = fx.create(Setup::default());
    let got = refresh_storage(&svc, &id).await;
    assert_eq!(fx.lookups().search.calls(), ["Epic fortnite"]);
    assert_eq!(fx.lookups().exact.count(), 0);
    assert_eq!(fx.lookups().details.count(), 0);
    assert_storage(
        got,
        GameMetadataStorage {
            match_key: text("epic fortnite"),
            ..none()
        },
    );
    assert_eq!(fx.metadata_changes(), [[id]]);
    fx.close().await;
}

#[tokio::test]
async fn refresh_stores_the_match_key_with_a_steam_match_and_none_for_a_steam_game_of_its_own() {
    let fx = fixture().await;
    let [s, e] = fx.add([
        fx.steam_as(620, json!({}), Some("Portal 2")),
        fx.epic("hades", json!({}), Some("Hades™")),
    ]);
    fx.uninstall_all(SourceId::Steam);
    fx.uninstall_all(SourceId::Epic);
    let svc = fx.create(Setup {
        search: Some(gives(Some(1145360))),
        exact: Some(gives(Some(15 * GB))),
        ..Default::default()
    });
    assert_storage(
        refresh_storage(&svc, &e).await,
        GameMetadataStorage {
            bytes: Some(15 * GB),
            how: Some(StoreHow::SteamMatch),
            steam_app_id: Some(1145360),
            match_key: text("hades"),
            steam_rules: Some(STEAM_SIZE_RULES),
            ..none()
        },
    );
    assert_eq!(refresh_storage(&svc, &s).await.match_key, None);
    fx.close().await;
}

#[tokio::test]
async fn refresh_keys_the_match_by_the_title_override() {
    let (fx, id) = with_epic("hades", json!({}), Some("Hades (Epic)")).await;
    fx.set_title(&id, " Hades ");
    let svc = fx.create(Setup::default());
    assert_eq!(refresh_storage(&svc, &id).await.match_key, text("hades"));
    fx.close().await;
}

#[tokio::test]
async fn refresh_stores_a_partial_requirement_of_a_matched_app_with_its_match_key() {
    let (fx, id) = with_epic("fn", json!({}), Some("Some Game")).await;
    let svc = fx.create(Setup {
        search: Some(gives(Some(42))),
        exact: Some(throws("503")),
        details: Some(gives(details("Storage: 2 GB"))),
        ..Default::default()
    });
    assert_storage(
        refresh_storage(&svc, &id).await,
        GameMetadataStorage {
            bytes: Some(2 * GB),
            how: Some(StoreHow::Requirement),
            steam_app_id: Some(42),
            partial: Some(true),
            match_key: text("some game"),
            ..none()
        },
    );
    fx.close().await;
}

#[tokio::test]
async fn refresh_asks_again_at_once_when_the_title_changed_since_the_match() {
    let (fx, id) = with_epic("hades", json!({}), Some("Hades")).await;
    fx.set_storage(
        &id,
        GameMetadataStorage {
            how: Some(StoreHow::SteamMatch),
            steam_app_id: Some(1145360),
            match_key: text("hades"),
            ..steam_storage(15 * GB, DAY)
        },
    );
    let search: SearchSpy = gives(Some(1145350));
    let svc = fx.create(Setup {
        search: Some(search.clone()),
        exact: Some(gives(Some(20 * GB))),
        ..Default::default()
    });
    assert_eq!(refresh_storage(&svc, &id).await.bytes, Some(15 * GB));
    assert_eq!(search.count(), 0);

    fx.set_title(&id, "Hades II");
    let got = refresh_storage(&svc, &id).await;
    assert_eq!(search.calls(), ["Hades II"]);
    assert_fields!(got, bytes: Some(20 * GB), steam_app_id: Some(1145350),
        match_key: text("hades ii"));
    fx.close().await;
}

#[tokio::test]
async fn refresh_does_not_ask_again_for_a_title_that_changed_only_in_signs_or_case() {
    let (fx, id) = with_epic("hades", json!({}), Some("Hades")).await;
    fx.set_storage(
        &id,
        GameMetadataStorage {
            match_key: text("hades"),
            checked_at: ago(DAY),
            ..none()
        },
    );
    fx.set_title(&id, "HADES™");
    fx.create(Setup::default()).refresh(&id).await;
    fx.lookups().assert_quiet();
    fx.close().await;
}

#[tokio::test]
async fn refresh_never_matches_a_manual_game_to_steam_by_title_nor_to_a_steam_copy() {
    let fx = fixture().await;
    let [_, id] = fx.add([
        fx.steam_as(1145360, json!({}), Some("Hades")),
        manual(&fx.at(&["Hades"]), "Hades"),
    ]);
    fx.uninstall_all(SourceId::Steam);
    fx.uninstall_all(SourceId::Manual);
    let svc = fx.create(Setup {
        search: Some(gives(Some(1145360))),
        ..Default::default()
    });
    let got = refresh_storage(&svc, &id).await;
    fx.lookups().assert_quiet();
    // Nothing to ask: recorded as checked with no size, so later opens do not try again.
    assert_storage(got, none());
    fx.close().await;
}

#[tokio::test]
async fn refresh_makes_no_match_when_the_library_holds_two_steam_games_of_that_name() {
    let fx = fixture().await;
    let [_, _, id] = fx.add([
        fx.steam_as(17470, json!({}), Some("Dead Space")),
        fx.steam_as(1693980, json!({}), Some("Dead Space™")),
        fx.epic("ds", json!({}), Some("Dead Space")),
    ]);
    fx.uninstall_all(SourceId::Steam);
    fx.uninstall_all(SourceId::Epic);
    let svc = fx.create(Setup {
        search: Some(gives(Some(17470))),
        ..Default::default()
    });
    let got = svc.refresh(&id).await.expect("the game");
    fx.lookups().assert_quiet();
    assert_eq!(got.metadata.storage.and_then(|s| s.bytes), None);
    fx.close().await;
}

#[tokio::test]
async fn refresh_records_nothing_when_the_title_search_fails() {
    let (fx, id) = with_epic("fortnite", json!({}), None).await;
    let before = fx.game(&id);
    let svc = fx.create(Setup {
        search: Some(throws("offline")),
        ..Default::default()
    });
    assert_eq!(svc.refresh(&id).await.as_ref(), Some(&before));
    assert_eq!(fx.game(&id), before);
    assert!(fx.metadata_changes().is_empty());
    fx.close().await;
}

#[tokio::test]
async fn refresh_records_an_empty_check_for_a_rom_without_asking_any_store() {
    let fx = fixture().await;
    let [id] = fx.add([rom(&fx.at(&["roms", "gone.sfc"]), "Super Mario World")]);
    fx.uninstall_all(SourceId::Rom);
    let svc = fx.create(Setup::default());
    let got = refresh_storage(&svc, &id).await;
    fx.lookups().assert_quiet();
    assert_storage(got, none());
    fx.close().await;
}

#[tokio::test]
async fn refresh_shares_one_lookup_between_overlapping_refreshes_of_a_game() {
    let (fx, id) = with_steam(620).await;
    let gate = Arc::new(deferred::<Option<SteamAppDetails>>());
    let store: DetailsSpy = {
        let gate = gate.clone();
        spy_async(move |_| gate.promise())
    };
    let svc = fx.create(Setup {
        details: Some(store.clone()),
        ..Default::default()
    });
    let a = svc.refresh(&id);
    let b = svc.refresh(&id);
    assert!(b.ptr_eq(&a));
    wait_for("the store lookup", || store.count() == 1).await;
    gate.resolve(details("Storage: 3 GB"));
    let got = a.clone().await.expect("the game");
    assert_eq!(got.metadata.storage.and_then(|s| s.bytes), Some(3 * GB));
    assert_eq!(store.count(), 1);
    // Done: the next refresh starts its own (and finds the fresh check).
    let c = svc.refresh(&id);
    assert!(!c.ptr_eq(&a));
    c.await;
    assert_eq!(store.count(), 1);
    fx.close().await;
}

#[tokio::test]
async fn refresh_returns_none_when_the_game_is_removed_while_its_store_size_is_looked_up() {
    let (fx, id) = with_epic("gone", json!({}), None).await;
    let gate = Arc::new(deferred::<Option<i64>>());
    let search: SearchSpy = {
        let gate = gate.clone();
        spy_async(move |_| gate.promise())
    };
    let svc = fx.create(Setup {
        search: Some(search.clone()),
        ..Default::default()
    });
    let run = svc.refresh(&id);
    wait_for("the search", || search.count() > 0).await;
    let _ = fx.library.remove_game(&id);
    gate.resolve(None);
    assert_eq!(run.await, None);
    assert_eq!(fx.try_game(&id), None);
    fx.close().await;
}

// ---------------------------------------------------------------------------
// refresh: the release year guards a Steam match
// ---------------------------------------------------------------------------

fn released(date: &str) -> Option<SteamAppDetails> {
    details_with(json!({ "release_date": { "date": date } }))
}

#[tokio::test]
async fn release_year_rejects_a_steam_game_of_the_same_name_from_another_year() {
    let (fx, id) = with_epic("deadspace", json!({}), Some("Dead Space")).await;
    fx.set_release_date(&id, "2008-10-14");
    let exact: ExactSpy = gives(Some(50 * GB));
    let svc = fx.create(Setup {
        search: Some(gives(Some(1693980))),
        details: Some(gives(released("Jan 27, 2023"))),
        exact: Some(exact.clone()),
        ..Default::default()
    });
    let got = svc.refresh(&id).await.expect("the game");
    assert_eq!(exact.count(), 0);
    assert_eq!(got.metadata.storage.and_then(|s| s.bytes), None);
    fx.close().await;
}

#[tokio::test]
async fn release_year_accepts_a_match_within_a_year_or_when_the_game_has_no_year() {
    let fx = fixture().await;
    let [same, unknown] = fx.add([
        fx.epic("hades", json!({}), Some("Hades")),
        fx.epic("hades2", json!({}), Some("Hades Unknown Year")),
    ]);
    fx.uninstall_all(SourceId::Epic);
    fx.set_release_date(&same, "2021");
    let svc = fx.create(Setup {
        search: Some(gives(Some(1145360))),
        details: Some(gives(released("Sep 17, 2020"))),
        exact: Some(gives(Some(14 * GB))),
        ..Default::default()
    });
    for id in [&same, &unknown] {
        assert_fields!(refresh_storage(&svc, id).await, how: Some(StoreHow::SteamMatch));
    }
    fx.close().await;
}

// ---------------------------------------------------------------------------
// fill_store_sizes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fill_store_sizes_looks_up_only_games_without_a_size_or_with_a_stale_empty_check() {
    let fx = fixture().await;
    let [not_installed, fresh, stale_partial, fresh_partial, stale, renamed, found_long_ago] = fx
        .add([
            fx.steam(1),
            fx.steam(2),
            fx.steam(3),
            fx.steam(4),
            fx.steam(5),
            fx.epic("renamed", json!({}), Some("Renamed Game")),
            fx.steam(6),
        ]);
    fx.uninstall_all(SourceId::Steam);
    fx.uninstall_all(SourceId::Epic);
    let [measured, unmeasurable_id, rom_id, manual_id] = fx.add([
        fx.steam_sized(10, 5 * GB),
        fx.steam_sized(11, 0),
        rom(&fx.at(&["roms", "gone.sfc"]), "Gone"),
        manual(&fx.at(&["Manual"]), "Manual Game"),
    ]);
    fx.uninstall_all(SourceId::Rom);
    fx.uninstall_all(SourceId::Manual);
    fx.set_sizes(vec![
        (
            &measured,
            size(5 * GB, &fx.at(&["steam", "10"]), How::Store, 0),
        ),
        (&unmeasurable_id, unmeasurable(&fx.at(&["steam", "11"]), 0)),
    ]);
    let empty = |age: i64, partial: bool| GameMetadataStorage {
        partial: partial.then_some(true),
        checked_at: ago(age),
        ..none()
    };
    let requirement = |age: i64| GameMetadataStorage {
        bytes: Some(GB),
        how: Some(StoreHow::Requirement),
        ..empty(age, false)
    };
    fx.set_storage(&fresh, requirement(29 * DAY));
    // A size once found is kept, whatever its age.
    fx.set_storage(&found_long_ago, requirement(400 * DAY));
    fx.set_storage(&stale_partial, empty(25 * HOUR, true));
    fx.set_storage(&fresh_partial, empty(23 * HOUR, true));
    fx.set_storage(&stale, empty(31 * DAY, false));
    // Matched under another title than the game has now: asked again at once.
    fx.set_storage(
        &renamed,
        GameMetadataStorage {
            match_key: text("something else"),
            ..requirement(DAY)
        },
    );

    let exact: ExactSpy = spy(|app_id| Ok(Some(app_id * GB)));
    let search: SearchSpy = gives(None);
    fx.create(Setup {
        exact: Some(exact.clone()),
        search: Some(search.clone()),
        ..Default::default()
    })
    .fill_store_sizes()
    .await;

    let mut asked = exact.calls();
    asked.sort_unstable();
    assert_eq!(asked, [1, 3, 5, 11]);
    assert_eq!(search.calls(), ["Renamed Game"]);
    assert_fields!(fx.storage(&not_installed), bytes: Some(GB), how: Some(StoreHow::Steam));
    assert_fields!(fx.storage(&stale_partial), bytes: Some(3 * GB), how: Some(StoreHow::Steam),
        partial: None);
    assert_fields!(fx.storage(&stale), bytes: Some(5 * GB), how: Some(StoreHow::Steam));
    assert_fields!(fx.storage(&unmeasurable_id), bytes: Some(11 * GB),
        how: Some(StoreHow::Steam));
    // Left alone.
    assert_fields!(fx.storage(&fresh), bytes: Some(GB), how: Some(StoreHow::Requirement));
    assert_fields!(fx.storage(&found_long_ago), bytes: Some(GB),
        how: Some(StoreHow::Requirement));
    assert_fields!(fx.storage(&fresh_partial), partial: Some(true), bytes: None);
    assert_eq!(fx.try_storage(&measured), None);
    assert_eq!(fx.try_storage(&rom_id), None);
    assert_eq!(fx.try_storage(&manual_id), None);
    // The renamed game was checked again, under its own title now.
    assert_ne!(fx.storage(&renamed).match_key, text("something else"));
    assert!(recent(&fx.storage(&renamed).checked_at));
    fx.close().await;
}

#[tokio::test]
async fn fill_store_sizes_does_nothing_on_a_second_pass_once_every_game_has_a_fresh_size() {
    let fx = fixture().await;
    fx.add([fx.steam(1), fx.steam(2)]);
    fx.uninstall_all(SourceId::Steam);
    let exact: ExactSpy = gives(Some(GB));
    let svc = fx.create(Setup {
        exact: Some(exact.clone()),
        ..Default::default()
    });
    svc.fill_store_sizes().await;
    assert_eq!(exact.count(), 2);
    svc.fill_store_sizes().await;
    assert_eq!(exact.count(), 2);
    fx.close().await;
}

#[tokio::test]
async fn fill_store_sizes_keeps_going_after_a_game_whose_lookups_all_fail() {
    let fx = fixture().await;
    let [a, b] = fx.add([fx.steam(1), fx.steam(2)]);
    fx.uninstall_all(SourceId::Steam);
    let svc = fx.create(Setup {
        exact: Some(spy(|app_id| {
            anyhow::ensure!(app_id != 1, "503");
            Ok(Some(2 * GB))
        })),
        details: Some(spy(|app_id| {
            anyhow::ensure!(app_id != 1, "503");
            Ok(None)
        })),
        ..Default::default()
    });
    svc.fill_store_sizes().await;
    assert_eq!(fx.try_storage(&a), None);
    assert_eq!(fx.storage(&b).bytes, Some(2 * GB));
    fx.close().await;
}

#[tokio::test]
async fn fill_store_sizes_shares_one_run_and_a_call_during_a_run_runs_it_again() {
    let (fx, first) = with_steam(1).await;
    let gate = Arc::new(deferred::<Option<i64>>());
    let exact: ExactSpy = {
        let gate = gate.clone();
        spy_async(move |app_id| {
            if app_id == 1 {
                gate.promise()
            } else {
                std::future::ready(Ok(Some(app_id * GB))).boxed()
            }
        })
    };
    let svc = fx.create(Setup {
        exact: Some(exact.clone()),
        ..Default::default()
    });
    let a = svc.fill_store_sizes();
    let b = svc.fill_store_sizes();
    assert!(b.ptr_eq(&a));
    wait_for("the first lookup", || exact.calls().contains(&1)).await;
    // A game imported while the pass runs is not in that pass's list: the rerun picks it up.
    let [second] = fx.add([fx.steam(2)]);
    fx.uninstall_all(SourceId::Steam);
    let c = svc.fill_store_sizes();
    assert!(c.ptr_eq(&a));
    gate.resolve(Some(GB));
    a.clone().await;
    assert_eq!(fx.storage(&first).bytes, Some(GB));
    assert_eq!(fx.storage(&second).bytes, Some(2 * GB));
    assert_eq!(exact.count(), 2);
    // Done: a later call starts a new run, which finds nothing left to do.
    let d = svc.fill_store_sizes();
    assert!(!d.ptr_eq(&a));
    d.await;
    assert_eq!(exact.count(), 2);
    fx.close().await;
}

#[tokio::test]
async fn fill_store_sizes_stops_after_dispose() {
    let fx = fixture().await;
    let ids: [String; 6] = fx.add(std::array::from_fn(|i| fx.steam(i as i64 + 1)));
    fx.uninstall_all(SourceId::Steam);
    let gate = Arc::new(deferred::<Option<i64>>());
    let exact: ExactSpy = {
        let gate = gate.clone();
        spy_async(move |_| gate.promise())
    };
    let svc = fx.create(Setup {
        exact: Some(exact.clone()),
        ..Default::default()
    });
    let run = svc.fill_store_sizes();
    // Four lookups at a time.
    wait_for("four lookups", || exact.count() == 4).await;
    let disposing = svc.dispose();
    gate.resolve(Some(GB));
    run.await;
    disposing.await;
    // The lookups in flight finish, no new one starts.
    assert_eq!(exact.count(), 4);
    assert_eq!(fx.try_storage(&ids[4]), None);
    assert_eq!(fx.try_storage(&ids[5]), None);
    svc.fill_store_sizes().await;
    assert_eq!(exact.count(), 4);
    fx.close().await;
}

/// Not in the TS tests: a size in the log reads like `toFixed(2)`, a tie going up.
#[test]
fn describe_size_rounds_as_to_fixed_does() {
    assert_eq!(describe_size(None), "no size");
    assert_eq!(describe_size(Some(0)), "0.00 GB");
    assert_eq!(describe_size(Some(GB / 8)), "0.13 GB");
    assert_eq!(describe_size(Some(GB * 3 / 8)), "0.38 GB");
    assert_eq!(describe_size(Some(12 * GB)), "12.00 GB");
}

// ---------------------------------------------------------------------------
// the local size cache
// ---------------------------------------------------------------------------

#[tokio::test]
async fn size_cache_asks_steamcmd_once_for_two_games_with_the_same_app_id_and_saves_the_answer() {
    let fx = fixture().await;
    let [own, carried] = fx.add([
        fx.steam(620),
        fx.epic("portal2", json!({ "steamAppId": 620 }), None),
    ]);
    fx.uninstall_all(SourceId::Steam);
    fx.uninstall_all(SourceId::Epic);
    let cache_file = PathBuf::from(fx.at(&["install-sizes.json"]));
    let exact: ExactSpy = gives(Some(11 * GB));
    let svc = fx.create(Setup {
        exact: Some(exact.clone()),
        cache_file: Some(cache_file.clone()),
        ..Default::default()
    });
    for id in [&own, &carried] {
        assert_fields!(refresh_storage(&svc, id).await, bytes: Some(11 * GB),
            how: Some(StoreHow::Steam));
    }
    assert_eq!(exact.count(), 1);
    svc.dispose().await;
    let saved: Value =
        serde_json::from_slice(&std::fs::read(&cache_file).expect("the cache file")).expect("json");
    assert_eq!(
        saved[format!("steam:v{STEAM_SIZE_RULES}:620")]["value"].as_f64(),
        Some((11 * GB) as f64)
    );

    // The next start reads the answer back for a third copy without asking again.
    let [third] = fx.add([fx.epic("portal2-again", json!({ "steamAppId": 620 }), None)]);
    fx.uninstall_all(SourceId::Epic);
    let again: ExactSpy = gives(Some(1));
    let next = fx.create(Setup {
        exact: Some(again.clone()),
        cache_file: Some(cache_file),
        ..Default::default()
    });
    let got = refresh_storage(&next, &third).await;
    next.dispose().await;
    assert_eq!(again.count(), 0);
    assert_fields!(got, bytes: Some(11 * GB), how: Some(StoreHow::Steam));
    fx.close().await;
}

#[tokio::test]
async fn fill_store_sizes_gives_up_after_five_games_in_a_row_and_tries_again_later() {
    let fx = fixture().await;
    let ids: [String; 7] = fx.add(std::array::from_fn(|i| fx.steam(i as i64 + 1)));
    fx.uninstall_all(SourceId::Steam);
    let exact: ExactSpy = throws("offline");
    let store: DetailsSpy = throws("offline");
    let svc = fx.create(Setup {
        exact: Some(exact.clone()),
        details: Some(store.clone()),
        ..Default::default()
    });
    svc.fill_store_sizes().await;
    // The fast lane asks steamcmd once per game and hands each to the store lane, which gives up after five
    // failures in a row; nothing is recorded.
    assert_eq!(exact.count(), 7);
    assert_eq!(store.count(), 5);
    for id in &ids {
        assert_eq!(fx.try_storage(id), None);
    }
    // A call made meanwhile (an import) runs once, it does not loop over the same failures.
    svc.fill_store_sizes().await;
    assert_eq!(exact.count(), 14);
    assert_eq!(store.count(), 10);
    fx.close().await;
}

// ---------------------------------------------------------------------------
// scan_all: the start-up scan of a run
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scan_all_does_not_ask_the_stores_again_for_a_game_that_already_has_a_size() {
    let fx = fixture().await;
    let [known, unknown] = fx.add([fx.steam(1), fx.steam(2)]);
    fx.uninstall_all(SourceId::Steam);
    fx.set_storage(&known, steam_storage(GB, 400 * DAY));
    let exact: ExactSpy = gives(Some(2 * GB));
    let svc = fx.create(Setup {
        exact: Some(exact.clone()),
        ..Default::default()
    });
    svc.scan_all().await;
    assert_eq!(exact.calls(), [2]);
    assert_eq!(fx.storage(&known).bytes, Some(GB));
    assert_eq!(fx.storage(&unknown).bytes, Some(2 * GB));
    // Nothing is left to ask: a later fill and a panel open ask nothing more.
    svc.fill_store_sizes().await;
    svc.refresh(&known).await;
    svc.refresh(&unknown).await;
    assert_eq!(exact.count(), 1);
    fx.close().await;
}

#[tokio::test]
async fn scan_all_does_not_walk_a_folder_with_a_found_size_again() {
    let fx = fixture().await;
    let [id] = fx.add([fx.gog("1", "g1")]);
    let folder: FolderSpy = gives(Some(3 * GB));
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    });
    svc.measure(None).await;
    assert_eq!(folder.count(), 1);
    svc.scan_all().await;
    svc.measure(None).await;
    assert_eq!(folder.count(), 1);
    assert_eq!(fx.bytes(&id), 3 * GB);
    fx.close().await;
}

#[tokio::test]
async fn scan_all_does_not_walk_a_folder_measured_long_ago_in_an_earlier_run() {
    let fx = fixture().await;
    let [id] = fx.add([fx.gog("1", "g1")]);
    fx.set_sizes(vec![(
        &id,
        size(3 * GB, &fx.at(&["g1"]), How::Folder, 90 * DAY),
    )]);
    let folder: FolderSpy = gives(Some(4 * GB));
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    });
    svc.scan_all().await;
    svc.measure(None).await;
    assert_eq!(folder.count(), 0);
    assert_eq!(fx.bytes(&id), 3 * GB);
    fx.close().await;
}

#[tokio::test]
async fn scan_all_measures_only_the_games_added_or_moved_since_their_sizes_were_found() {
    let fx = fixture().await;
    let [kept, moved] = fx.add([fx.gog("1", "g1"), fx.gog("2", "g2")]);
    fx.set_sizes(vec![
        (&kept, size(GB, &fx.at(&["g1"]), How::Folder, 20 * DAY)),
        (&moved, size(GB, &fx.at(&["g2-old"]), How::Folder, 20 * DAY)),
    ]);
    let [added] = fx.add([fx.gog("3", "g3")]);
    let folder: FolderSpy = gives(Some(2 * GB));
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    });
    svc.scan_all().await;
    wait_for("the added game's size", || {
        fx.try_size(&added).is_some_and(|s| s.bytes == 2 * GB)
    })
    .await;
    svc.measure(None).await;
    let mut walked = folder.calls();
    walked.sort();
    assert_eq!(walked, [fx.at(&["g2"]), fx.at(&["g3"])]);
    assert_eq!(fx.bytes(&kept), GB);
    assert_fields!(fx.size(&moved), bytes: 2 * GB, path: Some(fx.at(&["g2"])));
    fx.close().await;
}

#[tokio::test]
async fn scan_all_runs_once_per_session() {
    let fx = fixture().await;
    fx.add([fx.gog("1", "g1"), fx.steam(5)]);
    fx.uninstall_all(SourceId::Steam);
    let folder: FolderSpy = gives(Some(GB));
    let exact: ExactSpy = gives(Some(GB));
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        exact: Some(exact.clone()),
        ..Default::default()
    });
    svc.scan_all().await;
    wait_for("the walk", || folder.count() == 1).await;
    // A game added since: the second scan_all leaves it to the normal passes.
    let [late, late_uninstalled] = fx.add([fx.gog("2", "g2"), fx.steam(6)]);
    fx.uninstall_all(SourceId::Steam);
    svc.scan_all().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(folder.count(), 1);
    assert_eq!(exact.count(), 1);
    assert_eq!(fx.try_size(&late), None);
    assert_eq!(fx.try_storage(&late_uninstalled), None);
    fx.close().await;
}

/// The report of a pass at `done` of `total`, with nothing else to say.
fn at_progress(done: i64, total: i64) -> InstallSizeProgressPayload {
    InstallSizeProgressPayload {
        remaining: total - done,
        done,
        total,
        ..Default::default()
    }
}

#[tokio::test]
async fn scan_all_reports_how_many_games_are_left_to_look_up_ending_at_0() {
    let fx = fixture().await;
    fx.add([fx.steam(1), fx.steam(2), fx.steam(3)]);
    fx.uninstall_all(SourceId::Steam);
    let svc = fx.create(Setup {
        exact: Some(gives(Some(GB))),
        events: true,
        ..Default::default()
    });
    svc.scan_all().await;
    // The lookups start at 0 of 3, count up, and the scan ends idle (total 0).
    let seen = fx.progress();
    assert!(seen.contains(&at_progress(0, 3)));
    assert_fields!(seen.last().expect("a report"), total: 0, remaining: 0);
    for p in &seen {
        assert_eq!(p.remaining, p.total - p.done);
    }
    fx.close().await;
}

// ---------------------------------------------------------------------------
// the start-up scan, in order and quietly
// ---------------------------------------------------------------------------

#[tokio::test]
async fn start_up_scan_looks_up_games_without_any_size_first() {
    let fx = fixture().await;
    let [known, unknown] = fx.add([
        fx.epic("k", json!({ "steamAppId": 1 }), Some("Known")),
        fx.steam(2),
    ]);
    fx.uninstall_all(SourceId::Steam);
    fx.uninstall_all(SourceId::Epic);
    // Matched under another title: looked up again, after the games without any size.
    fx.set_storage(
        &known,
        GameMetadataStorage {
            bytes: Some(GB),
            how: Some(StoreHow::Steam),
            match_key: text("something else"),
            checked_at: ago(0),
            ..none()
        },
    );
    let exact: ExactSpy = gives(Some(GB));
    fx.create(Setup {
        exact: Some(exact.clone()),
        ..Default::default()
    })
    .scan_all()
    .await;
    assert_eq!(exact.calls()[0], 2);
    assert_eq!(fx.storage(&unknown).bytes, Some(GB));
    fx.close().await;
}

#[tokio::test]
async fn start_up_scan_leaves_a_found_size_alone() {
    let (fx, id) = with_steam(1).await;
    fx.set_storage(&id, steam_storage(GB, 0));
    fx.metadata_changes.lock().clear();
    let exact: ExactSpy = gives(Some(GB));
    fx.create(Setup {
        exact: Some(exact.clone()),
        ..Default::default()
    })
    .scan_all()
    .await;
    assert_eq!(exact.count(), 0);
    assert!(!fx.metadata_changes().concat().contains(&id));
    fx.close().await;
}

#[tokio::test]
async fn start_up_scan_re_checks_an_old_empty_check_without_telling_the_renderer() {
    let (fx, id) = with_steam(1).await;
    fx.set_storage(
        &id,
        GameMetadataStorage {
            checked_at: ago(31 * DAY),
            ..none()
        },
    );
    fx.metadata_changes.lock().clear();
    let exact: ExactSpy = gives(None);
    fx.create(Setup {
        exact: Some(exact.clone()),
        ..Default::default()
    })
    .scan_all()
    .await;
    assert_eq!(exact.count(), 1);
    assert!(recent(&fx.storage(&id).checked_at));
    assert!(!fx.metadata_changes().concat().contains(&id));
    fx.close().await;
}

#[tokio::test]
async fn start_up_scan_does_not_let_games_matched_by_title_hold_up_the_steam_and_gog_lookups() {
    let fx = fixture().await;
    let ids = fx.add([
        fx.epic("a", json!({}), Some("Title A")),
        fx.epic("b", json!({}), Some("Title B")),
        fx.epic("c", json!({}), Some("Title C")),
        fx.epic("d", json!({}), Some("Title D")),
        fx.steam(9),
    ]);
    fx.uninstall_all(SourceId::Epic);
    fx.uninstall_all(SourceId::Steam);
    let searching = Arc::new(deferred::<Option<i64>>());
    let search: SearchSpy = {
        let searching = searching.clone();
        spy_async(move |_| searching.promise())
    };
    let svc = fx.create(Setup {
        search: Some(search.clone()),
        exact: Some(gives(Some(GB))),
        ..Default::default()
    });
    let run = svc.scan_all();
    // The Steam game is answered while the first title search is still waiting.
    wait_for("the Steam game's size", || {
        fx.try_storage(&ids[4]).and_then(|s| s.bytes) == Some(GB)
    })
    .await;
    assert_eq!(search.count(), 1);
    searching.resolve(None);
    run.await;
    fx.close().await;
}

#[tokio::test]
async fn start_up_scan_does_not_walk_an_unmeasurable_folder_again_at_every_start() {
    let fx = fixture().await;
    let [id] = fx.add([fx.gog("1", "g1")]);
    let folder: FolderSpy = gives(None);
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    });
    svc.measure(None).await;
    assert_eq!(fx.size(&id).unmeasurable, Some(true));
    svc.scan_all().await;
    svc.measure(None).await;
    assert_eq!(folder.count(), 1);
    fx.close().await;
}

// ---------------------------------------------------------------------------
// install-size:progress
// ---------------------------------------------------------------------------

#[tokio::test]
async fn progress_counts_the_installed_games_being_measured() {
    let fx = fixture().await;
    fx.add([fx.gog("1", "g1"), fx.gog("2", "g2")]);
    fx.create(Setup {
        folder: Some(gives(Some(GB))),
        events: true,
        ..Default::default()
    })
    .measure(None)
    .await;
    let seen = fx.progress();
    assert_fields!(&seen[0], done: 0, total: 2);
    assert_fields!(seen.last().expect("a report"), done: 0, total: 0);
    fx.close().await;
}

#[tokio::test]
async fn progress_counts_only_the_installed_games_without_a_current_size() {
    let fx = fixture().await;
    let [known, _] = fx.add([fx.gog("1", "g1"), fx.gog("2", "g2")]);
    fx.add([fx.steam_sized(3, 30)]);
    fx.set_sizes(vec![(
        &known,
        size(GB, &fx.at(&["g1"]), How::Folder, 30 * DAY),
    )]);
    fx.create(Setup {
        folder: Some(gives(Some(GB))),
        events: true,
        ..Default::default()
    })
    .measure(None)
    .await;
    // g2 and the new Steam record; g1 is known.
    let seen = fx.progress();
    assert_fields!(&seen[0], done: 0, total: 2);
    assert_eq!(seen.iter().map(|p| p.total).max(), Some(2));
    fx.close().await;
}

#[tokio::test]
async fn progress_shows_no_bar_when_every_installed_game_already_has_a_current_size() {
    let fx = fixture().await;
    fx.add([fx.gog("1", "g1"), fx.steam_sized(3, 30)]);
    let folder: FolderSpy = gives(Some(GB));
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        events: true,
        ..Default::default()
    });
    svc.measure(None).await;
    fx.progress.lock().clear();
    svc.measure(None).await;
    svc.measure(None).await;
    assert_eq!(folder.count(), 1);
    // At most the idle report at the end of a pass: nothing to count, no game named.
    for p in fx.progress() {
        assert_eq!(p, at_progress(0, 0));
    }
    fx.close().await;
}

#[tokio::test]
async fn progress_names_the_game_whose_folder_is_being_walked_and_no_longer_once_it_is_done() {
    let fx = fixture().await;
    fx.add([fx.gog("1", "g1")]);
    let gate = Arc::new(deferred::<Option<i64>>());
    let folder = gated_folder(&gate, "g1", 0);
    let run = fx
        .create(Setup {
            folder: Some(folder.clone()),
            events: true,
            ..Default::default()
        })
        .measure(None);
    wait_for("the walk", || folder.count() == 1).await;
    assert_fields!(fx.progress().last().expect("a report"), done: 0, total: 1,
        current: text("GOG 1"));
    gate.resolve(Some(GB));
    run.await;
    assert_eq!(fx.progress().last(), Some(&at_progress(0, 0)));
    fx.close().await;
}

#[tokio::test]
async fn progress_does_not_name_a_game_walked_by_refresh_on_the_later_lookup_bar() {
    let fx = fixture().await;
    let [installed] = fx.add([fx.gog("1", "g1")]);
    fx.add([fx.steam(5)]);
    fx.uninstall_all(SourceId::Steam);
    let svc = fx.create(Setup {
        folder: Some(gives(Some(GB))),
        exact: Some(gives(Some(GB))),
        events: true,
        ..Default::default()
    });
    svc.refresh(&installed).await;
    svc.fill_store_sizes().await;
    let seen = fx.progress();
    assert!(seen.iter().any(|p| p.total > 0));
    for p in &seen {
        assert_eq!(p.current, None);
    }
    fx.close().await;
}

#[tokio::test]
async fn progress_says_it_is_paused_with_the_games_left_when_the_stores_stop_answering() {
    let fx = fixture().await;
    let _: [String; 6] = fx.add(std::array::from_fn(|i| fx.steam(i as i64 + 1)));
    fx.uninstall_all(SourceId::Steam);
    fx.create(Setup {
        exact: Some(throws("offline")),
        details: Some(throws("offline")),
        events: true,
        ..Default::default()
    })
    .fill_store_sizes()
    .await;
    assert_fields!(fx.progress().last().expect("a report"), paused: Some(true), total: 6);
    fx.close().await;
}

// ---------------------------------------------------------------------------
// the fast lane, reinstalls and shared walks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fast_lane_hands_a_game_without_a_steamcmd_size_to_the_store_lane_and_carries_on() {
    let fx = fixture().await;
    let [old, other] = fx.add([fx.steam(10), fx.steam(620)]);
    fx.uninstall_all(SourceId::Steam);
    let store = Arc::new(deferred::<Option<SteamAppDetails>>());
    let store_details: DetailsSpy = {
        let store = store.clone();
        spy_async(move |_| store.promise())
    };
    let exact: ExactSpy = spy(|app_id| Ok((app_id == 620).then_some(12 * GB)));
    let svc = fx.create(Setup {
        details: Some(store_details),
        exact: Some(exact.clone()),
        ..Default::default()
    });
    let run = svc.fill_store_sizes();
    // The second game is answered while the first waits on the store.
    wait_for("the other game's size", || {
        fx.try_storage(&other).and_then(|s| s.bytes) == Some(12 * GB)
    })
    .await;
    assert_eq!(fx.try_storage(&old), None);
    store.resolve(None);
    run.await;
    // steamcmd was asked once for the handed-over game, not again by the store lane.
    assert_eq!(exact.calls().iter().filter(|id| **id == 10).count(), 1);
    assert!(recent(&fx.storage(&old).checked_at));
    fx.close().await;
}

#[tokio::test]
async fn measure_measures_a_game_reinstalled_into_the_same_folder_again() {
    let fx = fixture().await;
    let [id] = fx.add([fx.gog("1", "g1")]);
    let folder: FolderSpy = gives(Some(2 * GB));
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    });
    svc.measure(None).await;
    assert_eq!(fx.bytes(&id), 2 * GB);
    // Uninstalled (a scan no longer reports it), then reinstalled bigger into the same folder.
    fx.merge(SourceId::Gog, Vec::new(), true);
    assert_eq!(fx.try_size(&id), None);
    folder.set(|_| Ok(Some(5 * GB)));
    fx.merge(SourceId::Gog, vec![fx.gog("1", "g1")], true);
    svc.measure(None).await;
    assert_eq!(folder.count(), 2);
    assert_eq!(fx.bytes(&id), 5 * GB);
    fx.close().await;
}

#[tokio::test]
async fn a_folder_is_walked_once_when_the_pass_and_a_panel_open_ask_for_it_together() {
    let fx = fixture().await;
    let [id] = fx.add([fx.gog("1", "g1")]);
    let walk = Arc::new(deferred::<Option<i64>>());
    let folder = gated_folder(&walk, "g1", 0);
    let svc = fx.create(Setup {
        folder: Some(folder.clone()),
        ..Default::default()
    });
    let pass = svc.measure(None);
    wait_for("the walk", || folder.count() == 1).await;
    let opened = svc.refresh(&id);
    walk.resolve(Some(3 * GB));
    futures::future::join(pass, opened).await;
    assert_eq!(folder.count(), 1);
    assert_eq!(fx.bytes(&id), 3 * GB);
    fx.close().await;
}

// ---------------------------------------------------------------------------
// Epic's own build manifests (signed in to Epic)
// ---------------------------------------------------------------------------

fn epic_ids(n: usize) -> Value {
    json!({
        "epicAppName": format!("App{n}"),
        "epicNamespace": format!("ns{n}"),
        "epicCatalogItemId": format!("cat{n}")
    })
}

/// "Fennel Quest" on Epic, not installed; with `steam_copy`, as Steam's app 77 too.
async fn fennel(steam_copy: bool) -> (Fixture, String) {
    let fx = fixture().await;
    if steam_copy {
        fx.add([fx.steam_as(77, json!({}), Some("Fennel Quest"))]);
        fx.uninstall_all(SourceId::Steam);
    }
    let [id] = fx.add([fx.epic("App1", epic_ids(1), Some("Fennel Quest"))]);
    fx.uninstall_all(SourceId::Epic);
    (fx, id)
}

/// A service with these Epic and Steam lookups, signed in to Epic with 'token-1'.
fn signed_in(fx: &Fixture, epic: &EpicSpy, exact: Option<&ExactSpy>) -> Arc<InstallSizeService> {
    let svc = fx.create(Setup {
        epic: Some(epic.clone()),
        exact: exact.cloned(),
        ..Default::default()
    });
    svc.use_epic_account(token(Some("token-1")));
    svc
}

#[tokio::test]
async fn epic_sizes_a_signed_in_game_from_its_manifest_before_any_steam_match() {
    let (fx, id) = fennel(false).await;
    let epic: EpicSpy = gives(build(12 * GB, 0));
    signed_in(&fx, &epic, None).fill_store_sizes().await;
    assert_eq!(
        epic.calls(),
        [(
            "token-1".to_string(),
            EpicGameRef {
                app_name: "App1".to_string(),
                namespace: "ns1".to_string(),
                catalog_item_id: "cat1".to_string(),
            }
        )]
    );
    assert_eq!(fx.lookups().search.count(), 0);
    assert_fields!(fx.storage(&id), bytes: Some(12 * GB), how: Some(StoreHow::Epic),
        epic_checked: Some(true));
    fx.close().await;
}

#[tokio::test]
async fn epic_falls_back_to_the_steam_match_when_signed_out() {
    let (fx, id) = fennel(true).await;
    let epic: EpicSpy = gives(build(12 * GB, 0));
    let svc = fx.create(Setup {
        epic: Some(epic.clone()),
        exact: Some(gives(Some(9 * GB))),
        ..Default::default()
    });
    svc.use_epic_account(token(None));
    let got = refresh_storage(&svc, &id).await;
    assert_eq!(epic.count(), 0);
    assert_fields!(got, bytes: Some(9 * GB), how: Some(StoreHow::SteamMatch), epic_checked: None);
    fx.close().await;
}

#[tokio::test]
async fn epic_replaces_an_earlier_steam_match_once_signed_in_and_is_asked_only_once() {
    let (fx, id) = fennel(true).await;
    let exact: ExactSpy = gives(Some(9 * GB));
    let first = fx.create(Setup {
        exact: Some(exact.clone()),
        ..Default::default()
    });
    first.fill_store_sizes().await;
    assert_eq!(fx.storage(&id).how, Some(StoreHow::SteamMatch));
    first.dispose().await;

    let epic: EpicSpy = gives(build(12 * GB, 0));
    let svc = signed_in(&fx, &epic, Some(&exact));
    svc.fill_store_sizes().await;
    assert_fields!(fx.storage(&id), bytes: Some(12 * GB), how: Some(StoreHow::Epic));
    svc.fill_store_sizes().await;
    assert_eq!(epic.count(), 1);
    fx.close().await;
}

#[tokio::test]
async fn epic_without_a_windows_build_keeps_the_steam_match_and_is_not_asked_again() {
    let (fx, id) = fennel(true).await;
    let epic: EpicSpy = gives(None);
    let svc = signed_in(&fx, &epic, Some(&gives(Some(9 * GB))));
    svc.fill_store_sizes().await;
    assert_fields!(fx.storage(&id), bytes: Some(9 * GB), how: Some(StoreHow::SteamMatch),
        epic_checked: Some(true));
    svc.fill_store_sizes().await;
    assert_eq!(epic.count(), 1);
    fx.close().await;
}

#[tokio::test]
async fn epic_out_of_reach_carries_on_with_steam_and_is_asked_again_later() {
    let (fx, id) = fennel(true).await;
    let epic: EpicSpy = throws("HTTP 503");
    let svc = signed_in(&fx, &epic, Some(&gives(Some(9 * GB))));
    let got = refresh_storage(&svc, &id).await;
    assert_fields!(got, bytes: Some(9 * GB), how: Some(StoreHow::SteamMatch), epic_checked: None);
    // Not asked again within the hour...
    svc.refresh(&id).await;
    assert_eq!(epic.count(), 1);
    // ...but after it, and Epic's figure then replaces the Steam match.
    epic.set(|_| Ok(build(12 * GB, 0)));
    fx.clock_ahead.store(2 * HOUR, Ordering::SeqCst);
    let again = refresh_storage(&svc, &id).await;
    assert_eq!(epic.count(), 2);
    assert_fields!(again, bytes: Some(12 * GB), how: Some(StoreHow::Epic));
    fx.close().await;
}

#[tokio::test]
async fn epic_needs_all_three_ids() {
    let (fx, id) = with_epic(
        "Fennel",
        json!({ "epicAppName": "Fennel" }),
        Some("Fennel Quest"),
    )
    .await;
    let epic: EpicSpy = gives(build(12 * GB, 0));
    signed_in(&fx, &epic, None).refresh(&id).await;
    assert_eq!(epic.count(), 0);
    fx.close().await;
}

// ---------------------------------------------------------------------------
// Epic manifest sizes when Epic misbehaves
// ---------------------------------------------------------------------------

/// `n` games owned on both Steam and Epic ("Fennel 1", ...), and Steam games of their own (`lone`), none installed.
async fn fennels(n: usize, lone: usize) -> Fixture {
    let fx = fixture().await;
    for i in 1..=n {
        let title = format!("Fennel {i}");
        fx.add([
            fx.steam_as(100 + i as i64, json!({}), Some(&title)),
            fx.epic(&format!("App{i}"), epic_ids(i), Some(&title)),
        ]);
    }
    for i in 1..=lone {
        fx.add([fx.steam_as(500 + i as i64, json!({}), Some(&format!("Lone {i}")))]);
    }
    fx.uninstall_all(SourceId::Steam);
    fx.uninstall_all(SourceId::Epic);
    fx
}

fn assert_all_sized(fx: &Fixture, bytes: i64) {
    for game in fx.library.games() {
        let got = game.metadata.storage.and_then(|s| s.bytes);
        assert_eq!(got, Some(bytes), "{}", game.title);
    }
}

#[tokio::test]
async fn an_epic_outage_neither_stalls_the_pass_nor_keeps_asking_epic() {
    // Seven Epic games, each the same game as a Steam copy in the library, and a Steam game of its own.
    let fx = fennels(7, 1).await;
    let epic: EpicSpy = throws("HTTP 503");
    let svc = signed_in(&fx, &epic, Some(&gives(Some(9 * GB))));
    svc.fill_store_sizes().await;
    // Every game has a size: the Epic games their Steam match, the Steam game its own.
    assert_all_sized(&fx, 9 * GB);
    // Epic was left alone after five failures in a row, and a second pass does not ask it again.
    assert_eq!(epic.count(), 5);
    svc.fill_store_sizes().await;
    assert_eq!(epic.count(), 5);
    fx.close().await;
}

fn refused() -> anyhow::Error {
    HttpError::new(
        "HTTP 401",
        HttpErrorInfo {
            status: 401,
            url: "https://x".to_string(),
            ..Default::default()
        },
    )
    .into()
}

/// A token function that gives 'old', and `renewed` when asked to refresh; with what it was asked.
fn renewing(renewed: Option<&'static str>) -> (EpicTokenFn, Arc<Mutex<Vec<Option<bool>>>>) {
    let asked: Arc<Mutex<Vec<Option<bool>>>> = Arc::default();
    let calls = asked.clone();
    let ask: EpicTokenFn = Arc::new(move |refresh| {
        calls.lock().push(refresh);
        let token = if refresh == Some(true) {
            renewed
        } else {
            Some("old")
        };
        std::future::ready(token.map(str::to_string)).boxed()
    });
    (ask, asked)
}

#[tokio::test]
async fn a_refused_epic_token_is_refreshed_once_and_the_lookup_tried_again() {
    let (fx, id) = fennel(false).await;
    let epic: EpicSpy = spy(|(token, _): (String, EpicGameRef)| {
        if token == "old" {
            return Err(refused());
        }
        Ok(build(12 * GB, 0))
    });
    let svc = signed_in(&fx, &epic, None);
    let (ask, asked) = renewing(Some("new"));
    svc.use_epic_account(ask);
    let got = refresh_storage(&svc, &id).await;
    assert!(asked.lock().contains(&Some(true)));
    assert_eq!(epic.calls().last().expect("a call").0, "new");
    assert_fields!(got, bytes: Some(12 * GB), how: Some(StoreHow::Epic));
    fx.close().await;
}

#[tokio::test]
async fn an_epic_token_that_panics_leaves_the_game_to_the_steam_match() {
    let (fx, id) = fennel(true).await;
    let epic: EpicSpy = gives(build(12 * GB, 0));
    let exact: ExactSpy = gives(Some(9 * GB));
    let svc = signed_in(&fx, &epic, Some(&exact));
    let broken: EpicTokenFn = Arc::new(|_| {
        std::future::poll_fn(|_| -> std::task::Poll<Option<String>> { panic!("no token") }).boxed()
    });
    svc.use_epic_account(broken);
    svc.fill_store_sizes().await;
    assert_eq!(epic.count(), 0);
    assert_fields!(fx.storage(&id), bytes: Some(9 * GB), how: Some(StoreHow::SteamMatch));
    fx.close().await;
}

#[tokio::test]
async fn an_epic_build_with_optional_content_is_marked_as_approximate() {
    let (fx, id) = fennel(false).await;
    let epic: EpicSpy = gives(build(40 * GB, 10 * GB));
    let got = refresh_storage(&signed_in(&fx, &epic, None), &id).await;
    assert_fields!(got, bytes: Some(40 * GB), how: Some(StoreHow::Epic), approximate: Some(true));
    fx.close().await;
}

#[tokio::test]
async fn epic_is_asked_again_a_month_after_it_said_it_had_no_windows_build() {
    let (fx, id) = fennel(true).await;
    fx.set_storage(
        &id,
        GameMetadataStorage {
            bytes: Some(9 * GB),
            how: Some(StoreHow::SteamMatch),
            steam_app_id: Some(77),
            epic_checked: Some(true),
            checked_at: ago(31 * DAY),
            ..none()
        },
    );
    let epic: EpicSpy = gives(build(12 * GB, 0));
    signed_in(&fx, &epic, None).fill_store_sizes().await;
    assert_eq!(epic.count(), 1);
    assert_fields!(fx.storage(&id), bytes: Some(12 * GB), how: Some(StoreHow::Epic));
    fx.close().await;
}

// ---------------------------------------------------------------------------
// Epic re-checks and outages
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_game_that_has_a_size_keeps_it_when_epic_has_none_without_asking_steam_again() {
    let (fx, id) = fennel(true).await;
    let first = fx.create(Setup {
        exact: Some(gives(Some(9 * GB))),
        ..Default::default()
    });
    first.refresh(&id).await;
    first.dispose().await;
    assert_fields!(fx.storage(&id), bytes: Some(9 * GB), how: Some(StoreHow::SteamMatch));

    // Steam would fail now: the size found before must not be touched.
    let failing_steam: ExactSpy = throws("HTTP 503");
    let epic: EpicSpy = gives(None);
    let got = refresh_storage(&signed_in(&fx, &epic, Some(&failing_steam)), &id).await;
    assert_eq!(epic.count(), 1);
    assert_eq!(failing_steam.count(), 0);
    assert_fields!(got, bytes: Some(9 * GB), how: Some(StoreHow::SteamMatch),
        steam_app_id: Some(77), epic_checked: Some(true));
    fx.close().await;
}

#[tokio::test]
async fn a_silent_epic_times_out_as_an_epic_failure_and_every_game_gets_its_size() {
    let fx = fennels(6, 6).await;
    let epic: EpicSpy = spy_async(|_| std::future::pending().boxed());
    let svc = fx.create(Setup {
        epic: Some(epic.clone()),
        exact: Some(gives(Some(9 * GB))),
        epic_timeout_ms: Some(20),
        ..Default::default()
    });
    svc.use_epic_account(token(Some("token-1")));
    svc.fill_store_sizes().await;
    assert_all_sized(&fx, 9 * GB);
    // Five silent lookups in a row pause Epic (the lane's four workers may have started a few more by then), and
    // the next pass leaves Epic alone.
    let asked = epic.count();
    assert!((5..=8).contains(&asked), "{asked}");
    svc.fill_store_sizes().await;
    assert_eq!(epic.count(), asked);
    fx.close().await;
}

#[tokio::test]
async fn a_refused_epic_token_that_cannot_be_renewed_counts_as_an_epic_failure() {
    let (fx, id) = fennel(true).await;
    let epic: EpicSpy = spy(|_| Err(refused()));
    let svc = signed_in(&fx, &epic, Some(&gives(Some(9 * GB))));
    let (ask, _) = renewing(None);
    svc.use_epic_account(ask);
    assert_fields!(refresh_storage(&svc, &id).await, bytes: Some(9 * GB),
        how: Some(StoreHow::SteamMatch));
    svc.refresh(&id).await;
    // The refused token is not tried again for that game within the hour.
    assert_eq!(epic.count(), 1);
    fx.close().await;
}

// ---------------------------------------------------------------------------
// games played from their recompilation
// ---------------------------------------------------------------------------

/// A ROM game whose disc image went for the recompilation `recomp_id`; `size` is the disc image's measured size.
async fn recompiled(name: &str, recomp_id: &str, bytes: Option<i64>) -> (Fixture, String) {
    let fx = fixture().await;
    let iso = fx.at(&["roms", &format!("{name}.iso")]);
    write_tree(
        &fx.at(&["roms"]),
        &[(&format!("{name}.iso"), bytes.unwrap_or(10) as usize)],
    );
    let [id] = fx.add([rom(&iso, name)]);
    if let Some(bytes) = bytes {
        fx.set_sizes(vec![(&id, size(bytes, &iso, How::File, 0))]);
    }
    let _ = fx.library.mark_rom_removed(&id, recomp_id, None);
    (fx, id)
}

fn recomp_at(dir: Option<Option<PathBuf>>) -> RecompDirFn {
    Arc::new(move |_| std::future::ready(dir.clone()).boxed())
}

#[tokio::test]
async fn recompiled_game_is_sized_by_the_recompilations_folder() {
    let (fx, id) = recompiled("Game", "game-recomp", Some(4096)).await;
    // The disc image's size moved into rom_removed (Restore puts it back); the card has none of its own.
    let game = fx.game(&id);
    assert_eq!(game.install_size, None);
    let removed = game.rom_removed.expect("the removed ROM");
    assert_eq!(removed.install_size.map(|s| s.bytes), Some(4096));

    let recomp_dir = fx.at(&["Recompilations", "game-recomp"]);
    write_tree(
        &recomp_dir,
        &[("game.exe", 1000), ("data/assets.pak", 3000)],
    );
    let folder = PathBuf::from(&recomp_dir);
    let svc = fx.create(Setup {
        recomp_dir: Some(Arc::new(move |id| {
            let dir = (id == "game-recomp").then(|| folder.clone());
            std::future::ready(Some(dir)).boxed()
        })),
        ..Default::default()
    });
    svc.measure(None).await;
    assert_fields!(fx.size(&id), bytes: 4000, how: How::Folder, path: Some(recomp_dir.clone()));

    // Opening its page keeps the measured size (no store lookup for a recompilation).
    svc.refresh(&id).await;
    assert_eq!(fx.bytes(&id), 4000);
    assert_eq!(fx.lookups().details.count(), 0);
    fx.close().await;
}

#[tokio::test]
async fn recompiled_game_is_measured_once_and_its_size_forgotten_with_the_recompilation() {
    let (fx, id) = recompiled("Once", "once-recomp", None).await;
    let recomp_dir = fx.at(&["Recompilations", "once-recomp"]);
    write_tree(&recomp_dir, &[("game.exe", 500)]);
    let installed = Arc::new(Mutex::new(Some(PathBuf::from(recomp_dir))));
    let path: PathSpy = gives(Some(PathSize {
        bytes: 500,
        folder: true,
    }));
    let svc = fx.create(Setup {
        path: Some(path.clone()),
        recomp_dir: Some({
            let installed = installed.clone();
            Arc::new(move |_| std::future::ready(Some(installed.lock().clone())).boxed())
        }),
        ..Default::default()
    });
    svc.measure(None).await;
    svc.measure(None).await;
    assert_eq!(path.count(), 1);
    assert_eq!(fx.bytes(&id), 500);

    // The recompilation was deleted: its folder's size goes (the disc image's last size shows again).
    *installed.lock() = None;
    svc.refresh(&id).await;
    assert_eq!(fx.try_size(&id), None);
    fx.close().await;
}

#[tokio::test]
async fn recompiled_game_keeps_its_size_while_the_recompilations_are_not_loaded_yet() {
    let (fx, id) = recompiled("Wait", "wait-recomp", None).await;
    let folder = fx.at(&["R", "wait-recomp"]);
    fx.set_sizes(vec![(&id, size(700, &folder, How::Folder, 0))]);
    fx.create(Setup {
        recomp_dir: Some(recomp_at(None)),
        ..Default::default()
    })
    .refresh(&id)
    .await;
    assert_eq!(fx.bytes(&id), 700);
    fx.close().await;
}

#[tokio::test]
async fn recompiled_game_has_no_size_when_its_recompilation_folder_is_unknown() {
    let (fx, id) = recompiled("Other", "gone", None).await;
    fx.create(Setup {
        recomp_dir: Some(recomp_at(Some(None))),
        ..Default::default()
    })
    .measure(None)
    .await;
    assert_eq!(fx.try_size(&id), None);
    fx.close().await;
}
