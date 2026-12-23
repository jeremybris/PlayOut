// In-memory stand-ins for PlayOut's shared services (the traits of shared.rs), for this crate's tests. No TypeScript
// counterpart: the TypeScript Android build had no unit tests (it was tried in a browser against native-fake.ts and
// on a device with smoke-test.sh), and ran against the real shared services.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::{ApiError, ApiResult, EventListener, PlayOutApi};
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    AppInfo, EmulatorCommand, Game, GameMedia, GameMetadata, GameMetadataStatus, GameUserData,
    GameUserPatch, LaunchSpec, LibraryGame, MediaKind, Platform, PlayOutEvent, ScanResult,
    Settings, SettingsPatch, SourceId, SystemDefinition, TrackingSpec,
};

use super::native::Unsubscribe;
use super::shared::{
    ActiveSession, AndroidServices, EmitEvent, EsdeImport, Events, ImageCache, LibraryAccess,
    RatingsAccess, RomScan, ScanAccess, ScanContext, SettingsAccess, SharedBackend,
    SharedEmulation, SharedHandlers, SharedLibrary,
};
use crate::js::now_iso;

/// A library record with nothing set but what is given.
pub fn game(id: &str, source: SourceId, platform_id: &str) -> Game {
    Game {
        id: id.to_string(),
        source,
        external_id: id.rsplit(':').next().unwrap_or(id).to_string(),
        platform_id: platform_id.to_string(),
        title: id.to_string(),
        sort_title: id.to_lowercase(),
        installed: true,
        owned: None,
        install_dir: None,
        exe_path: None,
        rom_path: None,
        rom_removed: None,
        launch: LaunchSpec::Uri { uri: String::new() },
        tracking: TrackingSpec::None,
        launch_options: None,
        launch_name: None,
        hidden: false,
        hidden_by_store: None,
        favorite: false,
        favorite_at: None,
        completed: None,
        playtime_minutes: 0,
        store_playtime_minutes: None,
        last_played: None,
        play_count: 0,
        added_at: "2026-01-01T00:00:00.000Z".to_string(),
        metadata: GameMetadata::default(),
        media: GameMedia::default(),
        metadata_status: GameMetadataStatus::None,
        user: GameUserData::default(),
        extra: None,
        remote: None,
        install_size: None,
        unknown: Default::default(),
    }
}

/// A ROM of `system` at `rom_path` ('' for a record that lost its file).
pub fn rom_game(id: &str, system: &str, rom_path: &str) -> Game {
    let mut g = game(id, SourceId::Rom, system);
    g.launch = LaunchSpec::Emulator {
        system_id: system.to_string(),
        rom_path: rom_path.to_string(),
        emulator_id: None,
    };
    g.rom_path = (!rom_path.is_empty()).then(|| rom_path.to_string());
    g
}

