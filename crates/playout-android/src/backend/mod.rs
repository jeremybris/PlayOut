// PlayOut's backend on Android (android/web/backend/index.ts). On Windows the UI talks to the main process; on
// Android the same services run next to the UI, in the app's own process:
//
//   UI -> AndroidApi (this file) -> the shared handlers (unchanged) -> services
//
// The services that are plain logic over files and HTTP are PlayOut's own (stores, library, scan, ROM scanner,
// scrapers, image cache, game database), from playout-core: `SharedBackend` (shared.rs) names them, core_backend.rs
// makes them, core_services.rs hands them Android's services and core_host.rs is their host. The ones tied to
// Windows are replaced: installed games (apps.rs), emulators and launching (emulation.rs, launcher.rs), the system status
// (system.rs). Windows-only features answer "not there" (unsupported.rs) and the UI hides them.

pub mod api_impl;
pub mod apps;
pub mod box_art;
pub mod core_backend;
pub mod core_host;
pub mod core_services;
pub mod emulation;
pub mod launcher;
pub mod libretro_art;
pub mod native;
pub mod native_fake;
pub mod shared;
pub mod system;
pub mod unsupported;

#[cfg(test)]
mod test_api;
#[cfg(test)]
pub(crate) mod test_support;

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use futures::future::{BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;
use playout_shared::api::{ApiError, ApiResult, EventHub, EventListener, PlayOutApi};
use playout_shared::emulation_move::{
    EmulationFolderOffer, EmulationMoveMode, EmulationMovePlan, EmulationMoveProgress,
    EmulationMoveProgressPhase, EmulationMoveRequest, EmulationMoveRequestKind,
    EmulationMoveResult,
};
use playout_shared::i18n::resolve_language;
use playout_shared::types::{
    AppInfo, GameUserPatch, LibraryChangedReason, LibraryGame, LocalDeleteOptions, LocalDeletePlan,
    LocalDeletePlanKind, LocalDeleteResult, PlayOutEvent, ScanResult, SettingsPatch, SourceId,
    StorageDrive, SystemSettingsPatch,
};
use regex::Regex;
use serde_json::{json, Value};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use self::apps::{
    create_android_apps_provider, package_of, shows_as_game, AndroidAppsProvider,
    CreateAndroidAppsProviderOptions, ANDROID_PLATFORM,
};
use self::box_art::{create_box_art, BoxArt, CreateBoxArtOptions};
use self::emulation::{
    create_android_emulation, AndroidEmulationService, CreateAndroidEmulationOptions,
    SYSTEMS_SOURCE, SYSTEMS_TEXT,
};
use self::launcher::{create_android_launcher, AndroidLauncher, CreateAndroidLauncherOptions};
use self::native::{
    call_as, call_sync_as, NativeBridge, NativeDirEntry, NativeFileType, NativeInfo, NativeStat,
    NativeVolume, Unsubscribe,
};
use self::shared::{
    AndroidServices, EmitEvent, Events, LibraryAccess, SettingsAccess, SharedBackend,
};
use self::system::{create_android_system, AndroidSystem, CreateAndroidSystemOptions};
use self::unsupported::{unsupported_services, UnsupportedDeps};
use crate::js::{join, truthy};

/// Where the bundled data files are, under the app's private files folder.
// PORT-NOTE: TypeScript mounted the two files at the virtual path '/__resources__/systems' of its `fs` shim. The
// shared services read files with std::fs here, so the files are written to a real folder at start (below).
pub const RESOURCES: &str = "resources/systems";
/// ROM folders people already have on a phone or handheld, tried in this order on the first start.
pub const ROM_FOLDER_GUESSES: [&str; 6] = [
    "ROMs",
    "roms",
    "Roms",
    "Emulation/roms",
    "Emulation/ROMs",
    "RetroArch/roms",
];

const MAME_ASSETS: &str = include_str!("../../../../resources/systems/mame-assets.json");
const PLATFORM_IDS: &str = include_str!("../../../../resources/systems/platform-ids.json");

static OPENABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(https?|market|android-app):").expect("a valid pattern"));

/// The handlers' `window` service: Android has one full-screen activity and no window to hand out.
pub struct AndroidWindow {
    native: Arc<dyn NativeBridge>,
    runtime: Handle,
    fullscreen: AtomicBool,
}

impl AndroidWindow {
    /// There is no BrowserWindow.
    pub fn get(&self) -> Option<()> {
        None
    }

    pub fn set_fullscreen(&self, next: bool) {
        self.fullscreen.store(next, Ordering::SeqCst);
        fire(
            &self.runtime,
            &self.native,
            "sys.setFullscreen",
            vec![json!(next)],
        );
    }

    pub fn is_fullscreen(&self) -> bool {
        self.fullscreen.load(Ordering::SeqCst)
    }

    pub fn minimize(&self) {
        fire(&self.runtime, &self.native, "sys.minimize", vec![]);
    }

    pub fn restore(&self) {}

    pub fn focus(&self) {}
}

/// `void native.call(method, ...args)`: ask the shell and do not wait for the answer.
fn fire(runtime: &Handle, native: &Arc<dyn NativeBridge>, method: &'static str, args: Vec<Value>) {
    let native = Arc::clone(native);
    runtime.spawn(async move {
        if let Err(err) = native.call(method, args).await {
            warn!("android: {method} failed: {err}");
        }
    });
}

/// `clearTimeout(timer); timer = setTimeout(run, ms)`.
struct Debounce {
    runtime: Handle,
    timer: Mutex<Option<JoinHandle<()>>>,
}

impl Debounce {
    fn new(runtime: &Handle) -> Arc<Self> {
        Arc::new(Self {
            runtime: runtime.clone(),
            timer: Mutex::new(None),
        })
    }

    fn after<F>(&self, ms: u64, run: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let timer = self.runtime.spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            run.await;
        });
        if let Some(old) = self.timer.lock().replace(timer) {
            old.abort();
        }
    }
}

