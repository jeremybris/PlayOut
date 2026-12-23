// The services of main/ipc/handlers.ts AppServices that exist only on Windows (store clients and accounts, PeerParty,
// DLSS / OptiScaler upgrades, recompilations, VR mods, Sunshine / Moonlight streaming, the in-game overlay,
// the installer-based updater...). The shared handlers still call them, so each one answers what "nothing here"
// looks like on Windows: an empty list, a status that says unavailable, or an error for an action the Android UI
// does not offer (the UI's platform check hides those entries).
//
// PORT-NOTE: TypeScript built each service as an object behind a Proxy: the listed methods answered, any other
// method name threw "<name> is not available in PlayOut for Android.". Rust has no catch-all method, so each
// service is a struct with the listed methods, and `unavailable()` is the error of every other one (core_services.rs
// answers it for the methods of the real service that are not listed here).

use std::sync::Arc;

use indexmap::IndexMap;
use playout_shared::controller_wake::{ControllerWakeStatus, ControllerWakeStep};
use playout_shared::convert::{ConvertMissing, ConvertStatus};
use playout_shared::friends::SteamFriendsStatus;
use playout_shared::memory::{MemoryStatus, MemorySystemTier};
use playout_shared::overlay::{
    DisplayStatus, HomeButtonStatus, HomeButtonStatusReader, HomeButtonStatusReaderState,
    MediaSession, MusicLibrary, OverlayState, OverrideStatus, OverrideStatusState,
    PerformanceStatus, WattsBackendStatus, WattsBackendStatusState,
};
use playout_shared::overlay_extras::{
    AutoHdrStatus, CpuBoostStatus, FrameLimitStatus, IntelGraphicsStatus, LiveStats,
    OverlayExtrasStatus, PerfOverlayLevel, PerfOverlayStatus, RtssStatus, RtssStatusState,
    SyncRefreshStatus,
};
use playout_shared::pc_saves::PcSaveView;
use playout_shared::peerparty::{
    OfflineModeStatus, OfflinePlayOutcome, PeerPartyCompatible, PeerPartyInviteResult,
    PeerPartyInviteResultResult, PeerPartyOverlayStatus, PeerPartyOverlayStatusLan,
    PeerPartySession, PeerPartyStatus,
};
use playout_shared::recomp::{
    GameRecomps, RecompBrowseView, RecompCatalogFetchedAt, RecompCatalogStatus, RecompHeldImage,
    RecompImageOffer, RecompSettingsView,
};
use playout_shared::types::{
    AccountStatus, AchievementsInfo, DiscoveredHost, EmulatorSetupProgress, EmulatorSetupStatus,
    Game, ImportOwnedResult, InstallProgress, InstallQueueEntry, RemoteLibrary,
    RetroAchievementsStatus, RetroAchievementsStatusState, SteamScreenshot, StorageDrive,
    StoreSourceId, StreamingClientStatus, StreamingHostStatus, StreamingHostStatusPortForwarding,
    StreamingHostStatusPortForwardingState, StreamingHostStatusState, StreamingStatus,
    StreamingToolStatus, StreamingToolStatusState, UpdateState, UpdateStatus,
};
use playout_shared::vr_mods::VrModsView;

use super::native::{call_as, NativeBridge, NativeInfo};
use super::shared::{LibraryAccess, SettingsAccess};
use crate::js::{iso_of_ms, now_ms};

pub const RELEASES_URL: &str = "https://github.com/jeremybris/PlayOut/releases";
pub const WINDOWS_ONLY: &str = "This is part of PlayOut for Windows.";

/// The error of a method a Windows-only service does not answer on Android (the UI shows a failed action as a
/// toast; nothing crashes on a method that is not there).
pub fn not_available(name: &str) -> anyhow::Error {
    anyhow::anyhow!("{name} is not available in PlayOut for Android.")
}

