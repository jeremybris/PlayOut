// Android's services as playout-core's shared code calls them: the emulation service, the installed apps (the
// 'manual' provider), and every service of the handlers' `AppServices` (playout_core::ipc::handlers).
//
// In TypeScript index.ts spread these objects into `services as unknown as AppServices`; the seam traits are that
// cast with the compiler's check. Each method below is the service's own method of the same name. A method the
// service does not have was the Proxy's "<name> is not available in PlayOut for Android." (unsupported.ts): those are
// the `refuses` lists.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_core::achievements::achievements_service::RemoteRomRead;
use playout_core::emulation::types as core_emulation;
use playout_core::host::BrowserWindow;
use playout_core::ipc::handlers::{
    AccountsApi, AchievementsApi, ControllerWakeApi, ConvertApi, EmulationApi, EmulatorSetupApi,
    FriendsApi, InstallSizesApi, InstallsApi, LauncherApi, LocalDeleteApi, OverlayApi, PcSavesApi,
    PeerPartyApi, PeerPartyOverlayApi, Ps3UpdatesApi, RecompApi, SteamDlcApi, SteamScreenshotsApi,
    StreamingApi, SystemApi, UpdatesApi, UpgradesApi, VrModsApi, WebViewerApi, WindowApi,
};
use playout_core::providers::types as core_providers;
use playout_shared::api::{
    AddRecompResult, GetSteamFriendsOptions, LaunchGameOptions, RecompAnswerResult,
    RecompFolderKind, RecompImageOfferAnswer, RunningGame, SaveConflictKeep,
};
use playout_shared::controller_wake::ControllerWakeStatus;
use playout_shared::convert::{
    ConvertDirectionRequest, ConvertMissing, ConvertNeed, ConvertRequest, ConvertStatus,
};
use playout_shared::friends::SteamFriendsStatus;
use playout_shared::memory::MemoryStatus;
use playout_shared::overlay::{
    DisplayMode, DisplayStatus, HomeButtonStatus, MediaAction, MediaSession, MusicLibrary,
    OverlayState, PerformanceStatus, PowerChoice,
};
use playout_shared::overlay_extras::{
    IntelGraphicsStatus, LiveStats, OverlayExtrasStatus, PerfOverlayLevel,
};
use playout_shared::pc_saves::{PcSaveFolderCheck, PcSaveView};
use playout_shared::peerparty::{
    OfflineModeStatus, OfflinePlayOutcome, PeerPartyCompatible, PeerPartyInviteResult,
    PeerPartyOverlayStatus, PeerPartyPlayOptions, PeerPartySession, PeerPartyStatus,
};
use playout_shared::recomp::{
    GameFileState, GameRecomps, RecompAddInput, RecompBrowseView, RecompCatalogStatus,
    RecompCloudState, RecompExecutables, RecompHeldAnswer, RecompHeldImage, RecompImageOffer,
    RecompImportRequest, RecompImportResult, RecompImportScan, RecompLaunchResult, RecompRelease,
    RecompRepoCheck, RecompSaves, RecompSettingsView,
};
use playout_shared::types::{
    AccountStatus, AchievementsInfo, ClientInfo, DiscoveredHost, EmulatorSetupStatus,
    EmulatorStatus, Game, ImportOwnedResult, InstallProgress, InstallQueueEntry, InstallResult,
    LaunchOption, LaunchResult, LocalDeleteOptions, LocalDeletePlan, LocalDeleteResult, PairedHost,
    PerfSample, Platform, PowerAction, PowerMode, Ps3UpdateResult, RemoteLibrary,
    RetroAchievementsStatus, ScannedGame, SourceId, SteamDlcInfo, SteamDlcResult, SteamScreenshot,
    StoreSourceId, StreamingStatus, SystemDefinition, SystemInfo, SystemStatus, UpdateStatus,
    WindowsSettingsPage,
};
use playout_shared::upgrades::{UpgradeAction, UpgradeStatus};
use playout_shared::vr_mods::{VrModRelease, VrModsView};
use playout_shared::web_viewer::{SteamLinkKind, WebViewerAction, WebViewerBounds, WebViewerState};
use tracing::warn;

use super::apps::AndroidAppsProvider;
use super::emulation::AndroidEmulationService;
use super::launcher::AndroidLauncher;
use super::shared::{self, LaunchResolution};
use super::system::AndroidSystem;
use super::unsupported::*;
use super::AndroidWindow;

/// A scan's context as Android's own providers take it.
fn scan_context_of(ctx: &core_providers::ScanContext) -> shared::ScanContext {
    let progress = Arc::clone(&ctx.progress);
    shared::ScanContext {
        settings: ctx.settings.clone(),
        resources_dir: ctx.resources_dir.to_string_lossy().into_owned(),
        progress: Arc::new(move |found: i64, message: Option<&str>| {
            progress(usize::try_from(found).unwrap_or(0), message)
        }),
    }
}

// --- emulation --------------------------------------------------------------------------------------------------

#[async_trait]
impl core_emulation::EmulationService for AndroidEmulationService {
    fn systems(&self) -> Vec<SystemDefinition> {
        AndroidEmulationService::systems(self)
    }

    fn find_system(&self, id: &str) -> Option<SystemDefinition> {
        AndroidEmulationService::find_system(self, id)
    }

    fn find_system_for_folder(&self, folder_name: &str) -> Option<SystemDefinition> {
        AndroidEmulationService::find_system_for_folder(self, folder_name)
    }

    async fn system_infos(
        &self,
        game_counts: &IndexMap<String, i64>,
    ) -> anyhow::Result<Vec<SystemInfo>> {
        AndroidEmulationService::system_infos(self, game_counts).await
    }