/// A system with the given commands: (id, label, command).
pub fn system(id: &str, name: &str, commands: &[(&str, &str, &str)]) -> SystemDefinition {
    SystemDefinition {
        id: id.to_string(),
        name: name.to_string(),
        platform_key: id.to_string(),
        emulators: commands
            .iter()
            .map(|(id, label, command)| EmulatorCommand {
                id: id.to_string(),
                label: label.to_string(),
                command: command.to_string(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

// --- settings ---------------------------------------------------------------------------------------------------

type SettingsListener = Arc<dyn Fn(&Settings) + Send + Sync>;

pub struct TestSettings {
    settings: Mutex<Settings>,
    listeners: Arc<Mutex<Vec<(usize, SettingsListener)>>>,
    next: AtomicUsize,
}

impl TestSettings {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            settings: Mutex::new(default_settings()),
            listeners: Arc::new(Mutex::new(Vec::new())),
            next: AtomicUsize::new(0),
        })
    }

    fn changed(&self) -> Settings {
        let now = self.settings.lock().clone();
        let listeners: Vec<SettingsListener> = self
            .listeners
            .lock()
            .iter()
            .map(|(_, l)| l.clone())
            .collect();
        for listener in listeners {
            listener(&now);
        }
        now
    }
}

impl SettingsAccess for TestSettings {
    fn get(&self) -> Settings {
        self.settings.lock().clone()
    }

    fn update(&self, patch: SettingsPatch) -> Settings {
        patch.apply_to(&mut self.settings.lock());
        self.changed()
    }

    fn mutate(&self, mutator: &mut dyn FnMut(&mut Settings)) -> Settings {
        mutator(&mut self.settings.lock());
        self.changed()
    }

    fn on_change(&self, listener: SettingsListener) -> Unsubscribe {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        self.listeners.lock().push((id, listener));
        let listeners = Arc::clone(&self.listeners);
        Box::new(move || listeners.lock().retain(|(i, _)| *i != id))
    }
}

// --- library ----------------------------------------------------------------------------------------------------

pub struct TestLibrary {
    games: Mutex<IndexMap<String, Game>>,
    begun: Mutex<Vec<ActiveSession>>,
    ended: Mutex<Vec<(ActiveSession, Option<i64>)>>,
    platforms: Mutex<Vec<Platform>>,
}

impl TestLibrary {
    pub fn new(games: Vec<Game>) -> Arc<Self> {
        Arc::new(Self {
            games: Mutex::new(games.into_iter().map(|g| (g.id.clone(), g)).collect()),
            begun: Mutex::new(Vec::new()),
            ended: Mutex::new(Vec::new()),
            platforms: Mutex::new(Vec::new()),
        })
    }

    /// The sessions begun, in order.
    pub fn begun(&self) -> Vec<ActiveSession> {
        self.begun.lock().clone()
    }

    /// The sessions ended, each with the minutes it was ended with.
    pub fn ended(&self) -> Vec<(ActiveSession, Option<i64>)> {
        self.ended.lock().clone()
    }

    pub fn platforms(&self) -> Vec<Platform> {
        self.platforms.lock().clone()
    }
}

impl LibraryAccess for TestLibrary {
    fn games(&self) -> Vec<Game> {
        self.games.lock().values().cloned().collect()
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        self.games.lock().get(id).cloned()
    }

    fn require_game(&self, id: &str) -> anyhow::Result<Game> {
        self.get_game(id)
            .ok_or_else(|| anyhow::anyhow!("Unknown game {id}"))
    }

    fn get_game_view(&self, id: &str) -> Option<Game> {
        self.get_game(id)
    }

    fn update_game(&self, id: &str, patch: GameUserPatch) -> anyhow::Result<Game> {
        let mut games = self.games.lock();
        let game = games
            .get_mut(id)
            .ok_or_else(|| anyhow::anyhow!("Unknown game {id}"))?;
        if let Some(favorite) = patch.favorite {
            game.favorite = favorite;
        }
        if let Some(hidden) = patch.hidden {
            game.hidden = hidden;
        }
        if let Some(completed) = patch.completed {
            game.completed = Some(completed);
        }
        if let Some(user) = &patch.user {
            user.apply_to(&mut game.user);
        }
        Ok(game.clone())
    }

    fn remove_game(&self, id: &str) {
        self.games.lock().shift_remove(id);
    }

    fn set_media(&self, id: &str, kind: MediaKind, url: Option<&str>) -> Option<Game> {
        let mut games = self.games.lock();
        let game = games.get_mut(id)?;
        let url = url.map(str::to_string);
        match kind {
            MediaKind::Cover => game.media.cover = url,
            MediaKind::Hero => game.media.hero = url,
            MediaKind::Logo => game.media.logo = url,
            MediaKind::Icon => game.media.icon = url,
            _ => {}
        }
        Some(game.clone())
    }

    fn register_platforms(&self, platforms: &[Platform]) {
        self.platforms.lock().extend(platforms.iter().cloned());
    }

    fn begin_session(&self, game_id: &str) -> ActiveSession {
        let mut begun = self.begun.lock();
        let session = ActiveSession {
            session_id: format!("session-{}", begun.len() + 1),
            game_id: game_id.to_string(),
            started_at: now_iso(),
        };
        begun.push(session.clone());
        session
    }

    fn end_session(&self, active: &ActiveSession, minutes: Option<i64>) {
        self.ended.lock().push((active.clone(), minutes));
    }
}

// --- events -----------------------------------------------------------------------------------------------------

pub struct TestEvents {
    emitted: Mutex<Vec<PlayOutEvent>>,
    listeners: Arc<Mutex<Vec<(usize, EventListener)>>>,
    next: AtomicUsize,
    forward: Option<Arc<dyn Fn(&PlayOutEvent) + Send + Sync>>,
}

impl TestEvents {
    pub fn new() -> Arc<Self> {
        Self::make(None)
    }

    /// An event bus whose events also go to `emit` (the renderer's side).
    pub fn forwarding(emit: Arc<dyn Fn(&PlayOutEvent) + Send + Sync>) -> Arc<Self> {
        Self::make(Some(emit))
    }

    fn make(forward: Option<Arc<dyn Fn(&PlayOutEvent) + Send + Sync>>) -> Arc<Self> {
        Arc::new(Self {
            emitted: Mutex::new(Vec::new()),
            listeners: Arc::new(Mutex::new(Vec::new())),
            next: AtomicUsize::new(0),
            forward,
        })
    }

    pub fn emitted(&self) -> Vec<PlayOutEvent> {
        self.emitted.lock().clone()
    }
}

impl Events for TestEvents {
    fn emit(&self, event: PlayOutEvent) {
        self.emitted.lock().push(event.clone());
        let listeners: Vec<EventListener> = self
            .listeners
            .lock()
            .iter()
            .map(|(_, l)| l.clone())
            .collect();
        for listener in listeners {
            listener(&event);
        }
        if let Some(forward) = &self.forward {
            forward(&event);
        }
    }

    fn on_any(&self, listener: EventListener) -> Unsubscribe {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        self.listeners.lock().push((id, listener));
        let listeners = Arc::clone(&self.listeners);
        Box::new(move || listeners.lock().retain(|(i, _)| *i != id))
    }
}

// --- image cache ------------------------------------------------------------------------------------------------

/// A media cache that "has" the remote images whose address ends with one of the given texts.
pub struct TestImageCache {
    has: Vec<String>,
    asked: Mutex<Vec<String>>,
    before_answer: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl TestImageCache {
    pub fn new(has: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            has: has.iter().map(|h| h.to_string()).collect(),
            asked: Mutex::new(Vec::new()),
            before_answer: Mutex::new(None),
        })
    }

    /// The addresses asked for, in order.
    pub fn asked(&self) -> Vec<String> {
        self.asked.lock().clone()
    }

    /// Run `hook` before each answer (something else happening during the download).
    pub fn before_answer(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.before_answer.lock() = Some(Arc::new(hook));
    }
}

#[async_trait]
impl ImageCache for TestImageCache {
    async fn import_remote(
        &self,
        game_id: &str,
        kind: MediaKind,
        url: &str,
    ) -> anyhow::Result<Option<String>> {
        self.asked.lock().push(url.to_string());
        tokio::task::yield_now().await;
        let hook = self.before_answer.lock().clone();
        if let Some(hook) = hook {
            hook();
        }
        Ok(self
            .has
            .iter()
            .any(|h| url.ends_with(h.as_str()))
            .then(|| format!("media://cache/{game_id}/{}.png", kind.as_str())))
    }
}

// --- emulation --------------------------------------------------------------------------------------------------

/// A system catalog of the given systems; its ROM scan finds nothing and names the folder it was given.
pub struct TestCatalog {
    systems: Vec<SystemDefinition>,
    games: Mutex<Vec<playout_shared::types::ScannedGame>>,
}

impl TestCatalog {
    pub fn new(systems: Vec<SystemDefinition>) -> Arc<Self> {
        Arc::new(Self {
            systems,
            games: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl SharedEmulation for TestCatalog {
    fn systems(&self) -> Vec<SystemDefinition> {
        self.systems.clone()
    }

    fn find_system(&self, id: &str) -> Option<SystemDefinition> {
        self.systems.iter().find(|s| s.id == id).cloned()
    }

    fn find_system_for_folder(&self, folder_name: &str) -> Option<SystemDefinition> {
        let name = folder_name.to_lowercase();
        self.systems
            .iter()
            .find(|s| {
                s.id.to_lowercase() == name
                    || s.aliases
                        .as_ref()
                        .is_some_and(|a| a.iter().any(|a| a.to_lowercase() == name))
            })
            .cloned()
    }

    fn platforms_for_systems(&self, _system_ids: &[String]) -> Vec<Platform> {
        Vec::new()
    }

    async fn scan_rom_root(&self, roms_root: &str, _ctx: &ScanContext) -> anyhow::Result<RomScan> {
        Ok(RomScan {
            games: self.games.lock().clone(),
            unknown_folders: vec![roms_root.to_string()],
        })
    }

    async fn import_from_esde(
        &self,
        _games: &[Game],
        esde_home: Option<&str>,
        _roms_root: Option<&str>,
    ) -> anyhow::Result<EsdeImport> {
        Ok(EsdeImport {
            updates: Vec::new(),
            esde_home: esde_home.map(str::to_string),
            preferred_emulators: IndexMap::new(),
        })
    }
}

// --- scan and ratings -------------------------------------------------------------------------------------------

type NewGamesListener = Arc<dyn Fn(SourceId, &[String]) + Send + Sync>;

pub struct TestScan {
    runs: Mutex<Vec<Option<Vec<SourceId>>>>,
    listeners: Mutex<Vec<NewGamesListener>>,
    fail: Mutex<Option<String>>,
}

impl TestScan {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            runs: Mutex::new(Vec::new()),
            listeners: Mutex::new(Vec::new()),
            fail: Mutex::new(None),
        })
    }

    /// The scans run so far: the sources each one was asked for.
    pub fn runs(&self) -> Vec<Option<Vec<SourceId>>> {
        self.runs.lock().clone()
    }

    /// Make every later scan fail with `message`.
    pub fn fail_with(&self, message: &str) {
        *self.fail.lock() = Some(message.to_string());
    }

    /// What the scan service does after a scan that added games.
    pub fn fire_new_games(&self, source: SourceId, ids: &[&str]) {
        let ids: Vec<String> = ids.iter().map(|i| i.to_string()).collect();
        let listeners: Vec<NewGamesListener> = self.listeners.lock().clone();
        for listener in listeners {
            listener(source, &ids);
        }
    }
}

#[async_trait]
impl ScanAccess for TestScan {
    async fn run(&self, ids: Option<&[SourceId]>) -> anyhow::Result<ScanResult> {
        self.runs.lock().push(ids.map(<[SourceId]>::to_vec));
        if let Some(message) = self.fail.lock().clone() {
            anyhow::bail!(message);
        }
        Ok(ScanResult {
            added: ids.map_or(0, |i| i.len() as i64),
            ..Default::default()
        })
    }

    fn on_new_games(&self, listener: NewGamesListener) -> Unsubscribe {
        self.listeners.lock().push(listener);
        Box::new(|| {})
    }
}

#[derive(Default)]
pub struct TestRatings {
    kicks: AtomicUsize,
    trims: AtomicUsize,
}

impl TestRatings {
    pub fn kicks(&self) -> usize {
        self.kicks.load(Ordering::SeqCst)
    }

    pub fn trims(&self) -> usize {
        self.trims.load(Ordering::SeqCst)
    }
}

impl RatingsAccess for TestRatings {
    fn kick(&self) {
        self.kicks.fetch_add(1, Ordering::SeqCst);
    }

    fn trim(&self) {
        self.trims.fetch_add(1, Ordering::SeqCst);
    }
}

// --- the shared handlers ----------------------------------------------------------------------------------------

/// The few shared handlers the Android overrides call; `TestApi` (test_api.rs, generated) is the whole API over
/// them, every other method an error.
pub struct TestHandlers {
    pub library: Arc<TestLibrary>,
    pub settings: Arc<TestSettings>,
    pub scan: Arc<TestScan>,
}

impl TestHandlers {
    pub async fn get_game(&self, id: &str) -> ApiResult<Option<LibraryGame>> {
        Ok(self.library.get_game(id))
    }

    pub async fn get_app_info(&self) -> ApiResult<AppInfo> {
        Ok(AppInfo {
            name: "PlayOut".to_string(),
            version: "1.2.3".to_string(),
            user_data_path: "/userdata".to_string(),
            documents_path: "/documents".to_string(),
            is_packaged: true,
            platform: "win32".to_string(),
        })
    }

    pub async fn scan_sources(&self, ids: Option<&[SourceId]>) -> ApiResult<ScanResult> {
        Ok(self.scan.run(ids).await?)
    }

    pub async fn get_settings(&self) -> ApiResult<Settings> {
        Ok(self.settings.get())
    }
}

/// The error of the shared handlers the stand-in does not answer.
pub fn not_answered<T>(method: &str) -> ApiResult<T> {
    Err(ApiError::new(format!(
        "{method} is not answered by the test stand-in"
    )))
}

pub use super::test_api::TestApi;

// --- the shared backend -----------------------------------------------------------------------------------------

/// The shared services of `start()`, in memory.
pub struct TestShared {
    pub settings: Arc<TestSettings>,
    pub library: Arc<TestLibrary>,
    pub image_cache: Arc<TestImageCache>,
    pub scan: Arc<TestScan>,
    pub ratings: Arc<TestRatings>,
    systems: Vec<SystemDefinition>,
    events: Mutex<Option<Arc<TestEvents>>>,
    services: Mutex<Option<AndroidServices>>,
    opened: Mutex<Vec<String>>,
    languages: Mutex<Vec<String>>,
    catalogs: Mutex<Vec<(String, String)>>,
    flushes: AtomicUsize,
    fail_open: Mutex<Option<String>>,
}

impl TestShared {
    pub fn new(games: Vec<Game>, systems: Vec<SystemDefinition>) -> Arc<Self> {
        Arc::new(Self {
            settings: TestSettings::new(),
            library: TestLibrary::new(games),
            image_cache: TestImageCache::new(&[]),
            scan: TestScan::new(),
            ratings: Arc::new(TestRatings::default()),
            systems,
            events: Mutex::new(None),
            services: Mutex::new(None),
            opened: Mutex::new(Vec::new()),
            languages: Mutex::new(Vec::new()),
            catalogs: Mutex::new(Vec::new()),
            flushes: AtomicUsize::new(0),
            fail_open: Mutex::new(None),
        })
    }

    /// Make the stores fail to open with `message`.
    pub fn fail_open_with(&self, message: &str) {
        *self.fail_open.lock() = Some(message.to_string());
    }

    /// The services' event bus (once the library was started).
    pub fn events(&self) -> Arc<TestEvents> {
        self.events.lock().clone().expect("the library was started")
    }

    /// What the handlers were made over (once the backend is up).
    pub fn services(&self) -> AndroidServices {
        self.services
            .lock()
            .clone()
            .expect("the handlers were made")
    }

    /// The user data folders the stores were opened in.
    pub fn opened(&self) -> Vec<String> {
        self.opened.lock().clone()
    }

    /// Every language the services were told to write in, in order.
    pub fn languages(&self) -> Vec<String> {
        self.languages.lock().clone()
    }

    /// The catalogs made: (source name, resources folder).
    pub fn catalogs(&self) -> Vec<(String, String)> {
        self.catalogs.lock().clone()
    }

    pub fn flushes(&self) -> usize {
        self.flushes.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl SharedBackend for TestShared {
    async fn open_stores(&self, user_data: &str) -> anyhow::Result<Arc<dyn SettingsAccess>> {
        if let Some(message) = self.fail_open.lock().clone() {
            anyhow::bail!(message);
        }
        self.opened.lock().push(user_data.to_string());
        Ok(self.settings.clone())
    }

    fn set_main_language(&self, language: &str) {
        self.languages.lock().push(language.to_string());
    }

    async fn start_library(
        &self,
        _user_data: &str,
        _app_version: &str,
        emit: EmitEvent,
    ) -> anyhow::Result<SharedLibrary> {
        let events = TestEvents::forwarding(emit);
        *self.events.lock() = Some(events.clone());
        Ok(SharedLibrary {
            events,
            library: self.library.clone(),
            image_cache: self.image_cache.clone(),
        })
    }

    fn emulation(
        &self,
        systems_text: &str,
        source: &str,
        resources_dir: &str,
    ) -> anyhow::Result<Arc<dyn SharedEmulation>> {
        anyhow::ensure!(
            systems_text.contains("\"systems\""),
            "{source} is not a system catalog"
        );
        self.catalogs
            .lock()
            .push((source.to_string(), resources_dir.to_string()));
        Ok(TestCatalog::new(self.systems.clone()))
    }

    async fn finish(&self, services: AndroidServices) -> anyhow::Result<SharedHandlers> {
        *self.services.lock() = Some(services);
        Ok(SharedHandlers {
            handlers: Arc::new(TestApi {
                inner: TestHandlers {
                    library: self.library.clone(),
                    settings: self.settings.clone(),
                    scan: self.scan.clone(),
                },
            }),
            scan: self.scan.clone(),
            ratings: self.ratings.clone(),
        })
    }

    async fn flush_stores(&self) {
        self.flushes.fetch_add(1, Ordering::SeqCst);
    }
}

// Keep the trait in scope for the generated stand-in (test_api.rs) and the tests that call the base directly.
#[allow(dead_code)]
fn _is_an_api(api: Arc<TestApi>) -> Arc<dyn PlayOutApi> {
    api
}