/// A Windows-only service as it answers on Android.
pub trait UnsupportedService {
    /// The service's name in the "not available" message.
    const NAME: &'static str;

    /// The error of every method of the service that is not answered here.
    fn unavailable(&self) -> anyhow::Error {
        not_available(Self::NAME)
    }
}

macro_rules! unsupported_service {
    ($(#[$meta:meta])* $name:ident, $label:literal) => {
        $(#[$meta])*
        #[derive(Clone)]
        pub struct $name {
            // Only some of the services read what they were made over.
            #[allow(dead_code)]
            deps: Arc<UnsupportedDeps>,
        }

        impl UnsupportedService for $name {
            const NAME: &'static str = $label;
        }
    };
}

pub struct UnsupportedDeps {
    pub native: Arc<dyn NativeBridge>,
    pub settings: Arc<dyn SettingsAccess>,
    pub library: Arc<dyn LibraryAccess>,
    pub info: NativeInfo,
}

impl UnsupportedDeps {
    fn emulation_dir(&self) -> String {
        self.settings
            .get()
            .library
            .emulation_dir
            .unwrap_or_else(|| format!("{}/Emulation", self.info.external_dir))
    }

    fn update_status(&self) -> UpdateStatus {
        UpdateStatus {
            state: UpdateState::Unsupported,
            current_version: self.info.version.clone(),
            version: None,
            manual: true,
            release_url: RELEASES_URL.to_string(),
            percent: None,
            bytes_done: None,
            bytes_total: None,
            bytes_per_second: None,
            message: None,
        }
    }
}

fn retro() -> RetroAchievementsStatus {
    RetroAchievementsStatus {
        state: RetroAchievementsStatusState::SignedOut,
        user: None,
        avatar: None,
        points: None,
        softcore_points: None,
        matched: None,
        roms: None,
        synced_at: None,
        message: None,
        revision: 0,
    }
}

fn remote_library() -> RemoteLibrary {
    RemoteLibrary {
        games: Vec::new(),
        also_on_host: IndexMap::new(),
        recomp_sources: None,
        updated_at: iso_of_ms(0),
    }
}

fn tool_missing() -> StreamingToolStatus {
    StreamingToolStatus {
        state: StreamingToolStatusState::Missing,
        version: None,
        percent: None,
        error: None,
    }
}

fn streaming() -> StreamingStatus {
    StreamingStatus {
        host: StreamingHostStatus {
            enabled: false,
            state: StreamingHostStatusState::Off,
            listening: false,
            error: None,
            sunshine: tool_missing(),
            port_forwarding: StreamingHostStatusPortForwarding {
                state: StreamingHostStatusPortForwardingState::Off,
                external_ip: None,
                error: None,
            },
            lan_addresses: Vec::new(),
            port: 0,
            pairing: None,
            locked_until: None,
            clients: Vec::new(),
            controller_driver: false,
            streaming: None,
        },
        client: StreamingClientStatus {
            moonlight: tool_missing(),
            hosts: Vec::new(),
        },
    }
}

fn peer_party(game_id: &str) -> PeerPartyStatus {
    PeerPartyStatus {
        game_id: game_id.to_string(),
        supported: false,
        checking: false,
        services: Vec::new(),
        blocked: None,
        reason: None,
        anti_cheat: Vec::new(),
        exe: None,
        installed_version: None,
        busy: None,
        running: false,
        offline: None,
    }
}

fn offline_status() -> OfflineModeStatus {
    OfflineModeStatus {
        installed: false,
        name: None,
        commit: None,
        checked_at: None,
        progress: None,
        error: None,
    }
}

fn catalog() -> RecompCatalogStatus {
    RecompCatalogStatus {
        fetched_at: RecompCatalogFetchedAt {
            decomp_buddy: None,
            recomplauncher: None,
        },
        entries: 0,
        titles: 0,
        matched_games: 0,
        new_entries: None,
        offline: Vec::new(),
        refreshing: false,
    }
}

fn extras() -> OverlayExtrasStatus {
    OverlayExtrasStatus {
        rtss: RtssStatus {
            state: RtssStatusState::Missing,
            version: None,
        },
        rtss_tiles: false,
        osd_tile: false,
        frame_limit: FrameLimitStatus {
            available: false,
            reason: None,
            fps: 0,
            chosen: 0,
            options: Vec::new(),
            exe: None,
            game_id: None,
        },
        sync: SyncRefreshStatus {
            enabled: false,
            available: false,
            reason: None,
            hz: None,
        },
        perf_overlay: PerfOverlayStatus {
            level: PerfOverlayLevel::Off,
            available: false,
            reason: None,
            drawing: false,
        },
        auto_hdr: AutoHdrStatus {
            enabled: None,
            hdr_on: None,
            available: false,
            reason: None,
            note: String::new(),
        },
        cpu_boost: CpuBoostStatus {
            enabled: false,
            available: false,
            reason: None,
            profile: None,
            overridden: false,
        },
        clash: None,
    }
}

fn performance() -> PerformanceStatus {
    PerformanceStatus {
        active: None,
        source: None,
        game_id: None,
        game_profile: None,
        game_target_fps: None,
        watts: WattsBackendStatus {
            state: WattsBackendStatusState::Unsupported,
            method: None,
            cpu: None,
            min_watts: None,
            max_watts: None,
            current_watts: None,
            helper_version: None,
            message: None,
        },
        helper: None,
        dynamic: None,
        error: None,
    }
}

/// `overlay.memory()`: nothing is freed for a game on Android.
pub(super) fn memory_off() -> MemoryStatus {
    MemoryStatus {
        enabled: false,
        running: false,
        system_wide: MemorySystemTier::Unavailable,
        last: None,
    }
}

/// `overlay.homeStatus()`: the controllers' home button is Android's own.
pub(super) fn home_button_off() -> HomeButtonStatus {
    let off = || OverrideStatus {
        state: OverrideStatusState::Off,
        message: None,
    };
    HomeButtonStatus {
        enabled: false,
        reader: HomeButtonStatusReader {
            state: HomeButtonStatusReaderState::Unavailable,
            message: Some(WINDOWS_ONLY.to_string()),
        },
        pads: Vec::new(),
        steam: off(),
        game_bar: off(),
        clash: None,
    }
}

unsupported_service!(
    /// Emulators are installed from an app store, not by PlayOut.
    UnsupportedEmulatorSetup,
    "Emulator setup"
);

impl UnsupportedEmulatorSetup {
    pub fn status(&self) -> EmulatorSetupStatus {
        let emulation_dir = self.deps.emulation_dir();
        EmulatorSetupStatus {
            root: String::new(),
            bios_dir: format!("{emulation_dir}/bios"),
            emulation_dir,
            items: Vec::new(),
            progress: EmulatorSetupProgress {
                done: 0,
                total: 0,
                stage: None,
                current: None,
                bytes_done: None,
                bytes_total: None,
                files_done: None,
                files_total: None,
            },
            notices: Vec::new(),
            last_update: None,
        }
    }

    pub fn managed_exe(&self) -> Option<String> {
        None
    }

    pub async fn startup(&self) {}
}

unsupported_service!(UnsupportedAccounts, "Store accounts");

impl UnsupportedAccounts {
    pub async fn get_accounts(&self) -> Vec<AccountStatus> {
        StoreSourceId::ALL
            .iter()
            .map(|source| AccountStatus {
                source: *source,
                supported: false,
                reason: Some(WINDOWS_ONLY.to_string()),
                signed_in: false,
                display_name: None,
                last_import_at: None,
                last_import_count: None,
                importing: false,
                via_settings: None,
                error: None,
                error_kind: None,
            })
            .collect()
    }

    pub async fn import_owned(&self) -> ImportOwnedResult {
        ImportOwnedResult {
            sources: Vec::new(),
        }
    }
}

unsupported_service!(UnsupportedAchievements, "Achievements");

impl UnsupportedAchievements {
    pub async fn get(&self) -> Option<AchievementsInfo> {
        None
    }

    pub async fn get_remote(&self) -> Option<AchievementsInfo> {
        None
    }

    pub fn retro_status(&self) -> RetroAchievementsStatus {
        retro()
    }

    pub async fn sync_retro(&self) -> RetroAchievementsStatus {
        retro()
    }

    pub async fn recomp_changed(&self) {}
}

unsupported_service!(UnsupportedInstallSizes, "Install sizes");

impl UnsupportedInstallSizes {
    pub async fn refresh(&self, id: &str) -> Option<Game> {
        self.deps.library.get_game_view(id)
    }
}

unsupported_service!(UnsupportedInstalls, "Installs");

impl UnsupportedInstalls {
    pub fn get_installs(&self) -> Vec<InstallProgress> {
        Vec::new()
    }

    pub fn get_install_queue(&self) -> Vec<InstallQueueEntry> {
        Vec::new()
    }

    pub fn cancel_install_tracking(&self) {}

    pub fn remove_from_install_queue(&self) {}

    pub fn move_in_install_queue(&self) {}

    pub fn pause_install(&self) {}

    pub fn resume_install(&self) {}
}

unsupported_service!(UnsupportedUpdates, "Updates");

impl UnsupportedUpdates {
    pub fn status(&self) -> UpdateStatus {
        self.deps.update_status()
    }

    pub async fn check(&self) -> UpdateStatus {
        self.deps.update_status()
    }

    pub async fn download(&self) -> UpdateStatus {
        self.deps.update_status()
    }

    pub async fn install(&self) -> UpdateStatus {
        self.deps.update_status()
    }
}

unsupported_service!(UnsupportedPeerParty, "PeerParty");

impl UnsupportedPeerParty {
    pub async fn status(&self, game_id: &str) -> PeerPartyStatus {
        peer_party(game_id)
    }

    pub async fn compatible(&self) -> PeerPartyCompatible {
        PeerPartyCompatible {
            ids: Vec::new(),
            scanning: false,
        }
    }

    pub fn session(&self) -> Option<PeerPartySession> {
        None
    }

    // Offline Mode is a desktop feature (host caps): Play always starts the game normally here.
    pub async fn play_offline(&self) -> OfflinePlayOutcome {
        OfflinePlayOutcome::Normal { notice: None }
    }

    pub async fn offline_status(&self) -> OfflineModeStatus {
        offline_status()
    }

    pub async fn refresh_offline(&self) -> OfflineModeStatus {
        offline_status()
    }
}

unsupported_service!(UnsupportedPeerPartyOverlay, "PeerParty");

impl UnsupportedPeerPartyOverlay {
    pub async fn status(&self) -> PeerPartyOverlayStatus {
        PeerPartyOverlayStatus {
            active: false,
            game_title: None,
            lan: PeerPartyOverlayStatusLan::Off,
            players: None,
            mode: None,
            split_players: None,
        }
    }

    pub async fn invite(&self) -> PeerPartyInviteResult {
        PeerPartyInviteResult {
            result: PeerPartyInviteResultResult::None,
            message: None,
        }
    }
}

unsupported_service!(UnsupportedConvert, "Convert");

impl UnsupportedConvert {
    pub fn status(&self) -> ConvertStatus {
        ConvertStatus {
            tool: None,
            downloading: None,
            running: false,
            items: Vec::new(),
            error: None,
        }
    }

    pub async fn check(&self) -> Vec<ConvertMissing> {
        Vec::new()
    }
}

unsupported_service!(UnsupportedRecomp, "Recompilations");

impl UnsupportedRecomp {
    pub async fn get_game_recomps(&self) -> Option<GameRecomps> {
        None
    }

    pub async fn get_recomp_settings(&self) -> RecompSettingsView {
        RecompSettingsView {
            catalog: catalog(),
            root: String::new(),
            saves_dir: String::new(),
            rows: Vec::new(),
            busy: Vec::new(),
        }
    }

    pub async fn browse_recomps(&self) -> RecompBrowseView {
        RecompBrowseView {
            catalog: catalog(),
            titles: Vec::new(),
            new_count: 0,
        }
    }

    pub async fn refresh_recomp_catalog(&self) -> RecompCatalogStatus {
        catalog()
    }

    pub fn get_recomp_image_offers(&self) -> Vec<RecompImageOffer> {
        Vec::new()
    }

    pub fn get_recomp_held_images(&self) -> Vec<RecompHeldImage> {
        Vec::new()
    }

    pub async fn check_recomp_updates(&self) -> IndexMap<String, String> {
        IndexMap::new()
    }

    pub async fn install_root(&self) -> String {
        String::new()
    }

    pub async fn read_recomp_clipboard(&self) -> String {
        call_as::<String>(&*self.deps.native, "sys.clipboard", vec![])
            .await
            .unwrap_or_default()
    }
}

unsupported_service!(UnsupportedPcSaves, "PC Saves");

impl UnsupportedPcSaves {
    pub async fn view(&self) -> Option<PcSaveView> {
        None
    }
}

unsupported_service!(UnsupportedVrMods, "VR mods");

impl UnsupportedVrMods {
    pub async fn get_vr_mods(&self) -> VrModsView {
        VrModsView {
            root: String::new(),
            source: String::new(),
            updated: None,
            mods: Vec::new(),
            installed: IndexMap::new(),
            updates: IndexMap::new(),
        }
    }

    pub async fn check_vr_mod_updates(&self) -> IndexMap<String, String> {
        IndexMap::new()
    }
}

unsupported_service!(UnsupportedStreaming, "Streaming");

impl UnsupportedStreaming {
    pub async fn status(&self) -> StreamingStatus {
        streaming()
    }

    pub fn remote_library(&self) -> RemoteLibrary {
        remote_library()
    }

    pub async fn refresh_remote_library(&self) -> RemoteLibrary {
        remote_library()
    }

    pub async fn find_hosts(&self) -> Vec<DiscoveredHost> {
        Vec::new()
    }

    pub async fn first_start_hosts(&self) -> Vec<DiscoveredHost> {
        Vec::new()
    }

    pub async fn scan_hosts(&self) {}

    pub async fn remote_game_base(&self) -> Option<Game> {
        None
    }

    pub async fn achievements_for(&self) -> Option<AchievementsInfo> {
        None
    }

    pub async fn stop_stream(&self) {}
}

unsupported_service!(UnsupportedLocalDelete, "Delete");
unsupported_service!(UnsupportedSteamDlc, "Steam DLC");
unsupported_service!(UnsupportedUpgrades, "Upgrades");

impl UnsupportedUpgrades {
    pub fn busy_for(&self) -> bool {
        false
    }
}

unsupported_service!(UnsupportedPs3Updates, "PS3 updates");
unsupported_service!(UnsupportedControllerWake, "Controller wake");

impl UnsupportedControllerWake {
    pub async fn status(&self) -> ControllerWakeStatus {
        ControllerWakeStatus {
            enabled: false,
            capable: Vec::new(),
            armed: Vec::new(),
            programmable: Vec::new(),
            readable: false,
            adapter: false,
            step: ControllerWakeStep::Idle,
        }
    }
}

unsupported_service!(UnsupportedOverlay, "The overlay");

impl UnsupportedOverlay {
    pub async fn home_status(&self) -> HomeButtonStatus {
        home_button_off()
    }

    pub fn overlay_state(&self) -> OverlayState {
        OverlayState {
            open: false,
            game_id: None,
            program: None,
            paused: None,
            ingame: None,
        }
    }

    /// There is no overlay window.
    pub fn overlay_window(&self) -> Option<()> {
        None
    }

    pub async fn performance(&self) -> PerformanceStatus {
        performance()
    }

    pub async fn apply_power_profile(&self) -> PerformanceStatus {
        performance()
    }

    pub async fn memory(&self) -> MemoryStatus {
        memory_off()
    }

    pub async fn display(&self) -> Option<DisplayStatus> {
        None
    }

    pub async fn extras(&self) -> OverlayExtrasStatus {
        extras()
    }

    pub async fn live_stats(&self) -> LiveStats {
        LiveStats {
            fps: None,
            frame_time_ms: None,
            fps_source: None,
            watts: None,
        }
    }

    pub async fn intel(&self) -> IntelGraphicsStatus {
        IntelGraphicsStatus {
            endurance_gaming: None,
            frame_gen_override: None,
        }
    }

    pub async fn media_session(&self) -> Option<MediaSession> {
        None
    }

    pub async fn media_control(&self) -> Option<MediaSession> {
        None
    }

    pub async fn music_library(&self) -> MusicLibrary {
        MusicLibrary {
            folder: None,
            tracks: Vec::new(),
        }
    }

    pub async fn open(&self) {}

    pub async fn close(&self) {}

    pub async fn show_play_out(&self) {}

    pub async fn quit_running_game(&self) -> bool {
        false
    }

    pub async fn start_capture(&self) {}

    pub async fn stop_capture(&self) {}
}

unsupported_service!(UnsupportedFriends, "Friends");

impl UnsupportedFriends {
    pub async fn list(&self) -> SteamFriendsStatus {
        SteamFriendsStatus {
            friends: Vec::new(),
            fetched_at: now_ms(),
            error: None,
        }
    }
}

unsupported_service!(UnsupportedWebViewer, "The web viewer");

impl UnsupportedWebViewer {
    pub async fn close(&self) {}

    pub async fn set_bounds(&self) {}

    pub async fn set_visible(&self) {}
}

unsupported_service!(UnsupportedSteamScreenshots, "Steam screenshots");

impl UnsupportedSteamScreenshots {
    pub async fn for_game(&self) -> Option<Vec<SteamScreenshot>> {
        None
    }
}

/// Every Windows-only service of the handlers' AppServices, as it answers on Android.
#[derive(Clone)]
pub struct UnsupportedServices {
    pub emulator_setup: UnsupportedEmulatorSetup,
    pub accounts: UnsupportedAccounts,
    pub achievements: UnsupportedAchievements,
    pub install_sizes: UnsupportedInstallSizes,
    pub installs: UnsupportedInstalls,
    pub updates: UnsupportedUpdates,
    pub peer_party: UnsupportedPeerParty,
    pub peer_party_overlay: UnsupportedPeerPartyOverlay,
    pub convert: UnsupportedConvert,
    pub recomp: UnsupportedRecomp,
    pub pc_saves: UnsupportedPcSaves,
    pub vr_mods: UnsupportedVrMods,
    pub streaming: UnsupportedStreaming,
    pub local_delete: UnsupportedLocalDelete,
    pub steam_dlc: UnsupportedSteamDlc,
    pub upgrades: UnsupportedUpgrades,
    pub ps3_updates: UnsupportedPs3Updates,
    pub controller_wake: UnsupportedControllerWake,
    pub overlay: UnsupportedOverlay,
    pub friends: UnsupportedFriends,
    pub web_viewer: UnsupportedWebViewer,
    pub steam_screenshots: UnsupportedSteamScreenshots,
}

impl UnsupportedServices {
    /// `storageDrives`: the drives games can be installed to. None: nothing is installed by PlayOut on Android.
    pub async fn storage_drives(&self) -> Vec<StorageDrive> {
        Vec::new()
    }
}

pub fn unsupported_services(deps: UnsupportedDeps) -> UnsupportedServices {
    let deps = Arc::new(deps);
    macro_rules! service {
        ($name:ident) => {
            $name {
                deps: Arc::clone(&deps),
            }
        };
    }
    UnsupportedServices {
        emulator_setup: service!(UnsupportedEmulatorSetup),
        accounts: service!(UnsupportedAccounts),
        achievements: service!(UnsupportedAchievements),
        install_sizes: service!(UnsupportedInstallSizes),
        installs: service!(UnsupportedInstalls),
        updates: service!(UnsupportedUpdates),
        peer_party: service!(UnsupportedPeerParty),
        peer_party_overlay: service!(UnsupportedPeerPartyOverlay),
        convert: service!(UnsupportedConvert),
        recomp: service!(UnsupportedRecomp),
        pc_saves: service!(UnsupportedPcSaves),
        vr_mods: service!(UnsupportedVrMods),
        streaming: service!(UnsupportedStreaming),
        local_delete: service!(UnsupportedLocalDelete),
        steam_dlc: service!(UnsupportedSteamDlc),
        upgrades: service!(UnsupportedUpgrades),
        ps3_updates: service!(UnsupportedPs3Updates),
        controller_wake: service!(UnsupportedControllerWake),
        overlay: service!(UnsupportedOverlay),
        friends: service!(UnsupportedFriends),
        web_viewer: service!(UnsupportedWebViewer),
        steam_screenshots: service!(UnsupportedSteamScreenshots),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::native::call_sync_as;
    use crate::backend::native_fake::create_fake_native;
    use crate::backend::test_support::{rom_game, TestLibrary, TestSettings};
    use serde_json::json;

    fn services() -> (
        UnsupportedServices,
        Arc<TestSettings>,
        Arc<crate::backend::native_fake::FakeNative>,
    ) {
        let native = create_fake_native();
        let settings = TestSettings::new();
        let info: NativeInfo = call_sync_as(&*native, "sys.info", vec![]).unwrap();
        let services = unsupported_services(UnsupportedDeps {
            native: native.clone(),
            settings: settings.clone(),
            library: TestLibrary::new(vec![rom_game("rom:snes:1", "snes", "/r/a.sfc")]),
            info,
        });
        (services, settings, native)
    }

    #[tokio::test]
    async fn the_answers_are_what_nothing_here_looks_like_on_windows() {
        let (s, settings, native) = services();
        let update = s.updates.status();
        assert_eq!(
            serde_json::to_value(&update).unwrap(),
            json!({
                "state": "unsupported",
                "currentVersion": "0.0.0-browser",
                "manual": true,
                "releaseUrl": "https://github.com/jeremybris/PlayOut/releases"
            })
        );
        assert_eq!(s.updates.check().await, update);

        // The Emulation folder: the settings' own, else <shared storage>/Emulation.
        let setup = s.emulator_setup.status();
        assert_eq!(setup.emulation_dir, "/storage/emulated/0/Emulation");
        assert_eq!(setup.bios_dir, "/storage/emulated/0/Emulation/bios");
        settings.mutate(&mut |d| d.library.emulation_dir = Some("/storage/emulated/0/ROMs".into()));
        assert_eq!(
            s.emulator_setup.status().bios_dir,
            "/storage/emulated/0/ROMs/bios"
        );
        assert_eq!(s.emulator_setup.managed_exe(), None);

        let accounts = s.accounts.get_accounts().await;
        assert_eq!(accounts.len(), 7);
        assert!(accounts
            .iter()
            .all(|a| !a.supported && !a.signed_in && !a.importing));
        assert_eq!(accounts[0].reason.as_deref(), Some(WINDOWS_ONLY));
        assert_eq!(accounts[0].source, StoreSourceId::Steam);
        assert!(s.accounts.import_owned().await.sources.is_empty());

        assert_eq!(
            serde_json::to_value(s.achievements.retro_status()).unwrap(),
            json!({ "state": "signed-out", "revision": 0 })
        );
        assert_eq!(
            s.install_sizes.refresh("rom:snes:1").await.unwrap().id,
            "rom:snes:1"
        );
        assert_eq!(s.install_sizes.refresh("nope").await, None);
        assert!(s.installs.get_installs().is_empty());
        assert!(s.storage_drives().await.is_empty());

        let party = s.peer_party.status("g1").await;
        assert_eq!(party.game_id, "g1");
        assert!(!party.supported && !party.running);
        assert_eq!(
            s.peer_party.play_offline().await,
            OfflinePlayOutcome::Normal { notice: None }
        );
        assert_eq!(
            s.peer_party_overlay.status().await.lan,
            PeerPartyOverlayStatusLan::Off
        );
        assert_eq!(
            s.peer_party_overlay.invite().await.result,
            PeerPartyInviteResultResult::None
        );

        let streaming = s.streaming.status().await;
        assert_eq!(streaming.host.state, StreamingHostStatusState::Off);
        assert_eq!(
            streaming.host.sunshine.state,
            StreamingToolStatusState::Missing
        );
        assert_eq!(
            streaming.client.moonlight.state,
            StreamingToolStatusState::Missing
        );
        assert_eq!(
            s.streaming.remote_library().updated_at,
            "1970-01-01T00:00:00.000Z"
        );

        let home = s.overlay.home_status().await;
        assert_eq!(home.reader.state, HomeButtonStatusReaderState::Unavailable);
        assert_eq!(home.reader.message.as_deref(), Some(WINDOWS_ONLY));
        assert!(!s.overlay.overlay_state().open);
        assert_eq!(
            s.overlay.performance().await.watts.state,
            WattsBackendStatusState::Unsupported
        );
        assert_eq!(
            s.overlay.memory().await.system_wide,
            MemorySystemTier::Unavailable
        );
        let extras = s.overlay.extras().await;
        assert!(
            !extras.frame_limit.available && !extras.sync.available && !extras.cpu_boost.available
        );
        assert_eq!(extras.rtss.state, RtssStatusState::Missing);
        assert!(!s.overlay.quit_running_game().await);
        assert!(!s.upgrades.busy_for());
        assert_eq!(
            s.controller_wake.status().await.step,
            ControllerWakeStep::Idle
        );
        assert!(s.friends.list().await.friends.is_empty());
        assert_eq!(s.recomp.browse_recomps().await.new_count, 0);
        assert_eq!(s.recomp.get_recomp_settings().await.catalog.entries, 0);

        native.answer_with("sys.clipboard", |_| {
            Ok(json!("https://github.com/some/recomp"))
        });
        assert_eq!(
            s.recomp.read_recomp_clipboard().await,
            "https://github.com/some/recomp"
        );
        native.answer_with("sys.clipboard", |_| {
            Err(crate::backend::native::NativeError::new("EFAIL", "no"))
        });
        assert_eq!(s.recomp.read_recomp_clipboard().await, "");
    }

    #[test]
    fn every_other_method_is_refused_with_the_service_s_name() {
        let (s, _, _) = services();
        assert_eq!(
            s.accounts.unavailable().to_string(),
            "Store accounts is not available in PlayOut for Android."
        );
        assert_eq!(
            s.local_delete.unavailable().to_string(),
            "Delete is not available in PlayOut for Android."
        );
        assert_eq!(
            s.peer_party_overlay.unavailable().to_string(),
            "PeerParty is not available in PlayOut for Android."
        );
        assert_eq!(
            s.web_viewer.unavailable().to_string(),
            "The web viewer is not available in PlayOut for Android."
        );
        assert_eq!(UnsupportedPs3Updates::NAME, "PS3 updates");
        assert_eq!(UnsupportedSteamDlc::NAME, "Steam DLC");
    }
}