    fn platforms_for_systems(&self, system_ids: &[String]) -> Vec<Platform> {
        AndroidEmulationService::platforms_for_systems(self, system_ids)
    }

    async fn emulators(&self) -> anyhow::Result<Vec<EmulatorStatus>> {
        AndroidEmulationService::emulators(self).await
    }

    async fn scan_roms(
        &self,
        ctx: &core_providers::ScanContext,
    ) -> anyhow::Result<core_emulation::ScanRomsResult> {
        let ctx = scan_context_of(ctx);
        let found = AndroidEmulationService::scan_roms(self, &ctx).await?;
        Ok(core_emulation::ScanRomsResult {
            ps3_games_unlisted: false,
            games: found.games,
            unknown_folders: found.unknown_folders,
        })
    }

    async fn resolve_launch(
        &self,
        game: &Game,
        emulator_id: Option<&str>,
    ) -> core_emulation::LaunchResolution {
        match AndroidEmulationService::resolve_launch(self, game, emulator_id).await {
            LaunchResolution::Resolved(resolved) => Ok(core_emulation::ResolvedLaunch {
                file: resolved.file,
                args: resolved.args,
                cwd: resolved.cwd,
                run_in_background: resolved.run_in_background,
                hide_window: resolved.hide_window,
                emulator_id: resolved.emulator_id,
            }),
            LaunchResolution::Failed { error } => Err(error),
        }
    }

    async fn import_esde(
        &self,
        games: &[Game],
    ) -> anyhow::Result<core_emulation::ImportEsdeResult> {
        let read = AndroidEmulationService::import_esde(self, games).await?;
        Ok(core_emulation::ImportEsdeResult {
            updates: read.updates.into_iter().map(core_update_of).collect(),
            esde_home: read.esde_home,
            preferred_emulators: read.preferred_emulators,
        })
    }
}

fn core_update_of(update: shared::EsdeImportUpdate) -> core_emulation::EsdeImportUpdate {
    core_emulation::EsdeImportUpdate {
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
    }
}

#[async_trait]
impl EmulationApi for AndroidEmulationService {
    fn systems(&self) -> Vec<SystemDefinition> {
        AndroidEmulationService::systems(self)
    }

    async fn system_infos(
        &self,
        game_counts: &IndexMap<String, i64>,
    ) -> anyhow::Result<Vec<SystemInfo>> {
        AndroidEmulationService::system_infos(self, game_counts).await
    }

    async fn emulators(&self) -> anyhow::Result<Vec<EmulatorStatus>> {
        AndroidEmulationService::emulators(self).await
    }

    async fn import_esde(
        &self,
        games: &[Game],
    ) -> anyhow::Result<core_emulation::ImportEsdeResult> {
        core_emulation::EmulationService::import_esde(self, games).await
    }
}

// --- the installed apps -----------------------------------------------------------------------------------------

#[async_trait]
impl core_providers::GameProvider for AndroidAppsProvider {
    fn id(&self) -> SourceId {
        AndroidAppsProvider::id(self)
    }

    fn name(&self) -> String {
        AndroidAppsProvider::name(self).to_string()
    }

    fn platforms(&self) -> Vec<Platform> {
        AndroidAppsProvider::platforms(self)
    }

    async fn detect_client(&self) -> anyhow::Result<ClientInfo> {
        Ok(AndroidAppsProvider::detect_client(self).await)
    }

    async fn scan_installed(
        &self,
        ctx: &core_providers::ScanContext,
    ) -> anyhow::Result<Vec<ScannedGame>> {
        let ctx = scan_context_of(ctx);
        AndroidAppsProvider::scan_installed(self, &ctx).await
    }
}

#[async_trait]
impl core_providers::ManualProvider for AndroidAppsProvider {
    async fn add_game(
        &self,
        input: core_providers::ManualGameInput,
    ) -> anyhow::Result<ScannedGame> {
        let input = shared::ManualGameInput {
            exe_path: input.exe_path,
            title: input.title,
            args: input.args,
            cwd: input.cwd,
        };
        AndroidAppsProvider::add_game(self, input).await
    }

    async fn scan_folder(&self, folder: &str) -> anyhow::Result<Vec<ScannedGame>> {
        Ok(AndroidAppsProvider::scan_folder(self, folder).await)
    }

    async fn find_programs(&self, game: &Game) -> anyhow::Result<Vec<LaunchOption>> {
        Ok(AndroidAppsProvider::find_programs(self, game).await)
    }
}

// --- launching, the system, the window --------------------------------------------------------------------------

#[async_trait]
impl LauncherApi for AndroidLauncher {
    async fn launch(
        &self,
        game: &Game,
        options: Option<LaunchGameOptions>,
    ) -> anyhow::Result<LaunchResult> {
        Ok(AndroidLauncher::launch(self, game, options).await)
    }

    fn running(&self) -> Option<RunningGame> {
        AndroidLauncher::running(self)
    }
}

#[async_trait]
impl SystemApi for AndroidSystem {
    async fn status(&self) -> anyhow::Result<SystemStatus> {
        Ok(AndroidSystem::status(self).await?)
    }

    async fn set_volume(&self, level: f64) -> anyhow::Result<()> {
        Ok(AndroidSystem::set_volume(self, level).await?)
    }

    async fn set_muted(&self, muted: bool) -> anyhow::Result<()> {
        Ok(AndroidSystem::set_muted(self, muted).await?)
    }

    async fn set_brightness(&self, percent: f64) -> anyhow::Result<()> {
        Ok(AndroidSystem::set_brightness(self, percent).await?)
    }

