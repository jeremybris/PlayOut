use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    ArtKind, ClientInfo, Game, LaunchOption, LaunchSpec, LibrarySettingsPatch, MediaKind, Platform,
    PlayOutEvent, PlayOutEventName, ScanProgressPhase, ScanResult, ScannedGame, Settings,
    SettingsPatch, SourceId, TrackingSpec,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::library_service::{LibraryService, MergeScanOptions};
use super::scan_service::{
    create_scan_service, games_on_missing_volumes, roms_kept_outside_root, startup_scan_sources,
    IsDirectoryFn, ScanDeps, ScanMetadata, ScanRunOptions, ScanRunReason, ScanService,
};
use crate::emulation::emulation_dir::{
    ensure_default_emulation_dir, keep_roms_root_in_sync, EnsureEmulationDirDeps, RomsRootSyncDeps,
};
use crate::events::EventBus;
use crate::logger::Logger;
use crate::providers::types::{
    GameProvider, ManualGameInput, ManualProvider, ProviderRegistry, RomProvider, ScanContext,
};
use crate::scrapers::types::{ArtSeed, EnqueueOptions};
use crate::store::library_store::LibraryStore;
use crate::store::sessions_store::SessionsStore;
use crate::store::settings_store::SettingsStore;

const STEAM: SourceId = SourceId::Steam;
const COVER_620: &str = "C:\\Steam\\appcache\\librarycache\\620\\library_600x900.jpg";
const COVER_440: &str = "C:\\Steam\\appcache\\librarycache\\440\\library_600x900.jpg";

fn game(external_id: &str, cover: Option<&str>) -> ScannedGame {
    ScannedGame {
        source: STEAM,
        external_id: external_id.to_string(),
        platform_id: "steam".to_string(),
        title: format!("Game {external_id}"),
        install_dir: None,
        exe_path: None,
        rom_path: None,
        launch: LaunchSpec::Uri {
            uri: format!("steam://rungameid/{external_id}"),
        },
        tracking: TrackingSpec::InstallDir {
            install_dir: format!("C:\\Steam\\{external_id}"),
        },
        launch_options: None,
        launch_name: None,
        store_playtime_minutes: None,
        last_played: None,
        local_media: cover.map(|cover| IndexMap::from([(MediaKind::Cover, cover.to_string())])),
        metadata: None,
        extra: Some(IndexMap::from([(
            "steamAppId".to_string(),
            json!(external_id.parse::<i64>().unwrap()),
        )])),
    }
}

fn installed_at(external_id: &str, install_dir: &str) -> ScannedGame {
    ScannedGame {
        install_dir: Some(install_dir.to_string()),
        tracking: TrackingSpec::InstallDir {
            install_dir: install_dir.to_string(),
        },
        ..game(external_id, None)
    }
}

/// Holds a provider's scans until it is opened.
struct Gate {
    open: watch::Sender<bool>,
    scans: AtomicUsize,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Gate {
            open: watch::channel(false).0,
            scans: AtomicUsize::new(0),
        })
    }

    fn release(&self) {
        self.open.send_replace(true);
    }

    fn scans(&self) -> usize {
        self.scans.load(Ordering::SeqCst)
    }

    async fn pass(&self) {
        self.scans.fetch_add(1, Ordering::SeqCst);
        let _ = self.open.subscribe().wait_for(|open| *open).await;
    }
}

struct SteamProvider {
    scanned: Arc<Mutex<Vec<ScannedGame>>>,
    unreachable: Arc<Mutex<Vec<String>>>,
    gate: Option<Arc<Gate>>,
}

#[async_trait]
impl GameProvider for SteamProvider {
    fn id(&self) -> SourceId {
        STEAM
    }
    fn name(&self) -> String {
        "Steam".to_string()
    }
    fn platforms(&self) -> Vec<Platform> {
        Vec::new()
    }
    async fn detect_client(&self) -> anyhow::Result<ClientInfo> {
        Ok(ClientInfo {
            installed: true,
            ..Default::default()
        })
    }
    async fn scan_installed(&self, _ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
        if let Some(gate) = &self.gate {
            gate.pass().await;
        }
        Ok(self.scanned.lock().clone())
    }
    fn unreachable_roots(&self) -> Vec<String> {
        self.unreachable.lock().clone()
    }
}

