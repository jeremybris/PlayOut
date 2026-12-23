use indexmap::IndexMap;

use crate::overlay::{PadButton, PowerProfileConfig, PowerProfileId, WindowsPowerMode};
use crate::overlay_extras::PerfOverlayLevel;
use crate::types::{
    EmulatorsSettings, EnabledSetting, GameDatabaseSettings, HomeRowMode, IgdbCredentials,
    InputSettings, LibrarySettings, MusicSettings, MusicSettingsGameStart, PerformanceSettings,
    PerformanceSettingsDefaultProfile, PerformanceSettingsDynamic, RetroachievementsCredentials,
    ScraperId, ScrapersSettings, ScrapersSettingsLanguage, ScrapersSettingsRegion,
    ScreenscraperCredentials, Settings, SourceId, SteamCredentials, SteamgriddbCredentials,
    StreamResolution, StreamingSettings, SystemSettings, ThegamesdbCredentials, UiSettings,
};

fn source_defaults() -> IndexMap<SourceId, EnabledSetting> {
    [
        SourceId::Steam,
        SourceId::Epic,
        SourceId::Gog,
        SourceId::Ea,
        SourceId::Battlenet,
        SourceId::Ubisoft,
        SourceId::Xbox,
        SourceId::Manual,
        SourceId::Rom,
    ]
    .into_iter()
    .map(|source| (source, EnabledSetting { enabled: true }))
    .collect()
}

/// settings.json schema version. 1: the original file; 2: store accounts (`library.showUninstalled` defaults to true
/// and a version-1 `false` is migrated, the store's settings schema); 3: Dynamic TDP (`performance.defaultProfile`
/// defaults to 'auto' and an older 'none', written by every build without the user choosing it, is migrated).
pub const SETTINGS_VERSION: i64 = 4;

/// Streaming: PlayOut's host service listens on this TCP port (pairing, library, art, ROM downloads) and answers LAN
/// discovery on UDP port + 1. Sunshine keeps its own ports (47984-48010).
pub const STREAMING_HOST_PORT: i64 = 47900;

/// One power profile of the defaults (no watts limits).
fn profile(
    power_mode: WindowsPowerMode,
    cpu_max_percent: f64,
    cpu_boost: bool,
) -> PowerProfileConfig {
    PowerProfileConfig {
        power_mode,
        cpu_max_percent,
        cpu_boost,
        watts: None,
        boost_watts: None,
    }
}