    async fn set_power_mode(&self, mode: PowerMode) -> anyhow::Result<()> {
        AndroidSystem::set_power_mode(self, mode).await
    }

    async fn power_action(&self, action: PowerAction) -> anyhow::Result<()> {
        Ok(AndroidSystem::power_action(self, action).await?)
    }

    async fn open_windows_settings(&self, page: WindowsSettingsPage) -> anyhow::Result<()> {
        Ok(AndroidSystem::open_windows_settings(self, page).await?)
    }

    async fn perf(&self) -> anyhow::Result<PerfSample> {
        Ok(AndroidSystem::perf(self).await?)
    }
}

impl WindowApi for AndroidWindow {
    /// The activity is the shell's: there is no window to hand out ([`AndroidWindow::get`]).
    fn get(&self) -> Option<BrowserWindow> {
        None
    }

    fn set_fullscreen(&self, fullscreen: bool) {
        AndroidWindow::set_fullscreen(self, fullscreen)
    }

    fn is_fullscreen(&self) -> bool {
        AndroidWindow::is_fullscreen(self)
    }

    fn minimize(&self) {
        AndroidWindow::minimize(self)
    }

    fn restore(&self) {
        AndroidWindow::restore(self)
    }

    fn focus(&self) {
        AndroidWindow::focus(self)
    }
}

// --- the Windows-only services ----------------------------------------------------------------------------------

/// `impl <seam> for <Windows-only service>`: the methods it answers, written out, then the ones it refuses with its
/// "not available" error.
macro_rules! unsupported_seam {
    (
        impl $seam:ident for $service:ident {
            $($answers:tt)*
        }
        refuses {
            $( $method:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty; )*
        }
    ) => {
        #[async_trait]
        impl $seam for $service {
            $($answers)*

            $(
                #[allow(unused_variables)]
                async fn $method(&self $(, $arg: $ty)*) -> anyhow::Result<$ret> {
                    Err(self.unavailable())
                }
            )*
        }
    };
}

unsupported_seam! {
    impl EmulatorSetupApi for UnsupportedEmulatorSetup {
        async fn status(&self) -> anyhow::Result<EmulatorSetupStatus> {
            Ok(UnsupportedEmulatorSetup::status(self))
        }
    }
    refuses {
        setup(ids: Option<Vec<String>>) -> EmulatorSetupStatus;
        update() -> EmulatorSetupStatus;
    }
}

unsupported_seam! {
    impl Ps3UpdatesApi for UnsupportedPs3Updates {}
    refuses {
        update_ps3_game(game_id: &str) -> Ps3UpdateResult;
    }
}

unsupported_seam! {
    impl ConvertApi for UnsupportedConvert {
        async fn status(&self) -> anyhow::Result<ConvertStatus> {
            Ok(UnsupportedConvert::status(self))
        }

        async fn check(
            &self,
            _request: &ConvertDirectionRequest,
        ) -> anyhow::Result<Vec<ConvertMissing>> {
            Ok(UnsupportedConvert::check(self).await)
        }

        // PORT-NOTE: the handler does not wait for a stop, so its refusal has nowhere to go but the log.
        async fn stop(&self) {
            warn!("android: {}", self.unavailable());
        }
    }
    refuses {
        start(request: ConvertRequest) -> ConvertStatus;
        place_folder(need: ConvertNeed) -> PathBuf;
    }
}

unsupported_seam! {
    impl PeerPartyApi for UnsupportedPeerParty {
        async fn status(&self, game_id: &str) -> anyhow::Result<PeerPartyStatus> {
            Ok(UnsupportedPeerParty::status(self, game_id).await)
        }

        async fn compatible(&self) -> anyhow::Result<PeerPartyCompatible> {
            Ok(UnsupportedPeerParty::compatible(self).await)
        }

        fn session(&self) -> Option<PeerPartySession> {
            UnsupportedPeerParty::session(self)
        }

        async fn play_offline(
            &self,
            _game_id: &str,
            _launch_option_id: Option<&str>,
        ) -> anyhow::Result<OfflinePlayOutcome> {
            Ok(UnsupportedPeerParty::play_offline(self).await)
        }

        async fn offline_status(&self) -> anyhow::Result<OfflineModeStatus> {
            Ok(UnsupportedPeerParty::offline_status(self).await)
        }

        async fn refresh_offline_forced(&self) -> anyhow::Result<OfflineModeStatus> {
            Ok(UnsupportedPeerParty::refresh_offline(self).await)
        }
    }
    refuses {
        play(game_id: &str, options: PeerPartyPlayOptions) -> LaunchResult;
    }
}

unsupported_seam! {
    impl PeerPartyOverlayApi for UnsupportedPeerPartyOverlay {
        async fn status(&self) -> anyhow::Result<PeerPartyOverlayStatus> {
            Ok(UnsupportedPeerPartyOverlay::status(self).await)
        }

        async fn invite(&self) -> anyhow::Result<PeerPartyInviteResult> {
            Ok(UnsupportedPeerPartyOverlay::invite(self).await)
        }
    }
    refuses {}
}

unsupported_seam! {
    impl SteamScreenshotsApi for UnsupportedSteamScreenshots {
        async fn for_game(&self, _game_id: &str) -> anyhow::Result<Option<Vec<SteamScreenshot>>> {
            Ok(UnsupportedSteamScreenshots::for_game(self).await)
        }
    }
    refuses {}
}

