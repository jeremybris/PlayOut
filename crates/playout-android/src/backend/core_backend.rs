// PlayOut's shared services on Android: `SharedBackend` (shared.rs) over playout-core. index.ts constructed them itself
// from `../../../src/main/**`; the order it did that in is `start()` (mod.rs), which calls the methods below, and the
// arguments it gave each service are here.
//
// The traits of shared.rs are implemented on playout-core's own types: each method is the type's method of the same
// name.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Context as _};
use async_trait::async_trait;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_core::emulation::esde_import::{import_from_esde, EsdeImportOptions};
use playout_core::emulation::rom_scanner::{load_mame_assets, scan_rom_root, RomScanOptions};
use playout_core::emulation::systems::{parse_system_catalog, SystemCatalog};
use playout_core::events::EventBus;
use playout_core::game_database::service::{GameDatabaseDeps, GameDatabaseService, GameDbFetch};
use playout_core::ipc::handlers::{create_handlers, AppServices};
use playout_core::logger::{create_logger, Logger};
use playout_core::media_protocol::{create_media_handler, MediaProtocolHandler};
use playout_core::metadata_cloud::github::Fetch as MetadataCloudFetch;
use playout_core::metadata_cloud::service::{MetadataCloudDeps, MetadataCloudService};
use playout_core::metadata_edits::cloud_overlay::MetadataCloudOverlay;
use playout_core::providers::rom::{create_rom_provider, RomProviderDeps};
use playout_core::providers::types::{GameProvider, ProviderRegistry};
use playout_core::recomp::http_cache::Fetch as HttpFetch;
use playout_core::scrapers::gmr::{create_gmr_source, GmrSourceDeps};
use playout_core::scrapers::image_cache::{
    create_image_cache, CreateImageCacheDeps, ImageCache as CoreImageCache,
};
use playout_core::scrapers::metadata_service::{create_metadata_service, MetadataServiceOptions};
use playout_core::scrapers::review_scores::{
    create_review_scores, ReviewScoresDeps, ReviewScoresService, SteamReviewsFn,
};
use playout_core::scrapers::types::MetadataDeps;
use playout_core::services::library_service::{self, LibraryService};
use playout_core::services::scan_service::{create_scan_service, ScanDeps, ScanService};
use playout_core::store::library_store::LibraryStore;
use playout_core::store::sessions_store::SessionsStore;
use playout_core::store::settings_store::SettingsStore;
use playout_shared::api::EventListener;
use playout_shared::types::{
    Game, GameUserPatch, MediaKind, Platform, PlayOutEvent, RatingsProgress, ScanResult, Settings,
    SettingsPatch, SourceId, SystemDefinition,
};
use tracing::warn;

use super::core_host::PlainStorage;
use super::native::Unsubscribe;
use super::shared::{
    ActiveSession, AndroidServices, EmitEvent, EsdeImport, EsdeImportUpdate, Events, ImageCache,
    LibraryAccess, RatingsAccess, RomScan, ScanAccess, ScanContext, SettingsAccess, SharedBackend,
    SharedEmulation, SharedHandlers, SharedLibrary,
};

// --- the shared services, as the Android backend names them -----------------------------------------------------

impl SettingsAccess for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }

    fn update(&self, patch: SettingsPatch) -> Settings {
        SettingsStore::update(self, patch)
    }

    fn mutate(&self, mutator: &mut dyn FnMut(&mut Settings)) -> Settings {
        SettingsStore::mutate(self, |settings| mutator(settings))
    }

    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe {
        SettingsStore::on_change(self, move |settings| listener(settings))
    }
}

impl LibraryAccess for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }

    fn require_game(&self, id: &str) -> anyhow::Result<Game> {
        LibraryService::require_game(self, id)
    }

    fn get_game_view(&self, id: &str) -> Option<Game> {
        LibraryService::get_game_view(self, id)
    }

    fn update_game(&self, id: &str, patch: GameUserPatch) -> anyhow::Result<Game> {
        LibraryService::update_game(self, id, patch, None)
    }

    fn remove_game(&self, id: &str) {
        LibraryService::remove_game(self, id)
    }

    fn set_media(&self, id: &str, kind: MediaKind, url: Option<&str>) -> Option<Game> {
        LibraryService::set_media(self, id, kind, url)
    }

    fn register_platforms(&self, platforms: &[Platform]) {
        LibraryService::register_platforms(self, platforms)
    }

    fn begin_session(&self, game_id: &str) -> ActiveSession {
        let session = LibraryService::begin_session(self, game_id);
        ActiveSession {
            session_id: session.session_id,
            game_id: session.game_id,
            started_at: session.started_at,
        }
    }

    fn end_session(&self, active: &ActiveSession, minutes: Option<i64>) {
        let active = library_service::ActiveSession {
            session_id: active.session_id.clone(),
            game_id: active.game_id.clone(),
            started_at: active.started_at.clone(),
        };
        LibraryService::end_session(self, &active, minutes)
    }
}

impl Events for EventBus {
    fn emit(&self, event: PlayOutEvent) {
        EventBus::emit(self, event)
    }

    fn on_any(&self, listener: EventListener) -> Unsubscribe {
        EventBus::on_any(self, listener)
    }
}