/// A provider whose scan fails, or panics.
struct BrokenProvider {
    panics: bool,
}

#[async_trait]
impl GameProvider for BrokenProvider {
    fn id(&self) -> SourceId {
        STEAM
    }
    fn name(&self) -> String {
        "Steam".to_string()
    }
    fn platforms(&self) -> Vec<Platform> {
        Vec::new()
    }
    async fn detect_client(&self) -> anyhow::Result<ClientInfo> {
        Ok(ClientInfo {
            installed: true,
            ..Default::default()
        })
    }
    async fn scan_installed(&self, _ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
        if self.panics {
            panic!("broken manifest");
        }
        anyhow::bail!("broken manifest")
    }
}

/// The registry's manual provider, which no scan here reaches.
struct NoManual;

#[async_trait]
impl GameProvider for NoManual {
    fn id(&self) -> SourceId {
        SourceId::Manual
    }
    fn name(&self) -> String {
        "Manual".to_string()
    }
    fn platforms(&self) -> Vec<Platform> {
        Vec::new()
    }
    async fn detect_client(&self) -> anyhow::Result<ClientInfo> {
        anyhow::bail!("not used")
    }
    async fn scan_installed(&self, _ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
        anyhow::bail!("not used")
    }
}

#[async_trait]
impl ManualProvider for NoManual {
    async fn add_game(&self, _input: ManualGameInput) -> anyhow::Result<ScannedGame> {
        anyhow::bail!("not used")
    }
    async fn scan_folder(&self, _folder: &str) -> anyhow::Result<Vec<ScannedGame>> {
        anyhow::bail!("not used")
    }
    async fn find_programs(&self, _game: &Game) -> anyhow::Result<Vec<LaunchOption>> {
        anyhow::bail!("not used")
    }
}

/// Like the real ROM provider: fails on a missing ROM folder, else one game per file in each system folder.
#[derive(Default)]
struct FolderRomProvider {
    ps3_games_unlisted: bool,
}

fn folder_entries(dir: &Path) -> std::io::Result<Vec<(String, bool)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        out.push((
            entry.file_name().to_string_lossy().into_owned(),
            std::fs::metadata(entry.path()).is_ok_and(|m| m.is_dir()),
        ));
    }
    out.sort();
    Ok(out)
}

#[async_trait]
impl GameProvider for FolderRomProvider {
    fn id(&self) -> SourceId {
        SourceId::Rom
    }
    fn name(&self) -> String {
        "ROMs".to_string()
    }
    fn platforms(&self) -> Vec<Platform> {
        Vec::new()
    }
    async fn detect_client(&self) -> anyhow::Result<ClientInfo> {
        Ok(ClientInfo {
            installed: true,
            ..Default::default()
        })
    }
    fn scans_without_client(&self) -> bool {
        true
    }
    async fn scan_installed(&self, ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
        let root = PathBuf::from(ctx.settings.library.roms_root.clone().unwrap());
        let Ok(systems) = folder_entries(&root) else {
            anyhow::bail!("ROM folder not found: {}", root.display());
        };
        let mut games = Vec::new();
        for (system, _) in systems.into_iter().filter(|(_, dir)| *dir) {
            for (file, dir) in folder_entries(&root.join(&system))? {
                if dir {
                    continue;
                }
                let rom_path = text(root.join(&system).join(&file));
                games.push(
                    serde_json::from_value(json!({
                        "source": "rom",
                        "externalId": format!("{system}/{file}"),
                        "platformId": system,
                        "title": file,
                        "romPath": rom_path,
                        "launch": { "kind": "emulator", "systemId": system, "romPath": rom_path },
                        "tracking": { "mode": "spawned" }
                    }))
                    .unwrap(),
                );
            }
        }
        Ok(games)
    }
}

impl RomProvider for FolderRomProvider {
    fn last_unknown_folders(&self) -> Vec<String> {
        Vec::new()
    }
    fn ps3_games_unlisted(&self) -> bool {
        self.ps3_games_unlisted
    }
}

type Enqueued = Arc<Mutex<Vec<(Vec<String>, EnqueueOptions)>>>;

struct FakeMetadata(Enqueued);

impl ScanMetadata for FakeMetadata {
    fn enqueue(&self, game_ids: &[String], options: EnqueueOptions) {
        self.0.lock().push((game_ids.to_vec(), options));
    }
}

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