unsupported_seam! {
    impl AccountsApi for UnsupportedAccounts {
        async fn get_accounts(&self) -> anyhow::Result<Vec<AccountStatus>> {
            Ok(UnsupportedAccounts::get_accounts(self).await)
        }

        async fn import_owned(
            &self,
            _sources: Option<Vec<StoreSourceId>>,
        ) -> anyhow::Result<ImportOwnedResult> {
            Ok(UnsupportedAccounts::import_owned(self).await)
        }
    }
    refuses {
        sign_in(source: StoreSourceId) -> AccountStatus;
        sign_out(source: StoreSourceId) -> AccountStatus;
    }
}

unsupported_seam! {
    impl AchievementsApi for UnsupportedAchievements {
        async fn get(&self, _game_id: &str) -> anyhow::Result<Option<AchievementsInfo>> {
            Ok(UnsupportedAchievements::get(self).await)
        }

        async fn get_remote(&self, _game_id: &str) -> anyhow::Result<RemoteRomRead> {
            Ok(match UnsupportedAchievements::get_remote(self).await {
                Some(info) => RemoteRomRead::List { info },
                None => RemoteRomRead::None,
            })
        }

        fn retro_status(&self) -> RetroAchievementsStatus {
            UnsupportedAchievements::retro_status(self)
        }

        async fn sync_retro(&self) -> anyhow::Result<RetroAchievementsStatus> {
            Ok(UnsupportedAchievements::sync_retro(self).await)
        }
    }
    refuses {}
}

unsupported_seam! {
    impl InstallSizesApi for UnsupportedInstallSizes {
        async fn refresh(&self, game_id: &str) -> anyhow::Result<Option<Game>> {
            Ok(UnsupportedInstallSizes::refresh(self, game_id).await)
        }
    }
    refuses {}
}

unsupported_seam! {
    impl InstallsApi for UnsupportedInstalls {
        fn cancel_install_tracking(&self, _id: &str) {
            UnsupportedInstalls::cancel_install_tracking(self)
        }

        fn get_installs(&self) -> Vec<InstallProgress> {
            UnsupportedInstalls::get_installs(self)
        }

        fn get_install_queue(&self) -> Vec<InstallQueueEntry> {
            UnsupportedInstalls::get_install_queue(self)
        }

        fn remove_from_install_queue(&self, _id: &str) {
            UnsupportedInstalls::remove_from_install_queue(self)
        }

        fn move_in_install_queue(&self, _id: &str, _delta: i32) {
            UnsupportedInstalls::move_in_install_queue(self)
        }

        fn pause_install(&self, _id: Option<&str>) {
            UnsupportedInstalls::pause_install(self)
        }

        fn resume_install(&self, _id: Option<&str>) {
            UnsupportedInstalls::resume_install(self)
        }
    }
    refuses {
        install_game(id: &str) -> InstallResult;
    }
}

unsupported_seam! {
    impl LocalDeleteApi for UnsupportedLocalDelete {}
    refuses {
        plan(id: &str) -> LocalDeletePlan;
        run(id: &str, options: Option<LocalDeleteOptions>) -> LocalDeleteResult;
    }
}

unsupported_seam! {
    impl SteamDlcApi for UnsupportedSteamDlc {}
    refuses {
        steam_dlc(game_id: &str) -> SteamDlcInfo;
        set_steam_dlc(game_id: &str, disabled: &[i64]) -> SteamDlcResult;
        open_steam_dlc_page(game_id: &str) -> ();
    }
}

unsupported_seam! {
    impl UpgradesApi for UnsupportedUpgrades {
        fn is_busy_for(&self, _game_id: &str) -> bool {
            UnsupportedUpgrades::busy_for(self)
        }
    }
    refuses {
        upgrade_status(game_id: &str) -> UpgradeStatus;
        run_upgrade(game_id: &str, action: UpgradeAction) -> UpgradeStatus;
        cancel_upgrade(game_id: &str) -> ();
    }
}

unsupported_seam! {
    impl UpdatesApi for UnsupportedUpdates {
        fn status(&self) -> UpdateStatus {
            UnsupportedUpdates::status(self)
        }

        async fn check(&self) -> anyhow::Result<UpdateStatus> {
            Ok(UnsupportedUpdates::check(self).await)
        }

        async fn download(&self) -> anyhow::Result<UpdateStatus> {
            Ok(UnsupportedUpdates::download(self).await)
        }

        /// The same status: an APK is updated by installing the new one ([`UnsupportedUpdates::install`]).
        fn install(&self) -> anyhow::Result<UpdateStatus> {
            Ok(UnsupportedUpdates::status(self))
        }
    }
    refuses {}
}

unsupported_seam! {
    impl ControllerWakeApi for UnsupportedControllerWake {
        async fn status(&self) -> anyhow::Result<ControllerWakeStatus> {
            Ok(UnsupportedControllerWake::status(self).await)
        }
    }
    refuses {}
}