/// The running backend: the shared handlers (`base`) and Android's own answers over them (the methods below, the
/// `Object.assign(handlers, {...})` of index.ts).
pub struct AndroidBackend {
    /// `createHandlers(services)`: the shared handlers.
    pub base: Arc<dyn PlayOutApi>,
    native: Arc<dyn NativeBridge>,
    info: NativeInfo,
    settings: Arc<dyn SettingsAccess>,
    library: Arc<dyn LibraryAccess>,
    events: Arc<dyn Events>,
    /// The "All files access" page was opened in this run.
    storage_asked: AtomicBool,
    pub apps: Arc<AndroidAppsProvider>,
    pub emulation: Arc<AndroidEmulationService>,
    pub launcher: Arc<AndroidLauncher>,
    pub system: Arc<AndroidSystem>,
    pub box_art: Arc<BoxArt>,
    _subscriptions: Mutex<Vec<Unsubscribe>>,
}

async fn start(
    native: Arc<dyn NativeBridge>,
    shared: Arc<dyn SharedBackend>,
    emit: EmitEvent,
) -> anyhow::Result<Arc<AndroidBackend>> {
    let runtime = Handle::current();
    let info: NativeInfo = call_sync_as(&*native, "sys.info", vec![])?;
    let user_data = format!("{}/userdata", info.files_dir);
    let resources = format!("{}/{RESOURCES}", info.files_dir);
    native.call("fs.mkdir", vec![json!(resources)]).await?;
    for (name, text) in [
        ("mame-assets.json", MAME_ASSETS),
        ("platform-ids.json", PLATFORM_IDS),
    ] {
        native
            .call(
                "fs.writeFile",
                vec![json!(join(&resources, name)), json!(text), json!("utf8")],
            )
            .await?;
    }
    native.call("fs.mkdir", vec![json!(user_data)]).await?;
    let mut subscriptions: Vec<Unsubscribe> = Vec::new();

    // --- stores -------------------------------------------------------------------------------------------------
    let first_start = native
        .call("fs.stat", vec![json!(join(&user_data, "settings.json"))])
        .await
        .is_err();
    let settings = shared.open_stores(&user_data).await?;

    if settings.get().system.language.is_empty() {
        // PORT-NOTE: `info.locale || navigator.language`: there is no browser to ask second; without a locale
        // resolve_language answers its default.
        let language = resolve_language(Some(info.locale.as_str()).filter(|l| !l.is_empty()));
        settings.update(SettingsPatch {
            system: Some(SystemSettingsPatch {
                language: Some(language),
                ..Default::default()
            }),
            ..Default::default()
        });
    }
    shared.set_main_language(&settings.get().system.language);
    subscriptions.push(settings.on_change({
        let shared = Arc::clone(&shared);
        Arc::new(move |next| shared.set_main_language(&next.system.language))
    }));

    // The first start looks for a ROM folder that is already there; Windows-only automation stays off.
    if first_start {
        for guess in ROM_FOLDER_GUESSES {
            let path = format!("{}/{guess}", info.external_dir);
            let is_dir = call_as::<NativeStat>(&*native, "fs.stat", vec![json!(path)])
                .await
                .map(|s| s.type_ == NativeFileType::Dir)
                .unwrap_or(false);
            if !is_dir {
                continue;
            }
            settings.mutate(&mut |d| d.library.roms_root = Some(path.clone()));
            info!("android: ROM folder found at {path}");
            break;
        }
    }
    // Settings shows the ROM folder as "the Emulation folder" (the folder PlayOut reads): the two are one on
    // Android.
    let lib = settings.get().library;
    if truthy(lib.roms_root.as_deref()) && !truthy(lib.emulation_dir.as_deref()) {
        settings.mutate(&mut |d| d.library.emulation_dir = d.library.roms_root.clone());
    }
    if !truthy(settings.get().library.esde_home.as_deref()) {
        let esde = format!("{}/ES-DE", info.external_dir);
        if native.call("fs.stat", vec![json!(esde)]).await.is_ok() {
            settings.mutate(&mut |d| d.library.esde_home = Some(esde.clone()));
        }
    }

    // --- services -----------------------------------------------------------------------------------------------
    let lib = shared
        .start_library(&user_data, &info.version, emit)
        .await?;
    let (events, library, image_cache) = (lib.events, lib.library, lib.image_cache);

    let emulation = create_android_emulation(CreateAndroidEmulationOptions {
        native: Arc::clone(&native),
        settings: Arc::clone(&settings),
        catalog: shared.emulation(SYSTEMS_TEXT, SYSTEMS_SOURCE, &resources)?,
        info: info.clone(),
    });
    let apps = create_android_apps_provider(CreateAndroidAppsProviderOptions {
        native: Arc::clone(&native),
        library: Arc::clone(&library),
        media_temp_dir: join(&info.cache_dir, "app-art"),
    });
    library.register_platforms(&[ANDROID_PLATFORM.clone()]);

    let system = create_android_system(CreateAndroidSystemOptions {
        native: Arc::clone(&native),
    });
    let launcher = create_android_launcher(CreateAndroidLauncherOptions {
        native: Arc::clone(&native),
        library: Arc::clone(&library),
        emulation: Arc::clone(&emulation),
        events: Arc::clone(&events),
    });

    let settings_timer = Debounce::new(&runtime);
    subscriptions.push(settings.on_change({
        let (settings, events) = (Arc::clone(&settings), Arc::clone(&events));
        Arc::new(move |_| {
            let (settings, events) = (Arc::clone(&settings), Arc::clone(&events));
            settings_timer.after(100, async move {
                events.emit(PlayOutEvent::SettingsChanged(settings.get()));
            });
        })
    }));

    let services = AndroidServices {
        unsupported: Arc::new(unsupported_services(UnsupportedDeps {
            native: Arc::clone(&native),
            settings: Arc::clone(&settings),
            library: Arc::clone(&library),
            info: info.clone(),
        })),
        emulation: Arc::clone(&emulation),
        apps: Arc::clone(&apps),
        launcher: Arc::clone(&launcher),
        system: Arc::clone(&system),
        window: Arc::new(AndroidWindow {
            native: Arc::clone(&native),
            runtime: runtime.clone(),
            fullscreen: AtomicBool::new(true),
        }),
        exit_app: {
            let (native, runtime) = (Arc::clone(&native), runtime.clone());
            Arc::new(move || fire(&runtime, &native, "sys.exit", vec![]))
        },
        show_touch_keyboard: {
            let native = Arc::clone(&native);
            Arc::new(move || {
                let native = Arc::clone(&native);
                async move {
                    native.call("sys.showKeyboard", vec![]).await?;
                    Ok(())
                }
                .boxed()
            })
        },
    };

    let handlers = shared.finish(services).await?;
    let (base, scan, ratings) = (handlers.handlers, handlers.scan, handlers.ratings);

    // Review scores in the background: after the startup scan and whenever games arrive or get their titles.
    subscriptions.push(events.on_any({
        let ratings = Arc::clone(&ratings);
        Arc::new(move |event| {
            if let PlayOutEvent::LibraryChanged(change) = event {
                if !matches!(
                    change.reason,
                    LibraryChangedReason::Session | LibraryChangedReason::Remove
                ) {
                    ratings.kick();
                }
            }
        })
    }));

    // --- Android's own answers, over the shared handlers --------------------------------------------------------
    // Back from Android's "All files access" page: the ROM folder may be readable now.
    subscriptions.push(native.on("storage", {
        let (settings, scan, runtime) = (Arc::clone(&settings), Arc::clone(&scan), runtime.clone());
        Arc::new(move |_| {
            if truthy(settings.get().library.roms_root.as_deref()) {
                let scan = Arc::clone(&scan);
                runtime.spawn(async move {
                    if let Err(err) = scan.run(Some(&[SourceId::Rom])).await {
                        warn!("android: ROM rescan failed: {err:#}");
                    }
                });
            }
        })
    }));

    // --- start-up work, in the background -----------------------------------------------------------------------
    // Box art without an account (libretro thumbnails) for ROMs that have no cover: new ROMs as scans find them,
    // and everything still without one a little after the start (the scrapers, when signed in, go first).
    let box_art = create_box_art(CreateBoxArtOptions {
        native: Arc::clone(&native),
        library: Arc::clone(&library),
        image_cache,
        dir: user_data.clone(),
    });
    subscriptions.push(scan.on_new_games({
        let (box_art, apps, library, runtime) = (
            Arc::clone(&box_art),
            Arc::clone(&apps),
            Arc::clone(&library),
            runtime.clone(),
        );
        Arc::new(move |source, game_ids| {
            if source == SourceId::Rom {
                // The queue's worker runs on the backend's runtime, whichever thread the scan reports from.
                let _on_runtime = runtime.enter();
                box_art.queue(Some(game_ids));
                return;
            }
            // Android apps that are not games (a browser, a streaming app, an emulator) arrive hidden: the
            // library shows games, and Show hidden games + Unhide adds the apps the user wants beside them.
            let (apps, library, game_ids) =
                (Arc::clone(&apps), Arc::clone(&library), game_ids.to_vec());
            runtime.spawn(async move {
                let installed = match apps.apps().await {
                    Ok(installed) => installed,
                    Err(err) => {
                        warn!("android: the installed apps could not be read: {err}");
                        return;
                    }
                };
                let by_package: HashMap<&str, _> = installed
                    .iter()
                    .map(|a| (a.package_name.as_str(), a))
                    .collect();
                for id in game_ids {
                    let Some(game) = library.get_game(&id) else {
                        continue;
                    };
                    let Some(app) = by_package.get(game.external_id.as_str()) else {
                        continue;
                    };
                    if !shows_as_game(app) && !game.hidden {
                        let hide = GameUserPatch {
                            hidden: Some(true),
                            ..Default::default()
                        };
                        if let Err(err) = library.update_game(&id, hide) {
                            warn!("android: {id} could not be hidden: {err:#}");
                        }
                    }
                }
            });
        })
    }));
    runtime.spawn({
        let box_art = Arc::clone(&box_art);
        async move {
            tokio::time::sleep(Duration::from_millis(20_000)).await;
            box_art.queue(None);
        }
    });

    system.start(
        {
            let events = Arc::clone(&events);
            Arc::new(move |status| events.emit(PlayOutEvent::SystemStatus(status)))
        },
        None,
    );
    // Apps come and go while PlayOut runs: the shell says when a package was added or removed.
    let packages_timer = Debounce::new(&runtime);
    subscriptions.push(native.on("packages", {
        let (apps, emulation, scan) =
            (Arc::clone(&apps), Arc::clone(&emulation), Arc::clone(&scan));
        Arc::new(move |_| {
            apps.invalidate();
            emulation.invalidate_emulators();
            let scan = Arc::clone(&scan);
            packages_timer.after(1500, async move {
                if let Err(err) = scan.run(Some(&[SourceId::Manual])).await {
                    warn!("android: app rescan failed: {err:#}");
                }
            });
        })
    }));
    runtime.spawn({
        let (scan, ratings) = (Arc::clone(&scan), Arc::clone(&ratings));
        async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            if let Err(err) = scan.run(None).await {
                error!("android: startup scan failed: {err:#}");
            }
            // Review scores after the startup scan (a scan that changes nothing says no library change).
            ratings.kick();
        }
    });
    // Settings and the library are written when PlayOut goes to the background: Android may end the process there.
    subscriptions.push(native.on("pause", {
        let (ratings, shared, runtime) =
            (Arc::clone(&ratings), Arc::clone(&shared), runtime.clone());
        Arc::new(move |_| {
            // Game Mag Ratings' index is let go in the background (read again from its cached file when needed).
            ratings.trim();
            let shared = Arc::clone(&shared);
            runtime.spawn(async move { shared.flush_stores().await });
        })
    }));

    Ok(Arc::new(AndroidBackend {
        base,
        native,
        info,
        settings,
        library,
        events,
        storage_asked: AtomicBool::new(false),
        apps,
        emulation,
        launcher,
        system,
        box_art,
        _subscriptions: Mutex::new(subscriptions),
    }))
}