struct Fixture {
    tmp: TempDir,
    library: Arc<LibraryService>,
    settings: Arc<SettingsStore>,
    events: Arc<EventBus>,
    enqueued: Enqueued,
    scanned: Arc<Mutex<Vec<ScannedGame>>>,
    unreachable: Arc<Mutex<Vec<String>>>,
    /// The volume roots that are "not connected" (lower case); every other folder is there.
    missing_volumes: Arc<Mutex<HashSet<String>>>,
}

async fn fixture() -> Fixture {
    let tmp = tempfile::Builder::new()
        .prefix("playout-scan-")
        .tempdir()
        .unwrap();
    let store = Arc::new(LibraryStore::new(tmp.path().join("library.json")));
    let sessions = Arc::new(SessionsStore::new(tmp.path().join("sessions.json")));
    let settings = Arc::new(SettingsStore::new(tmp.path().join("settings.json")));
    store.load().await.unwrap();
    sessions.load().await.unwrap();
    settings.load().await.unwrap();
    Fixture {
        library: Arc::new(LibraryService::new(
            store,
            sessions,
            Arc::new(EventBus::default()),
        )),
        tmp,
        settings,
        events: Arc::new(EventBus::default()),
        enqueued: Enqueued::default(),
        scanned: Arc::default(),
        unreachable: Arc::default(),
        missing_volumes: Arc::default(),
    }
}

impl Fixture {
    fn deps(&self, provider: Arc<dyn GameProvider>) -> ScanDeps {
        let missing = self.missing_volumes.clone();
        ScanDeps {
            providers: Arc::new(ProviderRegistry::new(
                vec![provider],
                Arc::new(NoManual),
                Arc::new(FolderRomProvider::default()),
            )),
            library: self.library.clone(),
            settings: self.settings.clone(),
            events: self.events.clone(),
            metadata: Arc::new(FakeMetadata(self.enqueued.clone())),
            resources_dir: self.tmp.path().join("resources"),
            log: Logger::silent(),
            is_directory: Some(Arc::new(move |path: &Path| {
                let there = !missing.lock().contains(&text(path).to_lowercase());
                async move { there }.boxed()
            })),
        }
    }

    fn service_with(&self, gate: Option<Arc<Gate>>) -> ScanService {
        create_scan_service(self.deps(Arc::new(SteamProvider {
            scanned: self.scanned.clone(),
            unreachable: self.unreachable.clone(),
            gate,
        })))
    }

    fn service(&self) -> ScanService {
        self.service_with(None)
    }

    fn rom_scan(&self) -> ScanService {
        create_scan_service(ScanDeps {
            is_directory: None,
            ..self.deps(Arc::new(FolderRomProvider::default()))
        })
    }

    fn scans(&self, games: Vec<ScannedGame>) {
        *self.scanned.lock() = games;
    }

    fn enqueued(&self) -> Vec<(Vec<String>, EnqueueOptions)> {
        self.enqueued.lock().clone()
    }

    fn installed(&self, id: &str) -> bool {
        self.library.get_game(id).unwrap().installed
    }

    fn titles(&self) -> Vec<String> {
        let mut titles: Vec<String> = self.library.games().into_iter().map(|g| g.title).collect();
        titles.sort();
        titles
    }

    /// The old install: ROMs in `old_root`, scanned into the library while it was the ROM folder.
    async fn old_install(&self, old_root: &Path) {
        std::fs::create_dir_all(old_root.join("snes")).unwrap();
        std::fs::write(old_root.join("snes").join("Mario.sfc"), "").unwrap();
        std::fs::write(old_root.join("snes").join("Zelda.sfc"), "").unwrap();
        self.settings.update(SettingsPatch {
            library: Some(LibrarySettingsPatch {
                roms_root: Some(Some(text(old_root))),
                ..Default::default()
            }),
            ..Default::default()
        });
        scan(&self.rom_scan(), SourceId::Rom).await;
        assert_eq!(
            self.library.games().iter().filter(|g| g.installed).count(),
            2
        );
    }