unsupported_seam! {
    impl RecompApi for UnsupportedRecomp {
        async fn get_game_recomps(&self, _game_id: &str) -> anyhow::Result<Option<GameRecomps>> {
            Ok(UnsupportedRecomp::get_game_recomps(self).await)
        }

        async fn check_recomp_updates(&self) -> anyhow::Result<IndexMap<String, String>> {
            Ok(UnsupportedRecomp::check_recomp_updates(self).await)
        }

        async fn get_recomp_image_offers(&self) -> anyhow::Result<Vec<RecompImageOffer>> {
            Ok(UnsupportedRecomp::get_recomp_image_offers(self))
        }

        async fn get_recomp_held_images(&self) -> anyhow::Result<Vec<RecompHeldImage>> {
            Ok(UnsupportedRecomp::get_recomp_held_images(self))
        }

        async fn get_recomp_settings(&self) -> anyhow::Result<RecompSettingsView> {
            Ok(UnsupportedRecomp::get_recomp_settings(self).await)
        }

        async fn browse_recomps(&self) -> anyhow::Result<RecompBrowseView> {
            Ok(UnsupportedRecomp::browse_recomps(self).await)
        }

        async fn read_recomp_clipboard(&self) -> anyhow::Result<String> {
            Ok(UnsupportedRecomp::read_recomp_clipboard(self).await)
        }

        async fn refresh_recomp_catalog(&self) -> anyhow::Result<RecompCatalogStatus> {
            Ok(UnsupportedRecomp::refresh_recomp_catalog(self).await)
        }

        async fn install_root(&self) -> anyhow::Result<PathBuf> {
            Ok(PathBuf::from(UnsupportedRecomp::install_root(self).await))
        }
    }
    refuses {
        set_preferred_recomp(game_id: &str, recomp_id: &str) -> ();
        install_recomp(recomp_id: &str, tag: Option<&str>) -> ();
        update_recomp(recomp_id: &str) -> ();
        set_recomp_version(recomp_id: &str, tag: Option<&str>) -> ();
        update_all_recomps() -> ();
        uninstall_recomp(recomp_id: &str) -> ();
        launch_recomp(game_id: &str, recomp_id: Option<&str>) -> RecompLaunchResult;
        get_recomp_releases(recomp_id: &str) -> Vec<RecompRelease>;
        get_recomp_readme(recomp_id: &str) -> String;
        pick_recomp_game_file(game_id: &str, recomp_id: &str, need_id: &str) -> Vec<GameFileState>;
        set_recomp_game_file(
            game_id: &str,
            recomp_id: &str,
            need_id: &str,
            path: Option<&str>
        ) -> Vec<GameFileState>;
        list_recomp_executables(recomp_id: &str) -> RecompExecutables;
        set_recomp_executable(recomp_id: &str, path: Option<&str>) -> RecompExecutables;
        pick_recomp_executable(recomp_id: &str) -> RecompExecutables;
        answer_recomp_image_offer(key: &str, answer: RecompImageOfferAnswer) -> RecompAnswerResult;
        ask_recomp_image_delete(game_id: &str, recomp_id: &str) -> RecompImageOffer;
        answer_recomp_held_image(hold_id: &str, answer: RecompHeldAnswer) -> RecompAnswerResult;
        set_recomp_favorite(recomp_id: &str, favorite: bool) -> ();
        add_recomp_to_library(recomp_id: &str) -> String;
        check_recomp_repo(url: &str) -> RecompRepoCheck;
        add_recomp(input: RecompAddInput) -> AddRecompResult;
        remove_added_recomp(recomp_id: &str, uninstall: bool) -> ();
        scan_recomp_import(paths: Option<&[String]>) -> Option<RecompImportScan>;
        import_recomps(items: &[RecompImportRequest]) -> RecompImportResult;
        cancel_recomp_import() -> ();
        set_recomp_auto_update(recomp_id: &str, on: bool) -> ();
        set_recomp_save_paths(recomp_id: &str, paths: Option<&[String]>) -> Vec<String>;
        add_recomp_save_folder(recomp_id: &str, path: Option<&str>) -> Vec<String>;
        get_recomp_saves(recomp_id: &str) -> RecompSaves;
        find_recomp_save_folders(recomp_id: &str) -> RecompSaves;
        set_recomp_cloud(recomp_id: &str, enabled: bool) -> ();
        sync_recomp_saves(recomp_id: &str) -> RecompCloudState;
        resolve_recomp_conflict(recomp_id: &str, keep: SaveConflictKeep) -> RecompCloudState;
        open_recomp_folder(recomp_id: &str, which: RecompFolderKind) -> ();
    }
}

unsupported_seam! {
    impl PcSavesApi for UnsupportedPcSaves {
        async fn view(&self, _game_id: &str) -> anyhow::Result<Option<PcSaveView>> {
            Ok(UnsupportedPcSaves::view(self).await)
        }
    }
    refuses {
        inspect(game_id: &str, path: &str) -> PcSaveFolderCheck;
        set_folder(game_id: &str, path: Option<&str>) -> PcSaveView;
        sync_now(game_id: &str) -> PcSaveView;
        resolve(game_id: &str, keep: SaveConflictKeep) -> PcSaveView;
        answer_copy(game_id: &str, use_: bool) -> PcSaveView;
    }
}

unsupported_seam! {
    impl VrModsApi for UnsupportedVrMods {
        async fn get_vr_mods(&self) -> anyhow::Result<VrModsView> {
            Ok(UnsupportedVrMods::get_vr_mods(self).await)
        }

        async fn check_vr_mod_updates(&self) -> anyhow::Result<IndexMap<String, String>> {
            Ok(UnsupportedVrMods::check_vr_mod_updates(self).await)
        }
    }
    refuses {
        get_vr_mod_releases(mod_id: &str) -> Vec<VrModRelease>;
        get_vr_mod_readme(mod_id: &str) -> String;
        download_vr_mod(mod_id: &str, tag: Option<&str>) -> ();
        update_vr_mod(mod_id: &str) -> ();
        remove_vr_mod(mod_id: &str) -> ();
        open_vr_mod_folder(mod_id: Option<&str>) -> ();
    }
}