#[async_trait]
impl ImageCache for CoreImageCache {
    async fn import_remote(
        &self,
        game_id: &str,
        kind: MediaKind,
        url: &str,
    ) -> anyhow::Result<Option<String>> {
        Ok(CoreImageCache::import_remote(self, game_id, kind, url, None, None).await)
    }
}

#[async_trait]
impl ScanAccess for ScanService {
    async fn run(&self, ids: Option<&[SourceId]>) -> anyhow::Result<ScanResult> {
        ScanService::run(self, ids.map(<[SourceId]>::to_vec), None).await
    }

    fn on_new_games(
        &self,
        listener: Arc<dyn Fn(SourceId, &[String]) + Send + Sync>,
    ) -> Unsubscribe {
        ScanService::on_new_games(self, move |source, game_ids| listener(source, game_ids))
    }
}

impl RatingsAccess for ReviewScoresService {
    fn kick(&self) {
        ReviewScoresService::kick(self)
    }

    fn trim(&self) {
        ReviewScoresService::trim(self)
    }
}

/// The parts of main/emulation Android shares with Windows, over Android's own systems.json.
struct CoreEmulation {
    catalog: Arc<SystemCatalog>,
    arcade_assets: Arc<HashSet<String>>,
    log: Logger,
}

#[async_trait]
impl SharedEmulation for CoreEmulation {
    fn systems(&self) -> Vec<SystemDefinition> {
        self.catalog.systems.clone()
    }

    fn find_system(&self, id: &str) -> Option<SystemDefinition> {
        self.catalog.find_system(id).cloned()
    }

    fn find_system_for_folder(&self, folder_name: &str) -> Option<SystemDefinition> {
        self.catalog.find_system_for_folder(folder_name).cloned()
    }

    fn platforms_for_systems(&self, system_ids: &[String]) -> Vec<Platform> {
        self.catalog.platforms_for_systems(system_ids)
    }

    async fn scan_rom_root(&self, roms_root: &str, ctx: &ScanContext) -> anyhow::Result<RomScan> {
        let catalog = Arc::clone(&self.catalog);
        let progress = Arc::clone(&ctx.progress);
        let found = scan_rom_root(RomScanOptions {
            roms_root: PathBuf::from(roms_root),
            find_system_for_folder: Arc::new(move |folder: &str| {
                catalog.find_system_for_folder(folder).cloned()
            }),
            log: self.log.clone(),
            progress: Some(Arc::new(move |found: usize, message: Option<&str>| {
                progress(i64::try_from(found).unwrap_or(i64::MAX), message)
            })),
            max_depth: None,
            arcade_assets: Some(Arc::clone(&self.arcade_assets)),
        })
        .await;
        Ok(RomScan {
            games: found.games,
            unknown_folders: found.unknown_folders,
        })
    }

    async fn import_from_esde(
        &self,
        games: &[Game],
        esde_home: Option<&str>,
        roms_root: Option<&str>,
    ) -> anyhow::Result<EsdeImport> {
        let read = import_from_esde(EsdeImportOptions {
            games: games.to_vec(),
            systems: Some(self.catalog.systems.clone()),
            esde_home: esde_home.map(str::to_string),
            roms_root: roms_root.map(str::to_string),
            log: self.log.clone(),
        })
        .await;
        Ok(EsdeImport {
            updates: read
                .updates
                .into_iter()
                .map(|update| EsdeImportUpdate {
                    game_id: update.game_id,
                    title: update.title,
                    metadata: update.metadata,
                    local_media: update.local_media,
                    favorite: update.favorite,
                    hidden: update.hidden,
                    play_count: update.play_count,
                    playtime_minutes: update.playtime_minutes,
                    last_played: update.last_played,
                    emulator_id: update.emulator_id,
                })
                .collect(),
            esde_home: read.esde_home,
            preferred_emulators: read.preferred_emulators,
        })
    }
}

// --- the backend ------------------------------------------------------------------------------------------------

/// The network of the services that have a seam for it, for tests: `None` (the default) is the service's own.
#[derive(Clone, Default)]
pub struct CoreOptions {
    pub metadata_cloud_fetch: Option<MetadataCloudFetch>,
    pub game_database_fetch: Option<GameDbFetch>,
    pub gmr_fetch: Option<HttpFetch>,
    pub steam_reviews: Option<SteamReviewsFn>,
    pub metadata: MetadataServiceOptions,
}

#[derive(Clone)]
struct Stores {
    settings: Arc<SettingsStore>,
    library: Arc<LibraryStore>,
    sessions: Arc<SessionsStore>,
}

#[derive(Clone)]
struct Library {
    user_data: PathBuf,
    events: Arc<EventBus>,
    library: Arc<LibraryService>,
    image_cache: Arc<CoreImageCache>,
    metadata_cloud: Arc<MetadataCloudService>,
    game_database: Arc<GameDatabaseService>,
}

/// PlayOut's shared services, made as `start()` (mod.rs) asks for them, once per app.
///
/// playout-core reads and writes its files with `std::fs`: the bridge the backend runs over has to keep `fs.*` on the
/// same disk (`shell::local::create_local_native`, or the shell's own files on a device). The program's host must be
/// an `AndroidHost` before the first call (`crate::boot_with_core` sees to both).
#[derive(Default)]
pub struct CoreShared {
    options: CoreOptions,
    stores: Mutex<Option<Stores>>,
    library: Mutex<Option<Library>>,
    /// `<filesDir>/resources/systems`.
    resources_dir: Mutex<Option<PathBuf>>,
}