    /// The first start after the update: the sync, the Emulation folder made, then the deferred ROM scan.
    async fn first_startup(&self) {
        let user_data = self.tmp.path().join("userData");
        let _ = keep_roms_root_in_sync(RomsRootSyncDeps {
            settings: self.settings.clone(),
            user_data: user_data.clone(),
        });
        ensure_default_emulation_dir(EnsureEmulationDirDeps {
            settings: self.settings.clone(),
            user_data,
            system_ids: vec!["snes".to_string()],
            log: Logger::silent(),
            documents_default: None,
        })
        .await;
        let sources: Vec<SourceId> =
            startup_scan_sources(&self.library.games(), &self.settings.get())
                .into_iter()
                .collect();
        self.rom_scan().run(Some(sources), None).await.unwrap();
    }
}

const CONFIRM: Option<ScanRunOptions> = Some(ScanRunOptions {
    reason: Some(ScanRunReason::Confirm),
});

async fn scan(service: &ScanService, source: SourceId) -> ScanResult {
    service.run(Some(vec![source]), None).await.unwrap()
}

async fn confirm(service: &ScanService) -> ScanResult {
    service.run(Some(vec![STEAM]), CONFIRM).await.unwrap()
}

/// A run the test does not wait for (TS: a promise kept for later).
fn start(service: &ScanService, options: Option<ScanRunOptions>) -> JoinHandle<ScanResult> {
    let service = service.clone();
    tokio::spawn(async move { service.run(Some(vec![STEAM]), options).await.unwrap() })
}

async fn tick() {
    tokio::time::sleep(Duration::from_millis(10)).await;
}

fn seed(game_id: &str, path: &str) -> ArtSeed {
    ArtSeed {
        game_id: game_id.to_string(),
        kind: ArtKind::Cover,
        path: Some(path.to_string()),
        url: None,
    }
}