unsupported_seam! {
    impl StreamingApi for UnsupportedStreaming {
        async fn status(&self) -> anyhow::Result<StreamingStatus> {
            Ok(UnsupportedStreaming::status(self).await)
        }

        async fn find_hosts(&self) -> anyhow::Result<Vec<DiscoveredHost>> {
            Ok(UnsupportedStreaming::find_hosts(self).await)
        }

        async fn first_start_hosts(&self) -> anyhow::Result<Vec<DiscoveredHost>> {
            Ok(UnsupportedStreaming::first_start_hosts(self).await)
        }

        async fn remote_library(&self) -> anyhow::Result<RemoteLibrary> {
            Ok(UnsupportedStreaming::remote_library(self))
        }

        async fn refresh_remote_library(&self) -> anyhow::Result<RemoteLibrary> {
            Ok(UnsupportedStreaming::refresh_remote_library(self).await)
        }

        async fn stop_stream(&self) -> anyhow::Result<()> {
            UnsupportedStreaming::stop_stream(self).await;
            Ok(())
        }

        async fn remote_game_base(&self, _game_id: &str) -> anyhow::Result<Option<Game>> {
            Ok(UnsupportedStreaming::remote_game_base(self).await)
        }

        async fn scan_hosts(&self) -> anyhow::Result<()> {
            UnsupportedStreaming::scan_hosts(self).await;
            Ok(())
        }

        async fn achievements_for(
            &self,
            _game_id: &str,
        ) -> anyhow::Result<Option<AchievementsInfo>> {
            Ok(UnsupportedStreaming::achievements_for(self).await)
        }
    }
    refuses {
        start_pairing() -> StreamingStatus;
        cancel_pairing() -> StreamingStatus;
        remove_client(client_id: &str) -> StreamingStatus;
        pair_host(address: &str, pin: &str) -> PairedHost;
        remove_host(host_id: &str) -> StreamingStatus;
        set_host_address(host_id: &str, address: Option<&str>) -> StreamingStatus;
        stream_game(game_id: &str, host_id: Option<&str>) -> ();
        set_remote_favorite(game_id: &str, favorite: bool) -> ();
        download_remote_rom(game_id: &str) -> ();
        cancel_remote_rom_download(game_id: &str) -> ();
    }
}

// PORT-NOTE: `performance`, `memory`, `extras` and `intel` were plain functions of the stand-in in TypeScript while
// the handlers read them as services (`overlay.performance.refresh()`), so asking for one of those statuses failed
// with a TypeError. The statuses the stand-in was given are answered here; the setters are refused.
unsupported_seam! {
    impl OverlayApi for UnsupportedOverlay {
        fn home_status(&self) -> HomeButtonStatus {
            home_button_off()
        }

        fn start_capture(&self) {}

        fn stop_capture(&self) {}

        async fn open(&self) -> anyhow::Result<()> {
            UnsupportedOverlay::open(self).await;
            Ok(())
        }

        async fn close(&self) -> anyhow::Result<()> {
            UnsupportedOverlay::close(self).await;
            Ok(())
        }

        fn overlay_state(&self) -> OverlayState {
            UnsupportedOverlay::overlay_state(self)
        }

        fn overlay_window(&self) -> Option<BrowserWindow> {
            None
        }

        async fn show_play_out(&self) -> anyhow::Result<()> {
            UnsupportedOverlay::show_play_out(self).await;
            Ok(())
        }

        async fn quit_running_game(&self) -> anyhow::Result<bool> {
            Ok(UnsupportedOverlay::quit_running_game(self).await)
        }

        async fn apply_power_profile(
            &self,
            _profile: Option<PowerChoice>,
            _for_game: Option<Option<&str>>,
            _target_fps: Option<u32>,
        ) -> anyhow::Result<PerformanceStatus> {
            Ok(UnsupportedOverlay::apply_power_profile(self).await)
        }

        async fn display(&self) -> anyhow::Result<Option<DisplayStatus>> {
            Ok(UnsupportedOverlay::display(self).await)
        }

        async fn media_session(&self) -> anyhow::Result<Option<MediaSession>> {
            Ok(UnsupportedOverlay::media_session(self).await)
        }

        async fn media_control(
            &self,
            _action: MediaAction,
        ) -> anyhow::Result<Option<MediaSession>> {
            Ok(UnsupportedOverlay::media_control(self).await)
        }

        async fn music_library(&self) -> anyhow::Result<MusicLibrary> {
            Ok(UnsupportedOverlay::music_library(self).await)
        }

        async fn performance_refresh(&self) -> anyhow::Result<PerformanceStatus> {
            Ok(UnsupportedOverlay::performance(self).await)
        }

        fn memory_status(&self) -> MemoryStatus {
            memory_off()
        }

        async fn extras_status(&self) -> anyhow::Result<OverlayExtrasStatus> {
            Ok(UnsupportedOverlay::extras(self).await)
        }

        async fn extras_live_stats(&self) -> anyhow::Result<LiveStats> {
            Ok(UnsupportedOverlay::live_stats(self).await)
        }

        async fn intel_status(&self) -> anyhow::Result<IntelGraphicsStatus> {
            Ok(UnsupportedOverlay::intel(self).await)
        }
    }
    refuses {
        remove_power_helper() -> PerformanceStatus;
        set_display_mode(mode: DisplayMode) -> Option<DisplayStatus>;
        performance_install_helper() -> PerformanceStatus;
        memory_free_now() -> MemoryStatus;
        extras_set_frame_limit(fps: u32) -> OverlayExtrasStatus;
        extras_set_sync(enabled: bool) -> OverlayExtrasStatus;
        extras_set_perf_overlay(level: PerfOverlayLevel) -> OverlayExtrasStatus;
        extras_set_auto_hdr(enabled: bool) -> OverlayExtrasStatus;
        extras_set_cpu_boost(enabled: bool) -> OverlayExtrasStatus;
        intel_set_endurance_gaming(value: &str) -> IntelGraphicsStatus;
    }
}