/// Fresh default settings. Both the core and the mock API start from this.
pub fn default_settings() -> Settings {
    Settings {
        version: SETTINGS_VERSION,
        library: LibrarySettings {
            roms_root: None,
            // Owned store games that are not installed show greyed out (Settings > Library "Show games that are not
            // installed").
            show_uninstalled: true,
            show_hidden: false,
            // One card per game (Settings > Library "Show duplicates" off).
            show_duplicates: false,
            sources: source_defaults(),
            esde_home: None,
            // None: PlayOut's own Emulation folder in its settings folder (made at launch).
            emulation_dir: None,
            // New ROM games keep their format (Settings > Convert "Trim Games" off).
            trim_games: false,
            // Newly installed PC games are not compressed (Settings > Convert "Compress games automatically" off).
            auto_compress_games: false,
            copy_pc_saves: true,
            // PC games start as they always do (Settings > Library "Offline Mode" off).
            offline_mode: false,
            // No filters of the user's own yet (a game's options menu > Create a filter).
            custom_filters: Vec::new(),
        },
        emulators: EmulatorsSettings {
            overrides: IndexMap::new(),
            cores_dir: None,
            preferred: IndexMap::new(),
            ps3_auto_update: true,
        },
        scrapers: ScrapersSettings {
            steamgriddb: SteamgriddbCredentials {
                api_key: String::new(),
            },
            igdb: IgdbCredentials {
                client_id: String::new(),
                client_secret: String::new(),
                changed_at: None,
            },
            screenscraper: ScreenscraperCredentials {
                dev_id: String::new(),
                dev_password: String::new(),
                user: String::new(),
                password: String::new(),
            },
            thegamesdb: ThegamesdbCredentials {
                api_key: String::new(),
            },
            steam: SteamCredentials {
                api_key: String::new(),
                steam_id64: String::new(),
            },
            retroachievements: RetroachievementsCredentials {
                username: String::new(),
                api_key: String::new(),
            },
            hltb: EnabledSetting { enabled: true },
            steam_tags: EnabledSetting { enabled: true },
            game_database: GameDatabaseSettings {
                enabled: true,
                contribute: true,
            },
            auto_scrape: true,
            region: ScrapersSettingsRegion::Us,
            language: ScrapersSettingsLanguage::En,
            art_priority: vec![
                ScraperId::Steamgriddb,
                ScraperId::Steam,
                ScraperId::Screenscraper,
                ScraperId::Thegamesdb,
                ScraperId::Igdb,
                ScraperId::Gog,
            ],
            local_art: true,
        },
        ui: UiSettings {
            start_fullscreen: true,
            clock24h: false,
            recent_count: 12,
            home_row: HomeRowMode::Recent,
            animations: true,
            minimize_while_playing: true,
            library_tabs: None,
            library_tab: String::new(),
            library_positions: IndexMap::new(),
            library_scroll: IndexMap::new(),
            library_cover_scale: 1.0,
            // The Library's tabs show their filters' icons instead of their names (Settings > Library "Icons for
            // tabs").
            library_tab_icons: true,
        },
        input: InputSettings {
            deadzone: 0.25,
            vibration: true,
            swap_ab: false,
            repeat_delay_ms: 400,
            repeat_rate_ms: 120,
            home_button_enabled: true,
            home_combo: vec![PadButton::Guide],
            home_hold_ms: 0,
            keyboard_combo: Vec::new(),
            home_override_steam: true,
            home_override_game_bar: true,
            home_pause_game: true,
            touch_swipe_overlay: true,
            ingame_overlay: true,
            ingame_never: Vec::new(),
        },
        performance: PerformanceSettings {
            default_profile: PerformanceSettingsDefaultProfile::Auto,
            profiles: IndexMap::from([
                (
                    PowerProfileId::Silent,
                    profile(WindowsPowerMode::Efficiency, 60.0, false),
                ),
                (
                    PowerProfileId::Balanced,
                    profile(WindowsPowerMode::Balanced, 100.0, true),
                ),
                (
                    PowerProfileId::Performance,
                    profile(WindowsPowerMode::Performance, 100.0, true),
                ),
                (
                    PowerProfileId::Custom,
                    profile(WindowsPowerMode::Balanced, 85.0, true),
                ),
            ]),
            per_game: true,
            use_watts: true,
            dynamic: PerformanceSettingsDynamic {
                target_fps: 60,
                min_watts: None,
                max_watts: None,
            },
            perf_overlay: PerfOverlayLevel::Off,
            sync_fps_to_refresh: false,
            boost_overrides: IndexMap::new(),
            memory: EnabledSetting { enabled: false },
        },
        music: MusicSettings {
            folder: None,
            game_start: MusicSettingsGameStart::Keep,
            volume: 0.6,
            muted: false,
        },
        system: SystemSettings {
            // Not chosen yet: the first start picks Steam's or Windows' language (the core's i18n).
            language: String::new(),
            launch_at_login: false,
            confirm_power_actions: true,
            minimize_to_tray: false,
            enhanced_sleep_wake: true,
            controller_wake: false,
        },
        streaming: StreamingSettings {
            // On for a new install: other PlayOut computers on the network can find and pair with this one (a PIN
            // shown here is still needed). Existing settings keep their own value.
            host_enabled: true,
            host_port: STREAMING_HOST_PORT,
            show_host_games: true,
            resolution: StreamResolution::Auto,
            fps: 60,
            bitrate_kbps: 0,
            sync_emulation: true,
            share_logins: true,
            sync_library_tabs: true,
            sync_favorites: true,
            sync_playtime: true,
        },
    }
}