/// A library card with the given fields over a plain one.
fn card(partial: Value) -> Game {
    let mut full = json!({
        "externalId": "x",
        "platformId": "pc",
        "title": "x",
        "sortTitle": "x",
        "installed": true,
        "launch": { "kind": "uri", "uri": "x" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    for (key, value) in partial.as_object().unwrap() {
        full[key] = value.clone();
    }
    serde_json::from_value(full).unwrap()
}

// --- scan service and the metadata queue ---

#[tokio::test]
async fn queues_new_games_with_their_local_art_and_later_only_the_art_a_game_still_lacks() {
    let f = fixture().await;
    f.scans(vec![game("620", Some(COVER_620)), game("440", None)]);
    let service = f.service();
    scan(&service, STEAM).await;
    assert_eq!(
        f.enqueued(),
        vec![(
            vec![
                "steam:620".to_string(),
                "steam:440".to_string(),
                "steam:620".to_string()
            ],
            EnqueueOptions {
                seeds: Some(vec![seed("steam:620", COVER_620)]),
                cover_only: Some(false),
                ..Default::default()
            }
        )]
    );
    // The cover landed; a user rescan reports the same file but the game has a cover now: nothing queued.
    let _ = f.library.set_media(
        "steam:620",
        MediaKind::Cover,
        Some("media://cache/steam_620/cover.jpg?v=1"),
    );
    f.enqueued.lock().clear();
    scan(&service, STEAM).await;
    assert_eq!(f.enqueued(), vec![]);
}

#[tokio::test]
async fn does_not_queue_the_install_trackers_confirming_scans_unless_they_found_a_new_game() {
    let f = fixture().await;
    f.scans(vec![game("620", Some(COVER_620))]);
    let service = f.service();
    scan(&service, STEAM).await;
    f.enqueued.lock().clear();
    // Every 10 s while an install is tracked: same games, same art, no cover landed yet (network down).
    confirm(&service).await;
    confirm(&service).await;
    assert_eq!(f.enqueued(), vec![]);
    // The install finished: the new game is queued, with its art.
    f.scans(vec![
        game("620", Some(COVER_620)),
        game("440", Some(COVER_440)),
    ]);
    confirm(&service).await;
    let enqueued = f.enqueued();
    assert_eq!(enqueued.len(), 1);
    let (ids, options) = &enqueued[0];
    assert!(ids.contains(&"steam:440".to_string()));
    let seeded: Vec<&str> = options
        .seeds
        .iter()
        .flatten()
        .map(|s| s.game_id.as_str())
        .collect();
    assert_eq!(seeded, vec!["steam:620", "steam:440"]);
}

// --- scan service: libraries the provider could not reach ---

const PORTAL: &str = "C:\\Steam\\steamapps\\common\\Portal 2";
const TF2: &str = "C:\\Steam\\steamapps\\common\\Team Fortress 2";
const CS: &str = "E:\\SteamLibrary\\steamapps\\common\\Counter-Strike";

fn three_installed() -> Vec<ScannedGame> {
    vec![
        installed_at("620", PORTAL),
        installed_at("440", TF2),
        installed_at("730", CS),
    ]
}

#[tokio::test]
async fn keeps_the_games_of_an_unreachable_library_as_they_were_and_still_marks_the_others_missing()
{
    let f = fixture().await;
    f.scans(three_installed());
    let service = f.service();
    scan(&service, STEAM).await;

    // The drive of E: is unplugged: the provider reports only what it could see, and says what it could not reach.
    f.scans(vec![installed_at("620", PORTAL)]);
    *f.unreachable.lock() = vec!["e:/SteamLibrary/".to_string()];
    let result = scan(&service, STEAM).await;
    assert_eq!(result.removed, 1);
    assert!(!f.installed("steam:440"));
    let kept = f.library.get_game("steam:730").unwrap();
    assert!(kept.installed);
    assert_eq!(kept.install_dir.as_deref(), Some(CS));

    // The library is reachable again and the game is really gone from it: now it is marked.
    f.unreachable.lock().clear();
    scan(&service, STEAM).await;
    assert!(!f.installed("steam:730"));
}

// Drive letters are only known on Windows; elsewhere these paths have no volume and the guard is not used.
#[cfg(windows)]
#[tokio::test]
async fn keeps_the_games_on_a_drive_that_is_not_connected_even_when_the_provider_does_not_report_the_library(
) {
    let f = fixture().await;
    f.scans(three_installed());
    // No unreachable_roots at all: libraryfolders.vdf no longer lists the library, or is missing.
    let service = f.service();
    scan(&service, STEAM).await;
    let before = f.library.get_game("steam:730");

    f.scans(vec![installed_at("620", PORTAL)]);
    *f.missing_volumes.lock() = HashSet::from(["e:\\".to_string()]);
    let result = scan(&service, STEAM).await;
    // The game on the connected drive is still marked; the one on the missing drive is untouched.
    assert_eq!(result.removed, 1);
    assert!(!f.installed("steam:440"));
    assert_eq!(f.library.get_game("steam:730"), before);
    assert!(before.unwrap().installed);

    // The drive is back and the game is not on it: now it is marked.
    f.missing_volumes.lock().clear();
    scan(&service, STEAM).await;
    assert!(!f.installed("steam:730"));
}

// --- games_on_missing_volumes ---

fn temp_root() -> PathBuf {
    std::env::temp_dir()
        .ancestors()
        .last()
        .unwrap()
        .to_path_buf()
}

fn volume_games() -> Vec<Game> {
    let root = temp_root();
    let at = |id: &str, source: &str, installed: bool, dir: Option<PathBuf>| {
        card(json!({
            "id": id,
            "source": source,
            "installed": installed,
            "installDir": dir.map(text)
        }))
    };
    vec![
        at("steam:1", "steam", true, Some(root.join("a").join("One"))),
        at("steam:2", "steam", false, Some(root.join("a").join("Two"))),
        at("steam:3", "steam", true, None),
        at(
            "steam:4",
            "steam",
            true,
            Some(Path::new("relative").join("Four")),
        ),
        at("epic:5", "epic", true, Some(root.join("b").join("Five"))),
        at("steam:6", "steam", true, Some(root.join("c").join("Six"))),
    ]
}

#[tokio::test]
async fn keeps_only_the_installed_games_of_the_source_whose_volume_is_gone_asking_once_per_volume()
{
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = asked.clone();
    let none: IsDirectoryFn = Arc::new(move |path: &Path| {
        log.lock().push(text(path));
        async { false }.boxed()
    });
    let gone = games_on_missing_volumes(&volume_games(), STEAM, Some(none)).await;
    assert_eq!(
        gone,
        HashSet::from(["steam:1".to_string(), "steam:6".to_string()])
    );
    assert_eq!(*asked.lock(), vec![text(temp_root()).to_lowercase()]);
}

#[tokio::test]
async fn keeps_nothing_while_the_volume_is_there() {
    let there: IsDirectoryFn = Arc::new(|_: &Path| async { true }.boxed());
    let games = volume_games();
    assert!(games_on_missing_volumes(&games, STEAM, Some(there))
        .await
        .is_empty());
    // The real check: the volume of the temp folder exists.
    assert!(games_on_missing_volumes(&games, STEAM, None)
        .await
        .is_empty());
}

// --- scan service: concurrent runs of one source ---

fn counts(result: &ScanResult) -> (i64, i64, i64) {
    (result.added, result.updated, result.removed)
}

#[tokio::test]
async fn gives_a_call_that_joined_a_running_scan_the_counts_of_that_scan() {
    let f = fixture().await;
    f.scans(vec![game("620", None), game("440", None)]);
    let gate = Gate::new();
    let service = f.service_with(Some(gate.clone()));
    let first = start(&service, None);
    tick().await;
    let joined = start(&service, None);
    tick().await;
    gate.release();
    let (a, b) = (first.await.unwrap(), joined.await.unwrap());
    assert_eq!(gate.scans(), 1);
    assert_eq!(counts(&a), (2, 0, 0));
    assert_eq!(counts(&b), (2, 0, 0));
    assert!(!service.is_running());
}

#[tokio::test]
async fn runs_a_full_scan_after_a_confirming_one_instead_of_joining_it_progress_events_and_the_scanned_listeners(
) {
    let f = fixture().await;
    f.scans(vec![game("620", None)]);
    let gate = Gate::new();
    let phases: Arc<Mutex<Vec<ScanProgressPhase>>> = Arc::default();
    let seen = phases.clone();
    let _ = f.events.on(PlayOutEventName::ScanProgress, move |event| {
        if let PlayOutEvent::ScanProgress(p) = event {
            seen.lock().push(p.phase);
        }
    });
    let listened: Arc<Mutex<Vec<SourceId>>> = Arc::default();
    let service = f.service_with(Some(gate.clone()));
    let heard = listened.clone();
    let _ = service.on_source_scanned(move |id| heard.lock().push(id));
    let confirming = start(&service, CONFIRM);
    tick().await;
    let user = start(&service, None);
    // A second confirming scan meanwhile joins what is running rather than starting a third.
    let confirming_again = start(&service, CONFIRM);
    tick().await;
    assert_eq!(*phases.lock(), vec![]);
    assert!(service.is_running());
    gate.release();
    assert_eq!(confirming.await.unwrap().added, 1);
    user.await.unwrap();
    confirming_again.await.unwrap();
    assert_eq!(gate.scans(), 2);
    assert_eq!(
        *phases.lock(),
        vec![
            ScanProgressPhase::Detecting,
            ScanProgressPhase::Scanning,
            ScanProgressPhase::Done
        ]
    );
    assert_eq!(*listened.lock(), vec![STEAM]);
    assert!(!service.is_running());
}

#[tokio::test]
async fn a_confirming_scan_joins_a_full_scan_that_is_running() {
    let f = fixture().await;
    f.scans(vec![game("620", None)]);
    let gate = Gate::new();
    let service = f.service_with(Some(gate.clone()));
    let user = start(&service, None);
    tick().await;
    let confirming = start(&service, CONFIRM);
    tick().await;
    gate.release();
    assert_eq!(confirming.await.unwrap().added, 1);
    assert_eq!(user.await.unwrap().added, 1);
    assert_eq!(gate.scans(), 1);
}

/// Not in the original: its one `catch` around a scan is two things here (an error and a panic).
#[tokio::test]
async fn a_scan_that_fails_or_panics_ends_as_the_sources_error() {
    for panics in [false, true] {
        let f = fixture().await;
        let phases: Arc<Mutex<Vec<ScanProgressPhase>>> = Arc::default();
        let seen = phases.clone();
        let _ = f.events.on(PlayOutEventName::ScanProgress, move |event| {
            if let PlayOutEvent::ScanProgress(p) = event {
                seen.lock().push(p.phase);
            }
        });
        let service = create_scan_service(f.deps(Arc::new(BrokenProvider { panics })));
        let result = scan(&service, STEAM).await;
        assert_eq!(counts(&result), (0, 0, 0));
        assert_eq!(result.sources[0].error.as_deref(), Some("broken manifest"));
        assert_eq!(
            *phases.lock(),
            vec![
                ScanProgressPhase::Detecting,
                ScanProgressPhase::Scanning,
                ScanProgressPhase::Error
            ]
        );
        assert!(!service.is_running());
    }
}

// --- startup_scan_sources ---

fn with_roms_root(roms_root: Option<&str>) -> Settings {
    let mut settings = default_settings();
    settings.library.roms_root = roms_root.map(str::to_string);
    settings
}

fn startup(sources: &[&str], roms_root: Option<&str>) -> Vec<SourceId> {
    let games: Vec<Game> = sources
        .iter()
        .map(|source| card(json!({ "id": format!("{source}:x"), "source": source })))
        .collect();
    let mut ids: Vec<SourceId> = startup_scan_sources(&games, &with_roms_root(roms_root))
        .into_iter()
        .collect();
    ids.sort_by_key(|id| id.as_str());
    ids
}

#[test]
fn scans_the_rom_folder_at_startup_even_before_the_library_has_a_rom() {
    assert_eq!(startup(&[], Some("D:/ROMs")), vec![SourceId::Rom]);
    assert_eq!(
        startup(&["steam"], Some("D:/ROMs")),
        vec![SourceId::Rom, STEAM]
    );
}

#[test]
fn covers_only_the_sources_with_games_while_no_rom_folder_is_set() {
    assert_eq!(startup(&[], None), vec![]);
    assert_eq!(startup(&["gog", "gog"], None), vec![SourceId::Gog]);
}

// --- scan service new-games listeners ---

#[tokio::test]
async fn tells_the_listeners_the_ids_a_scan_added_never_the_games_it_already_had() {
    let f = fixture().await;
    f.scans(vec![game("620", None)]);
    let service = f.service();
    let seen: Arc<Mutex<Vec<(SourceId, Vec<String>)>>> = Arc::default();
    let told = seen.clone();
    let off = service.on_new_games(move |id, ids: &[String]| told.lock().push((id, ids.to_vec())));
    scan(&service, STEAM).await;
    scan(&service, STEAM).await;
    f.scans(vec![game("620", None), game("440", None)]);
    confirm(&service).await;
    assert_eq!(
        *seen.lock(),
        vec![
            (STEAM, vec!["steam:620".to_string()]),
            (STEAM, vec!["steam:440".to_string()])
        ]
    );
    off();
    f.scans(vec![game("620", None), game("440", None), game("10", None)]);
    scan(&service, STEAM).await;
    assert_eq!(seen.lock().len(), 2);
}

// --- an old settings file's own ROM folder at the first startup scan ---

#[tokio::test]
async fn named_roms_becomes_the_emulation_folder_every_rom_keeps_its_card() {
    let f = fixture().await;
    let old_root = f.tmp.path().join("Desktop").join("Roms");
    f.old_install(&old_root).await;
    f.first_startup().await;
    assert_eq!(
        f.settings.get().library.emulation_dir,
        Some(text(f.tmp.path().join("Desktop")))
    );
    assert_eq!(f.titles(), vec!["Mario.sfc", "Zelda.sfc"]);
    assert!(f.library.games().iter().all(|g| g.installed));
}

#[tokio::test]
async fn named_otherwise_its_roms_still_there_keep_their_cards_one_whose_file_is_gone_goes() {
    let f = fixture().await;
    let old_root = f.tmp.path().join("My ROMs");
    f.old_install(&old_root).await;
    std::fs::remove_file(old_root.join("snes").join("Zelda.sfc")).unwrap();
    f.first_startup().await;
    assert_eq!(
        f.settings.get().library.roms_root,
        Some(text(
            f.tmp.path().join("userData").join("Emulation").join("roms")
        ))
    );
    let games: Vec<(String, bool)> = f
        .library
        .games()
        .into_iter()
        .map(|g| (g.title, g.installed))
        .collect();
    assert_eq!(games, vec![("Mario.sfc".to_string(), true)]);
    // A second start (nothing marks the first) keeps it too, while the file is there.
    scan(&f.rom_scan(), SourceId::Rom).await;
    assert_eq!(f.titles(), vec!["Mario.sfc"]);
}

#[cfg(windows)]
#[tokio::test]
async fn keeps_the_roms_in_a_system_folder_linked_to_a_drive_that_is_not_there_until_it_is_back() {
    let f = fixture().await;
    let (roms, drive, away) = (
        f.tmp.path().join("roms"),
        f.tmp.path().join("drive"),
        f.tmp.path().join("away"),
    );
    f.old_install(&roms).await;
    std::fs::rename(roms.join("snes"), &drive).unwrap();
    let made = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .args([roms.join("snes"), drive.clone()])
        .output()
        .unwrap();
    assert!(made.status.success());
    std::fs::rename(&drive, &away).unwrap();
    let said: Arc<Mutex<Vec<String>>> = Arc::default();
    let heard = said.clone();
    let _ = f.events.on(PlayOutEventName::ScanProgress, move |event| {
        if let PlayOutEvent::ScanProgress(p) = event {
            heard.lock().extend(p.message.clone());
        }
    });
    // The system's folder is the link, or the game itself (a game folder on another drive).
    assert!(crate::util::fs::behind_lost_link(&roms.join("snes").join("Mario.sfc")).await);
    assert!(crate::util::fs::behind_lost_link(&roms.join("snes")).await);
    assert!(!crate::util::fs::behind_lost_link(&roms.join("nes").join("Gone.nes")).await);
    assert!(!crate::util::fs::behind_lost_link(&away.join("Mario.sfc")).await);
    scan(&f.rom_scan(), SourceId::Rom).await;
    // They are in the ROM folder: no advice to move them into it.
    assert_eq!(*said.lock(), Vec::<String>::new());
    assert_eq!(f.titles(), vec!["Mario.sfc", "Zelda.sfc"]);
    assert!(f.library.games().iter().all(|g| g.installed));
    // Back, without one of them: that one is really gone.
    std::fs::rename(&away, &drive).unwrap();
    std::fs::remove_file(drive.join("Zelda.sfc")).unwrap();
    scan(&f.rom_scan(), SourceId::Rom).await;
    assert_eq!(f.titles(), vec!["Mario.sfc"]);
}

#[tokio::test]
async fn an_installed_ps3_game_outside_the_rom_folder_goes_with_its_folder_without_advice_to_move_it(
) {
    let f = fixture().await;
    let folder = f.tmp.path().join("dev_hdd0").join("game").join("NPUA80088");
    std::fs::create_dir_all(&folder).unwrap();
    let game = |id: &str, extra: Value| {
        card(json!({ "id": id, "source": "rom", "romPath": text(&folder), "extra": extra }))
    };
    // Its folder is there, but the scan did not list it: it is no game any more.
    assert_eq!(
        roms_kept_outside_root(
            &[
                game("hdd", json!({ "ps3Hdd": true })),
                game("rom", json!({}))
            ],
            &text(f.tmp.path().join("roms"))
        )
        .await,
        HashSet::from(["rom".to_string()])
    );
}

#[tokio::test]
async fn keeps_the_installed_ps3_games_when_their_folder_could_not_be_listed() {
    let f = fixture().await;
    f.old_install(&f.tmp.path().join("roms")).await;
    let roms = f.library.games().len();
    // Readable by its own path all the while: only the listing failed.
    let folder = f.tmp.path().join("dev_hdd0").join("game").join("NPUA80088");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("PARAM.SFO"), "x").unwrap();
    let cars: ScannedGame = serde_json::from_value(json!({
        "source": "rom",
        "externalId": "PS3 HDD/dev_hdd0/game/NPUA80088",
        "platformId": "ps3",
        "title": "Cars",
        "romPath": text(&folder),
        "launch": { "kind": "emulator", "systemId": "ps3", "romPath": text(&folder) },
        "tracking": { "mode": "spawned" },
        "extra": { "ps3Hdd": true }
    }))
    .unwrap();
    f.library.merge_scan(
        SourceId::Rom,
        [cars],
        MergeScanOptions {
            mark_missing: Some(false),
            ..Default::default()
        },
    );
    for (ps3_games_unlisted, cards) in [(true, 1), (false, 0)] {
        // The provider that scans is the registry's ROM provider too, as in the app.
        let provider = Arc::new(FolderRomProvider { ps3_games_unlisted });
        let service = create_scan_service(ScanDeps {
            is_directory: None,
            providers: Arc::new(ProviderRegistry::new(
                vec![provider.clone()],
                Arc::new(NoManual),
                provider.clone(),
            )),
            ..f.deps(provider)
        });
        scan(&service, SourceId::Rom).await;
        let games = f.library.games();
        let found = games.iter().filter(|g| g.title == "Cars" && g.installed);
        assert_eq!(found.count(), cards);
        assert_eq!(games.len(), roms + cards);
    }
}