/// What a step of `start()` needs of an earlier one.
fn made<T: Clone>(slot: &Mutex<Option<T>>, what: &str) -> anyhow::Result<T> {
    slot.lock()
        .clone()
        .ok_or_else(|| anyhow!("the Android backend was started out of order: no {what} yet"))
}

impl CoreShared {
    pub fn new() -> Arc<Self> {
        Self::with_options(CoreOptions::default())
    }

    pub fn with_options(options: CoreOptions) -> Arc<Self> {
        Arc::new(Self {
            options,
            ..Default::default()
        })
    }

    /// Answers the UI's requests for `media://cache/<game>/<file>` (covers, heroes, screenshots) from the media
    /// cache, as the desktop build's handler does. MainActivity.java's `shouldInterceptRequest` served those files in
    /// the TypeScript build. "Not found" while the library is not started yet.
    pub fn media_handler(self: &Arc<Self>) -> MediaProtocolHandler {
        let shared = Arc::clone(self);
        create_media_handler(
            move |url_path: &str| -> Option<PathBuf> {
                let cache = Arc::clone(&shared.library.lock().as_ref()?.image_cache);
                cache.resolve(url_path)
            },
            None,
        )
    }
}

#[async_trait]
impl SharedBackend for CoreShared {
    async fn open_stores(&self, user_data: &str) -> anyhow::Result<Arc<dyn SettingsAccess>> {
        let user_data = PathBuf::from(user_data);
        let stores = Stores {
            settings: Arc::new(SettingsStore::new(user_data.join("settings.json"))),
            library: Arc::new(LibraryStore::new(user_data.join("library.json"))),
            sessions: Arc::new(SessionsStore::new(user_data.join("sessions.json"))),
        };
        let (settings, library, sessions) = tokio::join!(
            stores.settings.load(),
            stores.library.load(),
            stores.sessions.load()
        );
        settings.context("settings.json could not be read")?;
        library.context("library.json could not be read")?;
        sessions.context("sessions.json could not be read")?;
        let settings = Arc::clone(&stores.settings);
        *self.stores.lock() = Some(stores);
        Ok(settings)
    }

    fn set_main_language(&self, language: &str) {
        playout_core::i18n::set_main_language(language);
    }

    async fn start_library(
        &self,
        user_data: &str,
        app_version: &str,
        emit: EmitEvent,
    ) -> anyhow::Result<SharedLibrary> {
        let stores = made(&self.stores, "stores")?;
        let user_data = PathBuf::from(user_data);
        let events = Arc::new(EventBus::with_broadcast(move |_channel, event| emit(event)));
        let library = Arc::new(LibraryService::new(
            stores.library,
            stores.sessions,
            Arc::clone(&events),
        ));
        let overlay = Arc::new(MetadataCloudOverlay::new());
        library.set_cloud_overlay(Arc::clone(&overlay));
        let metadata_cloud = Arc::new(MetadataCloudService::new(MetadataCloudDeps {
            dir: user_data.join("metadata-cloud"),
            overlay,
            library: library.clone(),
            events: Arc::clone(&events),
            log: create_logger("metadata-cloud"),
            app_version: app_version.to_string(),
            fetch: self.options.metadata_cloud_fetch.clone(),
            crypto: Some(Arc::new(PlainStorage)),
            now: None,
            all_json_url: None,
            debounce_ms: None,
        }));
        tokio::spawn({
            let metadata_cloud = Arc::clone(&metadata_cloud);
            async move {
                if let Err(err) = metadata_cloud.start().await {
                    warn!("metadata cloud: could not start: {err:#}");
                }
            }
        });
        let game_database = Arc::new(GameDatabaseService::new(GameDatabaseDeps {
            dir: user_data.join("game-database"),
            library: library.clone(),
            settings: stores.settings,
            relay: metadata_cloud.clone(),
            app_version: app_version.to_string(),
            log: create_logger("game-database"),
            fetch: self.options.game_database_fetch.clone(),
            now: None,
            raw_base: None,
            debounce_ms: None,
            lookup_timeout_ms: None,
        }));
        tokio::spawn({
            let game_database = Arc::clone(&game_database);
            async move {
                if let Err(err) = game_database.start().await {
                    warn!("game database: could not start: {err:#}");
                }
            }
        });
        let image_cache = Arc::new(create_image_cache(CreateImageCacheDeps {
            dir: user_data.join("media"),
            log: create_logger("image-cache"),
        }));
        *self.library.lock() = Some(Library {
            user_data,
            events: Arc::clone(&events),
            library: Arc::clone(&library),
            image_cache: Arc::clone(&image_cache),
            metadata_cloud,
            game_database,
        });
        Ok(SharedLibrary {
            events,
            library,
            image_cache,
        })
    }

    fn emulation(
        &self,
        systems_text: &str,
        source: &str,
        resources_dir: &str,
    ) -> anyhow::Result<Arc<dyn SharedEmulation>> {
        let resources_dir = PathBuf::from(resources_dir);
        let catalog = parse_system_catalog(systems_text, Some(source))?;
        let arcade_assets = load_mame_assets(resources_dir.join("mame-assets.json"))?;
        *self.resources_dir.lock() = Some(resources_dir);
        Ok(Arc::new(CoreEmulation {
            catalog: Arc::new(catalog),
            arcade_assets: Arc::new(arcade_assets),
            log: create_logger("emulation"),
        }))
    }