impl AndroidBackend {
    async fn has_storage_access(&self) -> bool {
        call_as::<bool>(&*self.native, "sys.hasStorageAccess", vec![])
            .await
            .unwrap_or(true)
    }

    async fn request_storage_access(&self) {
        self.storage_asked.store(true, Ordering::SeqCst);
        let _ = self.native.call("sys.requestStorageAccess", vec![]).await;
    }

    // Launch options: Android starts apps and emulators, never other programs of a game's folder.
    pub async fn find_launch_programs(&self, id: &str) -> ApiResult<LibraryGame> {
        match self.base.get_game(id).await? {
            Some(game) => Ok(game),
            None => Err(ApiError::new(format!("Unknown game {id}"))),
        }
    }

    pub async fn get_app_info(&self) -> ApiResult<AppInfo> {
        Ok(AppInfo {
            platform: "android".to_string(),
            ..self.base.get_app_info().await?
        })
    }

    // A scan the user asked for, with a ROM folder set and no access to shared storage yet: Android's "All files
    // access" page opens (once per run); the ROMs are scanned again when the user comes back from it.
    pub async fn scan_sources(&self, ids: Option<&[SourceId]>) -> ApiResult<ScanResult> {
        if truthy(self.settings.get().library.roms_root.as_deref())
            && !self.storage_asked.load(Ordering::SeqCst)
            && !self.has_storage_access().await
        {
            self.request_storage_access().await;
        }
        self.base.scan_sources(ids).await
    }