unsupported_seam! {
    impl FriendsApi for UnsupportedFriends {
        async fn list(
            &self,
            _options: Option<GetSteamFriendsOptions>,
        ) -> anyhow::Result<SteamFriendsStatus> {
            Ok(UnsupportedFriends::list(self).await)
        }
    }
    refuses {
        message(steam_id: &str) -> ();
    }
}

unsupported_seam! {
    impl WebViewerApi for UnsupportedWebViewer {
        // Nothing is open: closing, moving and hiding the viewer have nothing to do.
        fn close(&self) {}

        fn set_bounds(&self, _bounds: WebViewerBounds) {}

        fn set_visible(&self, _visible: bool) {}
    }
    refuses {
        open(kind: SteamLinkKind, app_id: i64) -> WebViewerState;
        action(action: WebViewerAction) -> ();
        scroll(delta_y: f64) -> ();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::apps::{create_android_apps_provider, CreateAndroidAppsProviderOptions};
    use crate::backend::emulation::{create_android_emulation, CreateAndroidEmulationOptions};
    use crate::backend::native::{call_sync_as, NativeInfo};
    use crate::backend::native_fake::{create_fake_native, FakeNative, EXTERNAL};
    use crate::backend::system::{create_android_system, CreateAndroidSystemOptions};
    use crate::backend::test_support::{rom_game, system, TestCatalog, TestLibrary, TestSettings};
    use parking_lot::Mutex;
    use playout_core::emulation::types::EmulationService;
    use playout_core::logger::Logger;
    use playout_core::providers::types::ManualProvider;
    use playout_shared::types::LaunchErrorKind;
    use serde_json::json;

    fn info(native: &FakeNative) -> NativeInfo {
        call_sync_as(native, "sys.info", vec![]).unwrap()
    }

    fn unsupported() -> UnsupportedServices {
        let native = create_fake_native();
        unsupported_services(UnsupportedDeps {
            info: info(&native),
            native,
            settings: TestSettings::new(),
            library: TestLibrary::new(vec![rom_game("rom:snes:1", "snes", "/r/a.sfc")]),
        })
    }

    fn core_context(
        progress: core_providers::ScanProgress,
        roms_root: Option<String>,
    ) -> core_providers::ScanContext {
        let mut settings = playout_shared::defaults::default_settings();
        settings.library.roms_root = roms_root;
        core_providers::ScanContext {
            settings,
            log: Logger::silent(),
            resources_dir: PathBuf::from("/resources"),
            progress,
        }
    }

    fn refusal<T>(answer: anyhow::Result<T>) -> String {
        answer.err().map(|err| err.to_string()).unwrap_or_default()
    }

    #[tokio::test]
    async fn the_apps_are_the_shared_code_s_manual_provider() {
        let native = create_fake_native();
        let apps = create_android_apps_provider(CreateAndroidAppsProviderOptions {
            native: native.clone(),
            library: TestLibrary::new(vec![]),
            media_temp_dir: "/cache/app-art".into(),
        });
        let manual: Arc<dyn ManualProvider> = apps.clone();
        assert_eq!(manual.id(), SourceId::Manual);
        assert_eq!(manual.name(), "Android games");
        assert_eq!(manual.platforms()[0].id, "android");
        assert!(manual.detect_client().await.unwrap().installed);
        assert!(!manual.scans_without_client() && manual.unreachable_roots().is_empty());

        let seen: Arc<Mutex<Vec<(usize, String)>>> = Arc::default();
        let ctx = core_context(
            {
                let seen = seen.clone();
                Arc::new(move |found: usize, message: Option<&str>| {
                    seen.lock().push((found, message.unwrap_or("").to_string()))
                })
            },
            None,
        );
        let scanned = manual.scan_installed(&ctx).await.unwrap();
        assert_eq!(scanned.len(), 8);
        assert_eq!(seen.lock().len(), 8);
        assert_eq!(seen.lock()[0], (1, "Brawl Stars".to_string()));

        let added = manual
            .add_game(core_providers::ManualGameInput {
                exe_path: "android-app://com.android.chrome".to_string(),
                title: Some("The web".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(added.external_id, "com.android.chrome");
        assert_eq!(added.title, "The web");
        assert!(manual.scan_folder("/x").await.unwrap().is_empty());
        let game = rom_game("rom:snes:1", "snes", "/r/a.sfc");
        assert!(manual.find_programs(&game).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_emulators_are_the_shared_code_s_emulation_service() {
        let native = create_fake_native();
        let settings = TestSettings::new();
        let info = info(&native);
        let emulation: Arc<dyn EmulationService> =
            create_android_emulation(CreateAndroidEmulationOptions {
                native,
                settings,
                catalog: TestCatalog::new(vec![system(
                    "psp",
                    "PSP",
                    &[("ppsspp", "PPSSPP", "%EMULATOR_PPSSPP% %DATA%=%ROM%")],
                )]),
                info,
            });
        assert_eq!(emulation.systems().len(), 1);
        assert_eq!(emulation.find_system("psp").unwrap().name, "PSP");
        let counts = IndexMap::from([("psp".to_string(), 3)]);
        let infos = emulation.system_infos(&counts).await.unwrap();
        assert_eq!(infos[0].game_count, 3);
        assert!(!emulation.emulators().await.unwrap().is_empty());

        // Without a ROM folder there is nothing to look through.
        let ctx = core_context(Arc::new(|_, _| {}), None);
        assert_eq!(
            emulation.scan_roms(&ctx).await.unwrap(),
            core_emulation::ScanRomsResult::default()
        );

        // Command lines are Windows' way to start an emulator.
        let game = rom_game("rom:psp:1", "psp", &format!("{EXTERNAL}/ROMs/psp/a.iso"));
        let error = emulation.resolve_launch(&game, None).await.unwrap_err();
        assert_eq!(error.kind, LaunchErrorKind::Failed);
        assert_eq!(error.message, "Command lines are not used on Android.");
    }

    #[tokio::test]
    async fn the_system_s_errors_are_the_shell_s() {
        let native = create_fake_native();
        let system: Arc<dyn SystemApi> = create_android_system(CreateAndroidSystemOptions {
            native: native.clone(),
        });
        assert!(system.status().await.unwrap().network.connected);
        system.set_volume(30.0).await.unwrap();
        assert_eq!(native.calls_of("sys.setVolume"), [[json!(30.0)]]);
        native.answer_with("sys.setBrightness", |_| {
            Err(crate::backend::native::NativeError::new(
                "EACCES",
                "PlayOut may not change the brightness",
            ))
        });
        assert_eq!(
            refusal(system.set_brightness(50.0).await),
            "PlayOut may not change the brightness"
        );
        assert_eq!(
            refusal(system.set_power_mode(PowerMode::Balanced).await),
            "Android has no power modes to switch between."
        );
    }

    #[tokio::test]
    async fn a_windows_only_service_answers_or_refuses_through_its_seam() {
        let s = unsupported();

        let accounts: Arc<dyn AccountsApi> = Arc::new(s.accounts.clone());
        assert_eq!(
            accounts.get_accounts().await.unwrap().len(),
            StoreSourceId::ALL.len()
        );
        assert!(accounts
            .import_owned(None)
            .await
            .unwrap()
            .sources
            .is_empty());
        assert_eq!(
            refusal(accounts.sign_in(StoreSourceId::Steam).await),
            "Store accounts is not available in PlayOut for Android."
        );

        let achievements: Arc<dyn AchievementsApi> = Arc::new(s.achievements.clone());
        assert_eq!(achievements.get("g").await.unwrap(), None);
        assert_eq!(
            achievements.get_remote("remote:h:g").await.unwrap(),
            RemoteRomRead::None
        );

        let sizes: Arc<dyn InstallSizesApi> = Arc::new(s.install_sizes.clone());
        assert_eq!(
            sizes.refresh("rom:snes:1").await.unwrap().unwrap().id,
            "rom:snes:1"
        );

        let installs: Arc<dyn InstallsApi> = Arc::new(s.installs.clone());
        installs.pause_install(None);
        installs.move_in_install_queue("g", 1);
        assert!(installs.get_installs().is_empty());
        assert_eq!(
            refusal(installs.install_game("steam:1").await),
            "Installs is not available in PlayOut for Android."
        );

        let updates: Arc<dyn UpdatesApi> = Arc::new(s.updates.clone());
        assert_eq!(updates.install().unwrap(), updates.status());

        let recomp: Arc<dyn RecompApi> = Arc::new(s.recomp.clone());
        assert_eq!(recomp.install_root().await.unwrap(), PathBuf::new());
        assert_eq!(recomp.browse_recomps().await.unwrap().new_count, 0);
        assert_eq!(
            refusal(recomp.install_recomp("x", None).await),
            "Recompilations is not available in PlayOut for Android."
        );

        let streaming: Arc<dyn StreamingApi> = Arc::new(s.streaming.clone());
        assert!(streaming.remote_library().await.unwrap().games.is_empty());
        streaming.stop_stream().await.unwrap();
        assert_eq!(
            refusal(streaming.pair_host("192.168.1.2", "1234").await),
            "Streaming is not available in PlayOut for Android."
        );

        let party: Arc<dyn PeerPartyApi> = Arc::new(s.peer_party.clone());
        assert_eq!(
            party.play_offline("g", None).await.unwrap(),
            OfflinePlayOutcome::Normal { notice: None }
        );
        assert!(party.session().is_none());

        let upgrades: Arc<dyn UpgradesApi> = Arc::new(s.upgrades.clone());
        assert!(!upgrades.is_busy_for("g"));
        let convert: Arc<dyn ConvertApi> = Arc::new(s.convert.clone());
        assert!(!convert.status().await.unwrap().running);
        convert.stop().await;
    }

    #[tokio::test]
    async fn the_overlay_is_off_and_its_controls_are_refused() {
        let s = unsupported();
        let overlay: Arc<dyn OverlayApi> = Arc::new(s.overlay.clone());
        assert_eq!(overlay.home_status(), s.overlay.home_status().await);
        assert_eq!(overlay.memory_status(), s.overlay.memory().await);
        assert!(!overlay.overlay_state().open);
        assert!(overlay.overlay_window().is_none());
        assert_eq!(
            overlay.performance_refresh().await.unwrap(),
            s.overlay.performance().await
        );
        assert_eq!(
            overlay.extras_status().await.unwrap(),
            s.overlay.extras().await
        );
        assert_eq!(overlay.display().await.unwrap(), None);
        assert!(!overlay.quit_running_game().await.unwrap());
        overlay.open().await.unwrap();
        let mode = DisplayMode {
            width: 1280,
            height: 720,
            hz: 60.0,
        };
        for refused in [
            refusal(overlay.set_display_mode(mode).await),
            refusal(overlay.extras_set_sync(true).await),
            refusal(overlay.memory_free_now().await),
            refusal(overlay.performance_install_helper().await),
        ] {
            assert_eq!(
                refused,
                "The overlay is not available in PlayOut for Android."
            );
        }
    }
}