    async fn finish(&self, services: AndroidServices) -> anyhow::Result<SharedHandlers> {
        let settings = made(&self.stores, "stores")?.settings;
        let Library {
            user_data,
            events,
            library,
            image_cache,
            metadata_cloud,
            game_database,
        } = made(&self.library, "library")?;
        let resources_dir = made(&self.resources_dir, "system catalog")?;

        let rom = Arc::new(create_rom_provider(RomProviderDeps {
            emulation: services.emulation.clone(),
            log: create_logger("providers"),
        }));
        let all: Vec<Arc<dyn GameProvider>> = vec![services.apps.clone(), rom.clone()];
        let providers = Arc::new(ProviderRegistry::new(all, services.apps.clone(), rom));

        let metadata = Arc::new(create_metadata_service(
            MetadataDeps {
                settings: settings.clone(),
                library: library.clone(),
                image_cache: image_cache.clone(),
                events: events.clone(),
                resources_dir: resources_dir.clone(),
                log: create_logger("metadata"),
                game_database: Some(game_database),
            },
            self.options.metadata.clone(),
        ));
        // Review scores in the background: ROM games take Game Mag Ratings' Final Score, IGDB's rating as the backup
        // (while its credentials are set). start() kicks the passes.
        let ratings = Arc::new(create_review_scores(ReviewScoresDeps {
            library: library.clone(),
            settings: settings.clone(),
            log: create_logger("review-scores"),
            on_progress: Some({
                let events = events.clone();
                Arc::new(move |progress: RatingsProgress| {
                    events.emit(PlayOutEvent::RatingsProgress(progress))
                })
            }),
            state_file: Some(user_data.join("review-scores.json")),
            gmr: Some(Arc::new(create_gmr_source(GmrSourceDeps {
                dir: user_data.join("gmr-cache"),
                log: create_logger("gmr"),
                now: None,
                fetch: self.options.gmr_fetch.clone(),
            }))),
            steam_reviews: self.options.steam_reviews.clone(),
            query: None,
            is_configured: None,
            login_rejected: None,
            now: None,
            sleep: None,
        }));
        let scan = Arc::new(create_scan_service(ScanDeps {
            providers: providers.clone(),
            library: library.clone(),
            settings: settings.clone(),
            events: events.clone(),
            metadata: metadata.clone(),
            resources_dir,
            log: create_logger("scan"),
            is_directory: None,
        }));

        let unsupported = Arc::clone(&services.unsupported);
        let show_touch_keyboard = Arc::clone(&services.show_touch_keyboard);
        let handlers = create_handlers(AppServices {
            // Android's own answers (mod.rs) stand in front of the handlers that would use it.
            emulation_move: None,
            settings,
            library,
            providers,
            scan: scan.clone(),
            emulation: services.emulation,
            emulator_setup: Arc::new(unsupported.emulator_setup.clone()),
            launcher: services.launcher,
            metadata,
            image_cache,
            steam_screenshots: Arc::new(unsupported.steam_screenshots.clone()),
            system: services.system,
            accounts: Arc::new(unsupported.accounts.clone()),
            achievements: Arc::new(unsupported.achievements.clone()),
            install_sizes: Arc::new(unsupported.install_sizes.clone()),
            installs: Arc::new(unsupported.installs.clone()),
            updates: Arc::new(unsupported.updates.clone()),
            peer_party: Arc::new(unsupported.peer_party.clone()),
            peer_party_overlay: Arc::new(unsupported.peer_party_overlay.clone()),
            convert: Arc::new(unsupported.convert.clone()),
            recomp: Arc::new(unsupported.recomp.clone()),
            pc_saves: Arc::new(unsupported.pc_saves.clone()),
            vr_mods: Arc::new(unsupported.vr_mods.clone()),
            streaming: Arc::new(unsupported.streaming.clone()),
            local_delete: Arc::new(unsupported.local_delete.clone()),
            steam_dlc: Arc::new(unsupported.steam_dlc.clone()),
            upgrades: Arc::new(unsupported.upgrades.clone()),
            storage_drives: {
                let unsupported = Arc::clone(&unsupported);
                Arc::new(move || {
                    let unsupported = Arc::clone(&unsupported);
                    async move { unsupported.storage_drives().await }.boxed()
                })
            },
            ps3_updates: Arc::new(unsupported.ps3_updates.clone()),
            metadata_cloud,
            controller_wake: Arc::new(unsupported.controller_wake.clone()),
            overlay: Arc::new(unsupported.overlay.clone()),
            friends: Arc::new(unsupported.friends.clone()),
            web_viewer: Arc::new(unsupported.web_viewer.clone()),
            steam_tags: None,
            ratings: Some(ratings.clone()),
            events,
            log: create_logger("ipc"),
            window: services.window,
            exit_app: services.exit_app,
            window_park: None,
            // PORT-NOTE: the handler takes no error of it (TS: the rejected promise went to the screen, which showed
            // nothing either); a keyboard that did not come up is logged.
            show_touch_keyboard: Arc::new(move || {
                let shown = show_touch_keyboard();
                async move {
                    if let Err(err) = shown.await {
                        warn!("android: the keyboard could not be shown: {err:#}");
                    }
                }
                .boxed()
            }),
        });
        Ok(SharedHandlers {
            handlers: Arc::new(handlers),
            scan,
            ratings,
        })
    }