    // "Delete from this device": an app goes through Android's own uninstall prompt; a ROM's file is deleted.
    pub async fn get_local_delete_plan(&self, id: &str) -> ApiResult<LocalDeletePlan> {
        let game = self.library.require_game(id)?;
        let plan = |kind: LocalDeletePlanKind| LocalDeletePlan {
            game_id: game.id.clone(),
            kind,
            reason: None,
            paths: Vec::new(),
            total_bytes: None,
            kept: None,
            store_name: None,
            folder: None,
            opens: None,
            updates_dlc: None,
        };
        if package_of(&game).is_some() {
            return Ok(LocalDeletePlan {
                store_name: Some("Android".to_string()),
                ..plan(LocalDeletePlanKind::Store)
            });
        }
        if let (SourceId::Rom, Some(rom_path)) = (
            game.source,
            game.rom_path.as_ref().filter(|p| !p.is_empty()),
        ) {
            return Ok(LocalDeletePlan {
                paths: vec![rom_path.clone()],
                total_bytes: game
                    .install_size
                    .as_ref()
                    .map(|s| s.bytes)
                    .filter(|b| *b != 0),
                ..plan(LocalDeletePlanKind::Files)
            });
        }
        Ok(plan(LocalDeletePlanKind::RemoveOnly))
    }

    pub async fn delete_game_locally(
        &self,
        id: &str,
        _options: Option<LocalDeleteOptions>,
    ) -> ApiResult<LocalDeleteResult> {
        let game = self.library.require_game(id)?;
        if let Some(pkg) = package_of(&game) {
            self.native
                .call("apps.uninstall", vec![json!(pkg)])
                .await
                .map_err(|err| ApiError::new(err.message))?;
            return Ok(LocalDeleteResult {
                ok: true,
                kind: Some(LocalDeletePlanKind::Store),
                message: format!("Android asks whether to uninstall {}.", game.title),
                removed: None,
            });
        }
        if let (SourceId::Rom, Some(rom_path)) = (
            game.source,
            game.rom_path.as_ref().filter(|p| !p.is_empty()),
        ) {
            // `fs.rm(path, { force: true })`: a file that is already gone is no error for the shell.
            self.native
                .call("fs.rm", vec![json!(rom_path)])
                .await
                .map_err(|err| ApiError::new(err.message))?;
            self.library.remove_game(&game.id);
            return Ok(LocalDeleteResult {
                ok: true,
                kind: Some(LocalDeletePlanKind::Files),
                removed: Some(true),
                message: format!("{} was deleted.", game.title),
            });
        }
        Ok(LocalDeleteResult {
            ok: false,
            kind: Some(LocalDeletePlanKind::RemoveOnly),
            message: "This game has no files to delete.".to_string(),
            removed: None,
        })
    }

    // Settings › Library and Add games choose "the Emulation folder". Nothing is moved on Android: the folder the
    // user picks is read where it is, as the ROM folder (its own roms folder when it has one, like an EmuDeck
    // layout; else the folder itself, like ES-DE's ROMs).
    pub async fn plan_emulation_move(
        &self,
        request: EmulationMoveRequest,
    ) -> ApiResult<EmulationMovePlan> {
        let lib = self.settings.get().library;
        let to = if request.kind == EmulationMoveRequestKind::Default {
            format!("{}/ROMs", self.info.external_dir)
        } else {
            request.picked.unwrap_or_default()
        };
        Ok(EmulationMovePlan {
            from: lib
                .emulation_dir
                .clone()
                .or(lib.roms_root)
                .unwrap_or_default(),
            blocked: to.is_empty().then(|| "Choose a folder first.".to_string()),
            same: !to.is_empty() && Some(&to) == lib.emulation_dir.as_ref(),
            to,
            has_content: false,
            bytes: 0,
            files: 0,
            same_drive: true,
            free_bytes: None,
            needed_bytes: 0,
            target_has_content: false,
            target_is_emulation: false,
        })
    }

    pub async fn start_emulation_move(
        &self,
        to: &str,
        _mode: EmulationMoveMode,
    ) -> ApiResult<EmulationMoveResult> {
        if !self.has_storage_access().await {
            self.request_storage_access().await;
        }
        let _ = self.native.call("fs.mkdir", vec![json!(to)]).await;
        let names: Vec<NativeDirEntry> = call_as(&*self.native, "fs.readdir", vec![json!(to)])
            .await
            .unwrap_or_default();
        let inner = names.iter().find(|n| n.name.to_lowercase() == "roms");
        let roms_root = match inner {
            Some(inner) => format!("{to}/{}", inner.name),
            None => to.to_string(),
        };
        self.settings.mutate(&mut |d| {
            d.library.emulation_dir = Some(to.to_string());
            d.library.roms_root = Some(roms_root.clone());
        });
        self.events
            .emit(PlayOutEvent::EmulationMoveProgress(EmulationMoveProgress {
                phase: EmulationMoveProgressPhase::Done,
                bytes_done: 0,
                files_done: 0,
                bytes_total: 0,
                files_total: 0,
                current: None,
            }));
        Ok(EmulationMoveResult {
            dir: roms_root,
            moved: false,
            left_in_old: 0,
            kept_older: 0,
        })
    }

