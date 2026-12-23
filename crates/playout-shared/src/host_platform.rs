// What the PlayOut build running here can do. PlayOut started on Windows; the Linux desktop build and the Android
// build offer the parts of it that exist on those systems. Everything the UI shows or hides per system is decided from
// this one table, never from scattered platform tests.

use serde::{Deserialize, Serialize};

use crate::types::string_enum;

use crate::types::StoreSourceId;

string_enum! {
    HostPlatform {
        Windows => "windows",
        Linux => "linux",
        Android => "android",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostCaps {
    pub platform: HostPlatform,
    /// The store sources Add games offers and the startup scan reads.
    pub stores: Vec<StoreSourceId>,
    /// Sign in to a store account: owned games, installs, achievements.
    pub store_accounts: bool,
    /// Add an executable / scan a folder for games ('manual' source).
    pub manual_games: bool,
    /// One-click download and set-up of emulators (they are Windows builds).
    pub emulator_setup: bool,
    /// PeerParty: LAN play and split-screen (it downloads peerparty.exe on Windows, its AppImage on Linux).
    pub peer_party: bool,
    /// Offline Mode (Settings > Library): PC games start through code-reviewer-x/PeerParty's nightly build
    /// (peerparty.exe on Windows, its Linux tarball on Linux).
    pub offline_mode: bool,
    /// DLSS swapping, OptiScaler, game compression (the Upgrade menu).
    pub upgrades: bool,
    /// Native PC recompilations of console games.
    pub recomp: bool,
    /// VR mods (UEVR and others).
    pub vr_mods: bool,
    /// Streaming between PCs (host and client), play time and favourites sync.
    pub streaming: bool,
    /// ROM conversion and trimming.
    pub convert: bool,
    /// PC save backup.
    pub pc_saves: bool,
    /// Steam DLC manager.
    pub steam_dlc: bool,
    /// The in-game home overlay, the Home button, RTSS, Auto HDR, "Free up memory".
    pub overlay: bool,
    /// Power mode (battery saver / balanced / performance) in the quick panel.
    pub power_mode: bool,
    /// Sleep, restart and shut down from the power menu.
    pub power_actions: bool,
    /// Shortcuts into the operating system's settings pages.
    pub os_settings: bool,
    /// Start with the system, start minimized, close to tray.
    pub autostart: bool,
    /// Controller wake / sleep-wake handling.
    pub sleep_wake: bool,
    /// The app updates itself (otherwise About links to the releases page).
    pub self_update: bool,
    /// Move the Emulation folder, cloud-folder (OneDrive / Google Drive) detection and the storage view.
    pub storage_tools: bool,
    /// Exit closes the app (a desktop window); on Android the launcher only goes to the background.
    pub exit: bool,
    /// The sign-in metadata services (SteamGridDB, IGDB, ScreenScraper, TheGamesDB) and the ES-DE import. Android has
    /// them too, and gets its first art without an account (app icons, libretro thumbnails).
    pub metadata_services: bool,
    /// The RetroAchievements account and lists (main/achievements); on Android the emulators' own support only.
    pub retro_achievements: bool,
}

fn windows() -> HostCaps {
    HostCaps {
        platform: HostPlatform::Windows,
        stores: vec![
            StoreSourceId::Steam,
            StoreSourceId::Epic,
            StoreSourceId::Gog,
            StoreSourceId::Ea,
            StoreSourceId::Battlenet,
            StoreSourceId::Ubisoft,
            StoreSourceId::Xbox,
        ],
        store_accounts: true,
        manual_games: true,
        emulator_setup: true,
        peer_party: true,
        offline_mode: true,
        upgrades: true,
        recomp: true,
        vr_mods: true,
        streaming: true,
        convert: true,
        pc_saves: true,
        steam_dlc: true,
        overlay: true,
        power_mode: true,
        power_actions: true,
        os_settings: true,
        autostart: true,
        sleep_wake: true,
        self_update: true,
        storage_tools: true,
        exit: true,
        metadata_services: true,
        retro_achievements: true,
    }
}

/// Linux desktop: Steam is read natively; Epic and GOG are read from Heroic Games Launcher (the Linux client for
/// both). EA App, Battle.net, Ubisoft Connect and the Xbox app have no Linux client. PeerParty (LAN play and
/// split-screen) runs through its Linux AppImage, which starts Windows games through Proton / Wine itself. The
/// Windows-only tools (DLSS swapping, recompilation builds, the overlay's injected helpers) are left out.
fn linux() -> HostCaps {
    HostCaps {
        platform: HostPlatform::Linux,
        stores: vec![
            StoreSourceId::Steam,
            StoreSourceId::Epic,
            StoreSourceId::Gog,
        ],
        store_accounts: true,
        manual_games: true,
        emulator_setup: false,
        peer_party: true,
        offline_mode: true,
        upgrades: false,
        recomp: false,
        vr_mods: false,
        streaming: false,
        convert: false,
        pc_saves: false,
        steam_dlc: false,
        overlay: false,
        power_mode: true,
        power_actions: true,
        os_settings: false,
        autostart: true,
        sleep_wake: false,
        self_update: false,
        storage_tools: false,
        exit: true,
        metadata_services: true,
        retro_achievements: true,
    }
}

/// Android: installed games and apps, ROM folders with Android emulators, artwork, play tracking, the system bar.
fn android() -> HostCaps {
    HostCaps {
        platform: HostPlatform::Android,
        stores: Vec::new(),
        store_accounts: false,
        manual_games: false,
        emulator_setup: false,
        peer_party: false,
        offline_mode: false,
        upgrades: false,
        recomp: false,
        vr_mods: false,
        streaming: false,
        convert: false,
        pc_saves: false,
        steam_dlc: false,
        overlay: false,
        power_mode: false,
        power_actions: false,
        os_settings: true,
        autostart: false,
        sleep_wake: false,
        self_update: false,
        storage_tools: false,
        exit: false,
        metadata_services: true,
        retro_achievements: false,
    }
}

pub fn host_caps(platform: HostPlatform) -> HostCaps {
    match platform {
        HostPlatform::Windows => windows(),
        HostPlatform::Linux => linux(),
        HostPlatform::Android => android(),
    }
}

/// Node's `process.platform` as a HostPlatform (anything that is not Linux behaves as Windows, as before).
pub fn host_platform_of_node(platform: &str) -> HostPlatform {
    match platform {
        "linux" => HostPlatform::Linux,
        "android" => HostPlatform::Android,
        _ => HostPlatform::Windows,
    }
}

// PORT-NOTE: added for the Rust port, which has no `process.platform`: the platform this binary was built for, by
// the same rule as host_platform_of_node (`std::env::consts::OS` uses Node's names for these three).
/// The HostPlatform of the running build.
pub fn current_host_platform() -> HostPlatform {
    host_platform_of_node(std::env::consts::OS)
}