    async fn flush_stores(&self) {
        let Some(stores) = self.stores.lock().clone() else {
            return;
        };
        // A write that failed was logged by the store and stays pending.
        tokio::join!(
            stores.settings.try_flush(),
            stores.library.try_flush(),
            stores.sessions.try_flush()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::core_host::AndroidHost;
    use crate::backend::native::{NativeBridge, NativeError, NativeListener};
    use crate::backend::native_fake::{create_fake_native, FakeNative};
    use crate::backend::{create_android_api, AndroidApi, RESOURCES};
    use crate::shell::local::{create_local_native, LocalNative};
    use playout_core::host::{
        override_host, set_host, HostOverride, ProtocolBody, ProtocolHandler, ProtocolRequest,
    };
    use playout_core::scrapers::cover_lane::LocalArtLookup;
    use playout_core::scrapers::types::{ArtCandidates, ArtIds};
    use playout_shared::api::{
        AddManualGameInput, ChooseFileOptions, FileFilter, LaunchGameOptions, PlayOutApi,
    };
    use playout_shared::types::{
        ArtKind, LaunchErrorKind, ScrapersSettingsPatch, StoreSourceId, UpdateState,
    };
    use serde_json::{json, Value};
    use std::path::Path;
    use std::sync::Once;
    use std::time::Duration;
    use tempfile::TempDir;

    /// playout-core's logger would write to the log file of the PC's own PlayOut, and code on another thread would
    /// ask the default host for that PlayOut's folders: neither may happen in a test.
    fn keep_off_the_real_playout() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let _ = tracing::subscriber::set_global_default(
                tracing::subscriber::NoSubscriber::default(),
            );
            let native = create_fake_native();
            answer_folders(&native, &std::env::temp_dir().join("playout-android-tests"));
            set_host(AndroidHost::new(native).unwrap());
        });
    }

    /// The device's folders, below `root`.
    fn answer_folders(native: &FakeNative, root: &Path) {
        let mut info = native.call_sync("sys.info", vec![]).unwrap();
        info["filesDir"] = json!(slashed(&root.join("files")));
        info["cacheDir"] = json!(slashed(&root.join("cache")));
        info["externalDir"] = json!(slashed(&root.join("storage")));
        native.answer_with("sys.info", move |_| Ok(info.clone()));
    }

    fn slashed(path: &Path) -> String {
        path.to_string_lossy().replace('\\', "/")
    }

    /// The fake shell with its files on the real disk, where playout-core reads them. Everything else, the network
    /// too, is the fake's.
    struct DiskNative {
        files: Arc<LocalNative>,
        shell: Arc<FakeNative>,
    }

    #[async_trait]
    impl NativeBridge for DiskNative {
        async fn call(&self, method: &str, args: Vec<Value>) -> Result<Value, NativeError> {
            if method.starts_with("fs.") {
                self.files.call(method, args).await
            } else {
                self.shell.call(method, args).await
            }
        }

        fn call_sync(&self, method: &str, args: Vec<Value>) -> Result<Value, NativeError> {
            if method.starts_with("fs.") {
                self.files.call_sync(method, args)
            } else {
                self.shell.call_sync(method, args)
            }
        }

        fn on(&self, event: &str, listener: NativeListener) -> Unsubscribe {
            self.shell.on(event, listener)
        }

        fn real(&self) -> bool {
            false
        }
    }

    struct NoLocalArt;

    #[async_trait]
    impl LocalArtLookup for NoLocalArt {
        async fn lookup(
            &self,
            _game: &Game,
            _ids: &ArtIds,
            _kinds: &[ArtKind],
        ) -> anyhow::Result<ArtCandidates> {
            Ok(ArtCandidates::default())
        }

        fn reset(&self) {}
    }

    /// playout-core with no network and nothing of this PC to read.
    fn offline() -> CoreOptions {
        CoreOptions {
            metadata_cloud_fetch: Some(Arc::new(|_| async { Err(anyhow!("offline")) }.boxed())),
            game_database_fetch: Some(Arc::new(|_| async { Err(anyhow!("offline")) }.boxed())),
            gmr_fetch: Some(Arc::new(|_| async { Err(anyhow!("offline")) }.boxed())),
            steam_reviews: Some(Arc::new(|_| async { Err(anyhow!("offline")) }.boxed())),
            metadata: MetadataServiceOptions {
                scrapers: Some(Vec::new()),
                hltb_lookup: Some(Arc::new(|_, _, _| async { Ok(None) }.boxed())),
                steam_current_players: Some(Arc::new(|_| async { Ok(None) }.boxed())),
                steam_peak_players: Some(Arc::new(|_| async { Ok(None) }.boxed())),
                steam_charts_players: Some(Arc::new(|_| async { None }.boxed())),
                resume_pending: Some(false),
                local_art: Some(Arc::new(NoLocalArt)),
                direct_sources: Some(Vec::new()),
                ..Default::default()
            },
        }
    }

    /// A device: its folders in a temp dir, the fake shell, and playout-core over both. The fields are dropped in
    /// order, the folder last.
    struct Device {
        api: Arc<AndroidApi>,
        shared: Arc<CoreShared>,
        shell: Arc<FakeNative>,
        _host: HostOverride,
        dir: TempDir,
    }

    impl Device {
        /// Puts a file on the device before PlayOut starts.
        fn write(dir: &Path, path: &str, text: &str) {
            let file = dir.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }

        async fn start(files: &[(&str, &str)]) -> Self {
            keep_off_the_real_playout();
            let dir = tempfile::tempdir().unwrap();
            for (path, text) in files {
                Self::write(dir.path(), path, text);
            }
            let shell = create_fake_native();
            answer_folders(&shell, dir.path());
            shell.answer_with("http.fetch", |_| {
                Err(NativeError::new("ENETUNREACH", "offline"))
            });
            let native: Arc<dyn NativeBridge> = Arc::new(DiskNative {
                files: create_local_native(shell.clone()),
                shell: shell.clone(),
            });
            let _host = override_host(AndroidHost::new(native.clone()).unwrap());
            let shared = CoreShared::with_options(offline());
            let api = create_android_api(native, shared.clone());
            api.backend().await.unwrap();
            Self {
                api,
                shared,
                shell,
                _host,
                dir,
            }
        }

        fn path(&self, path: &str) -> String {
            slashed(&self.dir.path().join(path))
        }

        fn json_of(&self, path: &str) -> Value {
            let text = std::fs::read_to_string(self.dir.path().join(path)).unwrap();
            serde_json::from_str(&text).unwrap()
        }
    }

    /// Waits (at most 10 s) for something the backend does in the background.
    async fn until(mut done: impl FnMut() -> bool) -> bool {
        for _ in 0..1000 {
            if done() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    const ROM: (&str, &str) = ("storage/ROMs/snes/Super Mario World (USA).sfc", "rom");

    #[tokio::test]
    async fn the_backend_starts_over_playout_core_and_keeps_its_files_in_the_app_s_folder() {
        let device = Device::start(&[ROM]).await;
        let info = device.api.get_app_info().await.unwrap();
        assert_eq!(info.platform, "android");
        assert_eq!(info.name, "PlayOut");
        assert!(info.is_packaged);
        assert_eq!(
            slashed(Path::new(&info.user_data_path)),
            device.path("files/userdata")
        );
        assert_eq!(
            slashed(Path::new(&info.documents_path)),
            device.path("storage/Documents")
        );

        // The first start found the ROM folder that was there.
        let settings = device.api.get_settings().await.unwrap();
        assert_eq!(
            settings.library.roms_root.as_deref(),
            Some(device.path("storage/ROMs").as_str())
        );
        assert_eq!(settings.library.emulation_dir, settings.library.roms_root);
        assert_eq!(settings.system.language, "en");
        assert!(settings.scrapers.auto_scrape);
        assert!(device
            .dir
            .path()
            .join("files")
            .join(RESOURCES)
            .join("mame-assets.json")
            .is_file());

        // A change is saved when PlayOut goes to the background, and is there at the next start.
        let changed = device
            .api
            .update_settings(SettingsPatch {
                scrapers: Some(ScrapersSettingsPatch {
                    auto_scrape: Some(false),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!changed.scrapers.auto_scrape);
        device.shell.emit("pause", json!({}));
        let saved = device.dir.path().join("files/userdata/settings.json");
        let off = || {
            std::fs::read_to_string(&saved)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .is_some_and(|saved| saved["scrapers"]["autoScrape"] == json!(false))
        };
        assert!(until(off).await);
        let user_data = device.path("files/userdata");
        let again = CoreShared::with_options(offline());
        let settings = again.open_stores(&user_data).await.unwrap();
        assert!(!settings.get().scrapers.auto_scrape);
    }

    #[tokio::test]
    async fn a_scan_brings_in_the_apps_and_the_roms() {
        let device = Device::start(&[ROM, ("storage/ROMs/not-a-system/readme.sfc", "x")]).await;
        let result = device.api.scan_sources(None).await.unwrap();
        assert_eq!(
            result.unknown_folders,
            Some(vec!["not-a-system".to_string()])
        );
        let sources: Vec<(SourceId, &str, i64)> = result
            .sources
            .iter()
            .map(|s| (s.id, s.name.as_str(), s.game_count))
            .collect();
        assert_eq!(
            sources,
            [
                (SourceId::Manual, "Android games", 8),
                (SourceId::Rom, "ROMs", 1)
            ]
        );

        let library = device.api.get_library().await.unwrap();
        let rom = library
            .games
            .iter()
            .find(|g| g.source == SourceId::Rom)
            .unwrap();
        assert_eq!(rom.platform_id, "snes");
        assert_eq!(rom.title, "Super Mario World");
        assert!(library.platforms.iter().any(|p| p.id == "android"));
        assert!(library.platforms.iter().any(|p| p.id == "snes"));

        // The apps that are no games are hidden a moment later; the ROM and the games stay.
        let backend = device.api.backend().await.unwrap();
        let shown = |api_library: &playout_shared::types::LibrarySnapshot| {
            api_library.games.iter().filter(|g| !g.hidden).count()
        };
        let expected = 1 + backend
            .apps
            .apps()
            .await
            .unwrap()
            .iter()
            .filter(|app| crate::backend::apps::shows_as_game(app))
            .count();
        assert!(expected < 9);
        let service = made(&device.shared.library, "library").unwrap().library;
        assert!(until(|| shown(&service.snapshot()) == expected).await);

        // The systems' screen counts them.
        let systems = device.api.get_systems().await.unwrap();
        let snes = systems.iter().find(|s| s.id == "snes").unwrap();
        assert_eq!(snes.game_count, 1);
        // RetroArch is one of the fake device's apps.
        assert!(!snes.available_emulators.is_empty());
    }

    #[tokio::test]
    async fn an_app_is_added_and_a_play_of_it_is_a_session() {
        let device = Device::start(&[]).await;
        let game = device
            .api
            .add_manual_game(AddManualGameInput {
                exe_path: "android-app://com.android.chrome".to_string(),
                title: Some("The web".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(game.title, "The web");
        assert_eq!(game.platform_id, "android");

        let started = device.api.launch_game(&game.id, None).await.unwrap();
        assert!(started.ok, "{started:?}");
        assert_eq!(
            device.shell.calls_of("apps.launch"),
            [[json!("com.android.chrome")]]
        );
        let running = device.api.get_running_game().await.unwrap().unwrap();
        assert_eq!(running.game_id, game.id);

        // The app came to the front, and PlayOut again.
        device.shell.emit("pause", json!({}));
        device.shell.emit("resume", json!({}));
        assert_eq!(device.api.get_running_game().await.unwrap(), None);
        let sessions = device.api.get_sessions(&game.id).await.unwrap();
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].ended_at.is_some());
        assert_eq!(sessions[0].minutes, 0);
        device.shared.flush_stores().await;
        let saved = device.json_of("files/userdata/sessions.json").to_string();
        assert!(saved.contains(&sessions[0].id), "{saved}");
        let saved = device.json_of("files/userdata/library.json").to_string();
        assert!(saved.contains("The web"), "{saved}");

        // An app that is not installed is not added.
        let refused = device
            .api
            .add_manual_game(AddManualGameInput {
                exe_path: "android-app://com.example.gone".to_string(),
                ..Default::default()
            })
            .await;
        assert_eq!(
            refused.unwrap_err().to_string(),
            "com.example.gone is not an installed app."
        );
    }

    /// On a device the shell's events come from Java's thread, which has no Tokio runtime.
    #[tokio::test]
    async fn a_session_that_ends_on_the_shell_s_thread_is_saved() {
        let device = Device::start(&[]).await;
        let game = device
            .api
            .add_manual_game(AddManualGameInput {
                exe_path: "android-app://com.android.chrome".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(device.api.launch_game(&game.id, None).await.unwrap().ok);
        let on_java_s_thread = |event: &'static str| {
            let shell = device.shell.clone();
            std::thread::spawn(move || shell.emit(event, json!({})))
                .join()
                .unwrap();
        };
        let file = device.dir.path().join("files/userdata/sessions.json");
        let saved = |text: &str| {
            std::fs::read_to_string(&file)
                .ok()
                .and_then(|json| serde_json::from_str::<Value>(&json).ok())
                .is_some_and(|json| json.to_string().contains(text))
        };

        on_java_s_thread("pause");
        assert!(until(|| saved(&game.id)).await);
        // The writes of the start are over: only the session's end can plan the next one.
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!saved("\"endedAt\":\""));

        on_java_s_thread("resume");
        assert_eq!(device.api.get_running_game().await.unwrap(), None);
        // Nobody flushes the stores here.
        assert!(until(|| saved("\"endedAt\":\"")).await);
    }

    #[tokio::test]
    async fn a_rom_starts_its_emulator_through_an_intent() {
        let device = Device::start(&[ROM]).await;
        device.api.scan_sources(None).await.unwrap();
        let library = device.api.get_library().await.unwrap();
        let rom = library
            .games
            .iter()
            .find(|g| g.source == SourceId::Rom)
            .unwrap();
        let started = device
            .api
            .launch_game(&rom.id, Some(LaunchGameOptions::default()))
            .await
            .unwrap();
        assert!(started.ok, "{started:?}");
        let intents = device.shell.calls_of("intent.start");
        assert_eq!(intents.len(), 1);
        let component = intents[0][0]["component"].as_str().unwrap_or("");
        assert!(component.starts_with("com.retroarch"), "{component}");

        // Its file is gone (the card was taken out): said, not started.
        std::fs::remove_file(device.dir.path().join(ROM.0)).unwrap();
        let missing = device.api.launch_game(&rom.id, None).await.unwrap();
        assert!(!missing.ok);
        assert_eq!(missing.error.unwrap().kind, LaunchErrorKind::FileMissing);
        assert_eq!(device.shell.calls_of("intent.start").len(), 1);
    }

    #[tokio::test]
    async fn the_es_de_gamelists_of_the_device_are_imported() {
        let gamelist = "<?xml version=\"1.0\"?>\n<gameList>\n\t<game>\n\t\t<path>./Super Mario World (USA).sfc</path>\n\t\t<name>Super Mario World</name>\n\t\t<desc>Dinosaur Land.</desc>\n\t\t<favorite>true</favorite>\n\t</game>\n</gameList>\n";
        let device =
            Device::start(&[ROM, ("storage/ES-DE/gamelists/snes/gamelist.xml", gamelist)]).await;
        // The first start found ES-DE's folder too.
        let settings = device.api.get_settings().await.unwrap();
        assert_eq!(
            settings.library.esde_home.as_deref(),
            Some(device.path("storage/ES-DE").as_str())
        );
        device.api.scan_sources(None).await.unwrap();
        device.api.import_esde().await.unwrap();
        let library = made(&device.shared.library, "library").unwrap().library;
        let rom = library
            .games()
            .into_iter()
            .find(|g| g.source == SourceId::Rom)
            .unwrap();
        assert_eq!(rom.metadata.description.as_deref(), Some("Dinosaur Land."));
        assert!(rom.favorite);
    }

    #[tokio::test]
    async fn the_windows_only_parts_answer_through_the_shared_handlers() {
        let device = Device::start(&[]).await;
        let api = &device.api;
        let accounts = api.get_accounts().await.unwrap();
        assert_eq!(accounts.len(), StoreSourceId::ALL.len());
        assert!(accounts.iter().all(|account| !account.supported));
        let refused = api.sign_in(StoreSourceId::Steam).await.unwrap_err();
        assert_eq!(
            refused.to_string(),
            "Store accounts is not available in PlayOut for Android."
        );
        assert_eq!(
            api.get_update_status().await.unwrap().state,
            UpdateState::Unsupported
        );
        assert!(api.get_remote_library().await.unwrap().games.is_empty());
        assert!(api.get_installs().await.unwrap().is_empty());
        assert!(!api.get_overlay_state().await.unwrap().open);
    }

    #[tokio::test]
    async fn the_system_and_the_pickers_are_android_s() {
        let device = Device::start(&[]).await;
        assert!(
            device
                .api
                .get_system_status()
                .await
                .unwrap()
                .network
                .connected
        );
        device.api.set_volume(40.0).await.unwrap();
        assert_eq!(device.shell.calls_of("sys.setVolume"), [[json!(40.0)]]);

        device
            .shell
            .answer_with("dialog.pickFile", |_| Ok(json!("/storage/cover.png")));
        let picked = device
            .api
            .choose_file(Some(ChooseFileOptions {
                title: Some("Cover".to_string()),
                filters: Some(vec![FileFilter {
                    name: "Images".to_string(),
                    extensions: vec!["png".to_string()],
                }]),
                default_path: None,
            }))
            .await
            .unwrap();
        assert_eq!(picked.as_deref(), Some("/storage/cover.png"));
        assert_eq!(
            device.shell.calls_of("dialog.pickFile"),
            [[json!("Cover"), json!(["png"])]]
        );
    }

    #[tokio::test]
    async fn events_of_the_services_reach_the_ui() {
        let device = Device::start(&[]).await;
        let names: Arc<Mutex<Vec<&'static str>>> = Arc::default();
        let _on = device.api.on({
            let names = names.clone();
            Arc::new(move |event: &PlayOutEvent| names.lock().push(event.name().as_str()))
        });
        device.api.scan_sources(None).await.unwrap();
        assert!(names.lock().contains(&"library:changed"));
        assert!(names.lock().contains(&"scan:progress"));
    }

    #[tokio::test]
    async fn a_step_out_of_order_is_an_error_not_a_panic() {
        keep_off_the_real_playout();
        let shared = CoreShared::with_options(offline());
        let started = shared
            .start_library("/nowhere", "1.0", Arc::new(|_| {}))
            .await;
        assert_eq!(
            started.err().unwrap().to_string(),
            "the Android backend was started out of order: no stores yet"
        );
        let early = shared
            .media_handler()
            .handle(ProtocolRequest::get("media://cache/x/cover.png"))
            .await;
        assert_eq!(early.status, 404);
        // Nothing is open: nothing to write.
        shared.flush_stores().await;

        // The bundled data files must be where the backend put them.
        let dir = tempfile::tempdir().unwrap();
        let missing = shared.emulation(
            crate::backend::emulation::SYSTEMS_TEXT,
            crate::backend::emulation::SYSTEMS_SOURCE,
            &slashed(dir.path()),
        );
        assert!(missing.is_err());
        let malformed = shared.emulation("{}", "android/systems.json", &slashed(dir.path()));
        assert!(malformed
            .err()
            .unwrap()
            .to_string()
            .starts_with("android/systems.json is malformed"));
    }

    #[tokio::test]
    async fn the_media_handler_serves_the_covers_and_nothing_else() {
        let device = Device::start(&[]).await;
        let cover = "files/userdata/media/manual_x/cover.png";
        Device::write(device.dir.path(), cover, "png");
        let media = device.shared.media_handler();
        let served = media
            .handle(ProtocolRequest::get("media://cache/manual_x/cover.png?v=1"))
            .await;
        assert_eq!(served.status, 200);
        assert_eq!(served.header("Content-Type"), Some("image/png"));
        assert_eq!(served.header("Content-Length"), Some("3"));
        let ProtocolBody::File { path, .. } = served.body else {
            panic!("a cover is sent from its file");
        };
        assert_eq!(std::fs::read_to_string(path).unwrap(), "png");

        for url in [
            "media://cache/manual_x/hero.png",
            "media://cache/%2E%2E/settings.json",
            "media://cache/..%2Fsettings.json",
        ] {
            let refused = media.handle(ProtocolRequest::get(url)).await;
            assert_eq!(refused.status, 404, "{url}");
        }
    }
}