    pub async fn cancel_emulation_move(&self) -> ApiResult<()> {
        Ok(())
    }

    pub async fn get_emulation_folder_offer(&self) -> ApiResult<Option<EmulationFolderOffer>> {
        Ok(None)
    }

    pub async fn answer_emulation_folder_offer(&self) -> ApiResult<()> {
        Ok(())
    }

    pub async fn open_external(&self, url: &str) -> ApiResult<()> {
        if !OPENABLE.is_match(url) {
            return Err(ApiError::new("This link cannot be opened."));
        }
        self.native
            .call("sys.openUrl", vec![json!(url)])
            .await
            .map_err(|err| ApiError::new(err.message))?;
        Ok(())
    }

    pub async fn get_storage_drives(&self) -> ApiResult<Vec<StorageDrive>> {
        let volumes: Vec<NativeVolume> = call_as(&*self.native, "sys.volumes", vec![])
            .await
            .map_err(|err| ApiError::new(err.message))?;
        Ok(volumes
            .into_iter()
            .map(|v| StorageDrive {
                root: v.path,
                label: Some(v.label),
                total_bytes: v.total_bytes,
                free_bytes: v.free_bytes,
            })
            .collect())
    }
}

type Ready = Shared<BoxFuture<'static, Result<Arc<AndroidBackend>, ApiError>>>;

/// `window.playout` for Android: every call waits for the backend to be up, then runs the shared handler or
/// Android's own answer (api_impl.rs, generated, is the `PlayOutApi` implementation).
// PORT-NOTE: TypeScript handed the renderer a `structuredClone` of every result and event payload, so that it never
// held the services' own objects. Results are owned values and events are borrowed here: there is nothing to copy.
// Its "<method> is not available on Android" error for a handler that is missing cannot happen: the shared handlers
// implement the whole trait.
pub struct AndroidApi {
    hub: Arc<EventHub>,
    ready: Ready,
}

impl AndroidApi {
    /// The backend, once it is up; the error it failed to start with otherwise (every call answers that error).
    pub async fn backend(&self) -> ApiResult<Arc<AndroidBackend>> {
        self.ready.clone().await
    }

    pub(crate) fn subscribe(&self, listener: EventListener) -> playout_shared::api::Unsubscribe {
        self.hub.subscribe(listener)
    }
}

/// Start the backend and return the API over it. The backend starts at once, in the background, on the Tokio
/// runtime this is called on (`native` is `create_native(...)`; `shared` makes PlayOut's shared services).
pub fn create_android_api(
    native: Arc<dyn NativeBridge>,
    shared: Arc<dyn SharedBackend>,
) -> Arc<AndroidApi> {
    let hub = Arc::new(EventHub::new());
    let emit: EmitEvent = {
        let hub = Arc::clone(&hub);
        Arc::new(move |event| hub.emit(event))
    };
    let ready: Ready = async move {
        start(native, shared, emit).await.map_err(|err| {
            error!("PlayOut backend failed to start: {err:#}");
            ApiError::from(err)
        })
    }
    .boxed()
    .shared();
    tokio::spawn(ready.clone());
    Arc::new(AndroidApi { hub, ready })
}

#[cfg(test)]
mod tests {
    use super::native_fake::{create_fake_native, FakeNative, EXTERNAL, FILES};
    use super::test_support::{game, rom_game, system, TestShared};
    use super::*;
    use playout_shared::api::API_METHODS;
    use playout_shared::types::LaunchSpec;

    const ROM: &str = "/storage/emulated/0/ROMs/snes/Super Mario World (USA).sfc";

    fn app(package: &str, title: &str) -> playout_shared::types::Game {
        let mut g = game(&format!("manual:{package}"), SourceId::Manual, "android");
        g.title = title.to_string();
        g.launch = LaunchSpec::Uri {
            uri: format!("android-app://{package}"),
        };
        g
    }

    async fn up(
        games: Vec<playout_shared::types::Game>,
    ) -> (
        Arc<AndroidApi>,
        Arc<FakeNative>,
        Arc<TestShared>,
        Arc<Mutex<Vec<PlayOutEvent>>>,
    ) {
        let native = create_fake_native();
        up_on(native, games).await
    }

    async fn up_on(
        native: Arc<FakeNative>,
        games: Vec<playout_shared::types::Game>,
    ) -> (
        Arc<AndroidApi>,
        Arc<FakeNative>,
        Arc<TestShared>,
        Arc<Mutex<Vec<PlayOutEvent>>>,
    ) {
        let shared = TestShared::new(games, vec![system("snes", "Super Nintendo", &[])]);
        let api = create_android_api(native.clone(), shared.clone());
        let heard = Arc::new(Mutex::new(Vec::new()));
        // Dropping the unsubscribe function keeps the subscription.
        drop(api.on({
            let heard = heard.clone();
            Arc::new(move |event| heard.lock().push(event.clone()))
        }));
        api.backend().await.expect("the backend starts");
        (api, native, shared, heard)
    }

    async fn settle() {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_start_finds_the_rom_folder_and_sets_the_language() {
        let (_api, native, shared, _) = up(vec![]).await;
        assert_eq!(shared.opened(), [format!("{FILES}/userdata")]);
        let s = shared.settings.get();
        assert_eq!(
            s.library.roms_root.as_deref(),
            Some("/storage/emulated/0/ROMs")
        );
        // The ROM folder is "the Emulation folder" on Android.
        assert_eq!(
            s.library.emulation_dir.as_deref(),
            Some("/storage/emulated/0/ROMs")
        );
        assert_eq!(s.library.esde_home, None);
        assert!(!s.system.language.is_empty());
        assert_eq!(shared.languages().last(), Some(&s.system.language));
        // The bundled data files are where the shared services read them.
        let resources = format!("{FILES}/resources/systems");
        assert_eq!(
            shared.catalogs(),
            [("android/systems.json".to_string(), resources.clone())]
        );
        let ids: String = call_as(
            &*native,
            "fs.readFile",
            vec![
                json!(format!("{resources}/platform-ids.json")),
                json!("utf8"),
            ],
        )
        .await
        .unwrap();
        assert_eq!(ids, PLATFORM_IDS);
        assert!(native
            .call(
                "fs.stat",
                vec![json!(format!("{resources}/mame-assets.json"))]
            )
            .await
            .is_ok());
        assert_eq!(shared.library.platforms(), [ANDROID_PLATFORM.clone()]);

        // The handlers got Android's services.
        let services = shared.services();
        assert!(services.window.is_fullscreen());
        services.window.set_fullscreen(false);
        services.window.minimize();
        (services.exit_app)();
        (services.show_touch_keyboard)().await.unwrap();
        settle().await;
        assert!(!services.window.is_fullscreen());
        assert_eq!(
            native.calls_of("sys.setFullscreen"),
            vec![vec![json!(false)]]
        );
        for method in ["sys.minimize", "sys.exit", "sys.showKeyboard"] {
            assert_eq!(native.calls_of(method).len(), 1, "{method}");
        }
        assert_eq!(
            services.unsupported.updates.status().current_version,
            "0.0.0-browser"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_later_start_keeps_the_settings_and_finds_es_de() {
        let native = create_fake_native();
        for (path, text) in [
            (format!("{FILES}/userdata/settings.json"), "{}"),
            (format!("{EXTERNAL}/ES-DE/settings/es_settings.xml"), "<x/>"),
        ] {
            native
                .call(
                    "fs.writeFile",
                    vec![json!(path), json!(text), json!("utf8")],
                )
                .await
                .unwrap();
        }
        let (_api, _native, shared, _) = up_on(native, vec![]).await;
        let s = shared.settings.get();
        // Not the first start: no ROM folder is guessed.
        assert_eq!(s.library.roms_root, None);
        assert_eq!(s.library.emulation_dir, None);
        assert_eq!(
            s.library.esde_home.as_deref(),
            Some("/storage/emulated/0/ES-DE")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_start_up_work_runs_in_the_background() {
        let mut uncovered = rom_game("rom:snes:1", "snes", ROM);
        uncovered.title = "Super Mario World".into();
        let (_api, native, shared, heard) = up(vec![uncovered]).await;
        settle().await;
        // The status bar gets a first status at once.
        assert!(heard
            .lock()
            .iter()
            .any(|e| matches!(e, PlayOutEvent::SystemStatus(_))));
        assert!(shared.scan.runs().is_empty());
        tokio::time::sleep(Duration::from_millis(450)).await;
        settle().await;
        assert_eq!(shared.scan.runs(), [None]);
        assert_eq!(shared.ratings.kicks(), 1);
        // Box art for everything still without a cover, a little after the start.
        assert!(shared.image_cache.asked().is_empty());
        tokio::time::sleep(Duration::from_millis(20_000)).await;
        settle().await;
        assert!(!shared.image_cache.asked().is_empty());

        // A library change that is no session and no removal asks for review scores.
        let events = shared.events();
        let change = |reason| {
            PlayOutEvent::LibraryChanged(playout_shared::types::LibraryChangedPayload {
                reason,
                game_ids: None,
                moved_to: None,
            })
        };
        events.emit(change(LibraryChangedReason::Session));
        events.emit(change(LibraryChangedReason::Remove));
        assert_eq!(shared.ratings.kicks(), 1);
        events.emit(change(LibraryChangedReason::Metadata));
        assert_eq!(shared.ratings.kicks(), 2);
        // The services' events reach the UI's listeners.
        assert_eq!(
            heard
                .lock()
                .iter()
                .filter(|e| matches!(e, PlayOutEvent::LibraryChanged(_)))
                .count(),
            3
        );

        // Several settings changes in a row are one 'settings:changed'.
        let before = heard
            .lock()
            .iter()
            .filter(|e| matches!(e, PlayOutEvent::SettingsChanged(_)))
            .count();
        shared
            .settings
            .mutate(&mut |d| d.system.language = "fr".into());
        shared
            .settings
            .mutate(&mut |d| d.system.language = "de".into());
        tokio::time::sleep(Duration::from_millis(150)).await;
        settle().await;
        let changes: Vec<String> = heard
            .lock()
            .iter()
            .filter_map(|e| match e {
                PlayOutEvent::SettingsChanged(s) => Some(s.system.language.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(changes.len(), before + 1);
        assert_eq!(changes.last().map(String::as_str), Some("de"));
        assert_eq!(shared.languages().last().map(String::as_str), Some("de"));

        // Going to the background writes the stores.
        native.emit("pause", json!({}));
        settle().await;
        assert_eq!((shared.ratings.trims(), shared.flushes()), (1, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn the_shell_s_events_start_rescans() {
        let (_api, native, shared, _) = up(vec![]).await;
        tokio::time::sleep(Duration::from_millis(450)).await;
        settle().await;
        assert_eq!(shared.scan.runs().len(), 1);
        // Back from the "All files access" page.
        native.emit("storage", json!({}));
        settle().await;
        assert_eq!(shared.scan.runs().last(), Some(&Some(vec![SourceId::Rom])));
        // Packages come and go in bursts: one rescan of the apps, and the app lists are read again.
        let backend = _api.backend().await.unwrap();
        backend.apps.apps().await.unwrap();
        backend.emulation.emulators().await.unwrap();
        let (lists, resolves) = (
            native.calls_of("apps.list").len(),
            native.calls_of("intent.resolve").len(),
        );
        native.emit("packages", json!({}));
        native.emit("packages", json!({}));
        tokio::time::sleep(Duration::from_millis(1600)).await;
        settle().await;
        assert_eq!(shared.scan.runs().len(), 3);
        assert_eq!(
            shared.scan.runs().last(),
            Some(&Some(vec![SourceId::Manual]))
        );
        backend.apps.apps().await.unwrap();
        backend.emulation.emulators().await.unwrap();
        assert_eq!(native.calls_of("apps.list").len(), lists + 1);
        assert!(native.calls_of("intent.resolve").len() > resolves);
        // No ROM folder: the storage event scans nothing.
        shared.settings.mutate(&mut |d| d.library.roms_root = None);
        native.emit("storage", json!({}));
        settle().await;
        assert_eq!(shared.scan.runs().len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn new_apps_that_are_no_games_arrive_hidden_and_new_roms_get_box_art() {
        let chrome = app("com.android.chrome", "Chrome");
        let minecraft = app("com.mojang.minecraftpe", "Minecraft");
        let rom = rom_game("rom:snes:1", "snes", ROM);
        let (_api, _native, shared, _) = up(vec![chrome, minecraft, rom]).await;
        shared.scan.fire_new_games(
            SourceId::Manual,
            &[
                "manual:com.android.chrome",
                "manual:com.mojang.minecraftpe",
                "manual:gone",
            ],
        );
        settle().await;
        assert!(
            shared
                .library
                .get_game("manual:com.android.chrome")
                .unwrap()
                .hidden
        );
        assert!(
            !shared
                .library
                .get_game("manual:com.mojang.minecraftpe")
                .unwrap()
                .hidden
        );
        assert!(shared.image_cache.asked().is_empty());
        shared.scan.fire_new_games(SourceId::Rom, &["rom:snes:1"]);
        settle().await;
        assert!(!shared.image_cache.asked().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn android_answers_the_overrides_and_the_shared_handlers_the_rest() {
        let minecraft = app("com.mojang.minecraftpe", "Minecraft");
        let (api, native, shared, _) = up(vec![minecraft]).await;
        assert_eq!(
            api.find_launch_programs("manual:com.mojang.minecraftpe")
                .await
                .unwrap()
                .title,
            "Minecraft"
        );
        assert_eq!(
            api.find_launch_programs("nope").await.unwrap_err().message,
            "Unknown game nope"
        );
        let info = api.get_app_info().await.unwrap();
        assert_eq!(
            (info.platform.as_str(), info.version.as_str()),
            ("android", "1.2.3")
        );
        // A shared handler, straight through.
        assert_eq!(api.get_settings().await.unwrap(), shared.settings.get());
        assert_eq!(
            api.get_library().await.unwrap_err().message,
            "get_library is not answered by the test stand-in"
        );
        assert_eq!(api.cancel_emulation_move().await, Ok(()));
        assert_eq!(api.get_emulation_folder_offer().await, Ok(None));
        assert_eq!(api.answer_emulation_folder_offer().await, Ok(()));

        api.open_external("HTTPS://example.com/a").await.unwrap();
        api.open_external("market://details?id=x").await.unwrap();
        api.open_external("android-app://org.ppsspp.ppsspp")
            .await
            .unwrap();
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "example.com",
            " https://example.com",
        ] {
            assert_eq!(
                api.open_external(bad).await.unwrap_err().message,
                "This link cannot be opened."
            );
        }
        assert_eq!(native.calls_of("sys.openUrl").len(), 3);

        let drives = api.get_storage_drives().await.unwrap();
        assert_eq!(drives.len(), 1);
        assert_eq!(drives[0].root, "/storage/emulated/0");
        assert!(drives[0].label.is_some() && drives[0].total_bytes > drives[0].free_bytes);

        assert_eq!(api_impl::ANSWERED, API_METHODS.len());
        assert_eq!(api_impl::OVERRIDES.len(), 12);
    }

    #[tokio::test(start_paused = true)]
    async fn a_scan_asks_for_storage_access_once_per_run() {
        let (api, native, shared, _) = up(vec![]).await;
        native.answer_with("sys.hasStorageAccess", |_| Ok(json!(false)));
        let result = api.scan_sources(Some(&[SourceId::Rom])).await.unwrap();
        assert_eq!(result.added, 1);
        assert_eq!(shared.scan.runs(), [Some(vec![SourceId::Rom])]);
        assert_eq!(native.calls_of("sys.requestStorageAccess").len(), 1);
        api.scan_sources(None).await.unwrap();
        assert_eq!(native.calls_of("sys.requestStorageAccess").len(), 1);
        assert_eq!(native.calls_of("sys.hasStorageAccess").len(), 1);
        // The shared handler's error is the call's error.
        shared.scan.fail_with("the scan broke");
        assert_eq!(
            api.scan_sources(None).await.unwrap_err().message,
            "the scan broke"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_rom_folder_a_scan_asks_nothing() {
        let native = create_fake_native();
        native
            .call(
                "fs.writeFile",
                vec![
                    json!(format!("{FILES}/userdata/settings.json")),
                    json!("{}"),
                    json!("utf8"),
                ],
            )
            .await
            .unwrap();
        let (api, native, _, _) = up_on(native, vec![]).await;
        native.answer_with("sys.hasStorageAccess", |_| Ok(json!(false)));
        api.scan_sources(None).await.unwrap();
        assert!(native.calls_of("sys.hasStorageAccess").is_empty());
        assert!(native.calls_of("sys.requestStorageAccess").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn delete_from_this_device_uninstalls_an_app_and_deletes_a_rom_s_file() {
        let minecraft = app("com.mojang.minecraftpe", "Minecraft");
        let mut rom = rom_game("rom:snes:1", "snes", ROM);
        rom.title = "Super Mario World".into();
        rom.install_size = Some(playout_shared::types::GameInstallSize {
            bytes: 3,
            how: playout_shared::types::GameInstallSizeHow::ALL[0],
            path: None,
            measured_at: "2026-01-01T00:00:00.000Z".into(),
            unmeasurable: None,
        });
        let mut web = game("manual:web", SourceId::Manual, "android");
        web.launch = LaunchSpec::Uri {
            uri: "https://example.com".into(),
        };
        let (api, native, shared, _) = up(vec![minecraft, rom, web]).await;

        let plan = api
            .get_local_delete_plan("manual:com.mojang.minecraftpe")
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&plan).unwrap(),
            json!({ "gameId": "manual:com.mojang.minecraftpe", "kind": "store", "paths": [], "storeName": "Android" })
        );
        let plan = api.get_local_delete_plan("rom:snes:1").await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan).unwrap(),
            json!({ "gameId": "rom:snes:1", "kind": "files", "paths": [ROM], "totalBytes": 3 })
        );
        let plan = api.get_local_delete_plan("manual:web").await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan).unwrap(),
            json!({ "gameId": "manual:web", "kind": "remove-only", "paths": [] })
        );
        assert_eq!(
            api.get_local_delete_plan("nope").await.unwrap_err().message,
            "Unknown game nope"
        );

        let done = api
            .delete_game_locally("manual:com.mojang.minecraftpe", None)
            .await
            .unwrap();
        assert_eq!(
            (done.ok, done.kind, done.removed, done.message.as_str()),
            (
                true,
                Some(LocalDeletePlanKind::Store),
                None,
                "Android asks whether to uninstall Minecraft."
            )
        );
        assert_eq!(
            native.calls_of("apps.uninstall"),
            vec![vec![json!("com.mojang.minecraftpe")]]
        );
        // Android asks; the record stays until a scan sees the app gone.
        assert!(shared
            .library
            .get_game("manual:com.mojang.minecraftpe")
            .is_some());

        let done = api.delete_game_locally("rom:snes:1", None).await.unwrap();
        assert_eq!(
            (done.ok, done.kind, done.removed, done.message.as_str()),
            (
                true,
                Some(LocalDeletePlanKind::Files),
                Some(true),
                "Super Mario World was deleted."
            )
        );
        assert!(native.call("fs.stat", vec![json!(ROM)]).await.is_err());
        assert!(shared.library.get_game("rom:snes:1").is_none());

        let done = api.delete_game_locally("manual:web", None).await.unwrap();
        assert_eq!(
            (done.ok, done.kind, done.message.as_str()),
            (
                false,
                Some(LocalDeletePlanKind::RemoveOnly),
                "This game has no files to delete."
            )
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_emulation_folder_is_read_where_it_is() {
        let (api, native, shared, heard) = up(vec![]).await;
        let request = |kind, picked: Option<&str>| EmulationMoveRequest {
            kind,
            picked: picked.map(str::to_string),
        };
        let plan = api
            .plan_emulation_move(request(EmulationMoveRequestKind::Default, None))
            .await
            .unwrap();
        assert_eq!(plan.from, "/storage/emulated/0/ROMs");
        assert_eq!(plan.to, "/storage/emulated/0/ROMs");
        assert!(plan.same && plan.same_drive && plan.blocked.is_none());
        let plan = api
            .plan_emulation_move(request(EmulationMoveRequestKind::Choose, None))
            .await
            .unwrap();
        assert_eq!(
            (plan.to.as_str(), plan.blocked.as_deref(), plan.same),
            ("", Some("Choose a folder first."), false)
        );
        let plan = api
            .plan_emulation_move(request(
                EmulationMoveRequestKind::Choose,
                Some("/storage/emulated/0/Emulation"),
            ))
            .await
            .unwrap();
        assert_eq!(
            (plan.to.as_str(), plan.blocked.as_deref(), plan.same),
            ("/storage/emulated/0/Emulation", None, false)
        );
        assert_eq!(
            (plan.bytes, plan.files, plan.needed_bytes, plan.free_bytes),
            (0, 0, 0, None)
        );

        // An EmuDeck layout: the folder's own roms folder is the ROM folder.
        native
            .call(
                "fs.writeFile",
                vec![
                    json!("/storage/emulated/0/Emulation/Roms/snes/a.sfc"),
                    json!("x"),
                    json!("utf8"),
                ],
            )
            .await
            .unwrap();
        native.answer_with("sys.hasStorageAccess", |_| Ok(json!(false)));
        let moved = api
            .start_emulation_move("/storage/emulated/0/Emulation", EmulationMoveMode::ALL[0])
            .await
            .unwrap();
        assert_eq!(moved.dir, "/storage/emulated/0/Emulation/Roms");
        assert!(!moved.moved);
        assert_eq!(native.calls_of("sys.requestStorageAccess").len(), 1);
        let lib = shared.settings.get().library;
        assert_eq!(
            lib.emulation_dir.as_deref(),
            Some("/storage/emulated/0/Emulation")
        );
        assert_eq!(
            lib.roms_root.as_deref(),
            Some("/storage/emulated/0/Emulation/Roms")
        );
        assert!(heard.lock().iter().any(|e| matches!(
            e,
            PlayOutEvent::EmulationMoveProgress(p) if p.phase == EmulationMoveProgressPhase::Done && p.files_total == 0
        )));

        // An ES-DE layout: a new folder is made and is the ROM folder itself.
        let moved = api
            .start_emulation_move("/storage/emulated/0/Games", EmulationMoveMode::ALL[0])
            .await
            .unwrap();
        assert_eq!(moved.dir, "/storage/emulated/0/Games");
        assert!(native
            .call("fs.stat", vec![json!("/storage/emulated/0/Games")])
            .await
            .is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_backend_that_fails_to_start_fails_every_call_with_the_reason() {
        let native = create_fake_native();
        let shared = TestShared::new(vec![], vec![]);
        shared.fail_open_with("settings.json could not be read");
        let api = create_android_api(native, shared);
        assert_eq!(
            api.get_settings().await.unwrap_err().message,
            "settings.json could not be read"
        );
        assert_eq!(
            api.get_app_info().await.unwrap_err().message,
            "settings.json could not be read"
        );
        assert_eq!(
            api.open_external("https://example.com")
                .await
                .unwrap_err()
                .message,
            "settings.json could not be read"
        );
    }
}
