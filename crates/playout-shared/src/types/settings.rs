// Settings and Streaming: those sections of src/shared/types.ts (part of `crate::types`, see types.rs).

use std::str::FromStr;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::{
    deserialize_some, js_num, string_enum, CustomFilter, Game, HomeRowMode, LibraryGame,
    LibraryScrollPosition, LibraryTabDef, ScraperId, SourceId,
};
use crate::overlay::{PadButton, PowerChoice, PowerProfileConfig, PowerProfileId};
use crate::overlay_extras::{BoostPresetId, PerfOverlayLevel};

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

string_enum! {
    /// Metadata services whose credentials Settings › Metadata can test (testCredentials).
    CredentialService {
        Steamgriddb => "steamgriddb",
        Igdb => "igdb",
        Screenscraper => "screenscraper",
        Thegamesdb => "thegamesdb",
        Steam => "steam",
        Retroachievements => "retroachievements",
    }
}

/// `Settings.scrapers.steamgriddb`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamgriddbCredentials {
    pub api_key: String,
}

/// `Settings.scrapers.igdb`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IgdbCredentials {
    pub client_id: String,
    pub client_secret: String,
    /// When the user last changed the client ID or secret on this PC (ISO), or the stamp of the PC the pair was
    /// taken from (the IGDB login sync: the newest change wins between paired PCs). Absent: never stamped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_at: Option<String>,
}

/// `Settings.scrapers.screenscraper`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScreenscraperCredentials {
    pub dev_id: String,
    pub dev_password: String,
    pub user: String,
    pub password: String,
}

/// `Settings.scrapers.thegamesdb`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ThegamesdbCredentials {
    pub api_key: String,
}

/// `Settings.scrapers.steam`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamCredentials {
    pub api_key: String,
    pub steam_id64: String,
}

/// `Settings.scrapers.retroachievements`: the RetroAchievements account (Settings > Emulators): progress for ROM
/// games.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RetroachievementsCredentials {
    pub username: String,
    pub api_key: String,
}

/// The credential fields of one service, as stored in settings.scrapers.
///
/// PORT-NOTE: TS's `ServiceCredentials<S>` is the type of `Settings['scrapers'][S]`; here it is one enum with a
/// variant per CredentialService, so the service and its fields cannot disagree. It serializes as the fields alone
/// (as TS passes them); reading one back needs the service: `ServiceCredentials::from_value`.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(untagged)]
pub enum ServiceCredentials {
    Steamgriddb(SteamgriddbCredentials),
    Igdb(IgdbCredentials),
    Screenscraper(ScreenscraperCredentials),
    Thegamesdb(ThegamesdbCredentials),
    Steam(SteamCredentials),
    Retroachievements(RetroachievementsCredentials),
}

impl ServiceCredentials {
    /// The service these credentials are for.
    pub fn service(&self) -> CredentialService {
        match self {
            ServiceCredentials::Steamgriddb(_) => CredentialService::Steamgriddb,
            ServiceCredentials::Igdb(_) => CredentialService::Igdb,
            ServiceCredentials::Screenscraper(_) => CredentialService::Screenscraper,
            ServiceCredentials::Thegamesdb(_) => CredentialService::Thegamesdb,
            ServiceCredentials::Steam(_) => CredentialService::Steam,
            ServiceCredentials::Retroachievements(_) => CredentialService::Retroachievements,
        }
    }

    /// The credentials of `service` as the settings hold them.
    pub fn from_settings(service: CredentialService, scrapers: &ScrapersSettings) -> Self {
        match service {
            CredentialService::Steamgriddb => {
                ServiceCredentials::Steamgriddb(scrapers.steamgriddb.clone())
            }
            CredentialService::Igdb => ServiceCredentials::Igdb(scrapers.igdb.clone()),
            CredentialService::Screenscraper => {
                ServiceCredentials::Screenscraper(scrapers.screenscraper.clone())
            }
            CredentialService::Thegamesdb => {
                ServiceCredentials::Thegamesdb(scrapers.thegamesdb.clone())
            }
            CredentialService::Steam => ServiceCredentials::Steam(scrapers.steam.clone()),
            CredentialService::Retroachievements => {
                ServiceCredentials::Retroachievements(scrapers.retroachievements.clone())
            }
        }
    }

    /// Read the credential fields of `service` from JSON.
    pub fn from_value(
        service: CredentialService,
        value: serde_json::Value,
    ) -> Result<Self, serde_json::Error> {
        Ok(match service {
            CredentialService::Steamgriddb => {
                ServiceCredentials::Steamgriddb(serde_json::from_value(value)?)
            }
            CredentialService::Igdb => ServiceCredentials::Igdb(serde_json::from_value(value)?),
            CredentialService::Screenscraper => {
                ServiceCredentials::Screenscraper(serde_json::from_value(value)?)
            }
            CredentialService::Thegamesdb => {
                ServiceCredentials::Thegamesdb(serde_json::from_value(value)?)
            }
            CredentialService::Steam => ServiceCredentials::Steam(serde_json::from_value(value)?),
            CredentialService::Retroachievements => {
                ServiceCredentials::Retroachievements(serde_json::from_value(value)?)
            }
        })
    }
}

string_enum! {
    /// `CredentialCheck.status`.
    CredentialCheckStatus {
        Valid => "valid",
        Invalid => "invalid",
        Unchecked => "unchecked",
    }
}

/// Outcome of a credential test. `valid`: the service accepted them. `invalid`: the service rejected them.
/// `unchecked`: the answer said nothing about the credentials (offline, timeout, rate limit, server error, a
/// required field missing); the message says why.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CredentialCheck {
    pub status: CredentialCheckStatus,
    /// One sentence for a notification, starting with the service name. Never contains the credentials.
    pub message: String,
}

/// Whether Twitch refused the saved IGDB client ID / client secret: while `rejected`, PlayOut does not ask IGDB at
/// all (no token requests) until the credentials change or Settings' check says they work. Settings › Metadata
/// shows it on the IGDB row; the main window says it once per run (a toast).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IgdbLoginStatus {
    pub rejected: bool,
}

/// A `{ enabled: boolean }` setting (`Settings.library.sources[id]`, `scrapers.hltb`, `scrapers.steamTags`,
/// `performance.memory`).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EnabledSetting {
    pub enabled: bool,
}

/// `Settings.scrapers.gameDatabase`: the PlayOut database (shared game_database): `enabled` fills a game's facts
/// from it before the scrapers run; `contribute` sends the games it lacks (their title and facts, with the anonymous
/// install id) through the relay. Turning `enabled` off also stops contributing. Both default true.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GameDatabaseSettings {
    pub enabled: bool,
    pub contribute: bool,
}

string_enum! {
    /// `Settings.scrapers.region`.
    ScrapersSettingsRegion {
        Us => "us",
        Eu => "eu",
        Jp => "jp",
        Wor => "wor",
    }
}

string_enum! {
    /// `Settings.scrapers.language`.
    ScrapersSettingsLanguage {
        En => "en",
    }
}

string_enum! {
    /// `Settings.performance.defaultProfile`: a PowerChoice, 'none' or 'auto'.
    PerformanceSettingsDefaultProfile {
        Silent => "silent",
        Balanced => "balanced",
        Performance => "performance",
        Custom => "custom",
        Dynamic => "dynamic",
        None => "none",
        Auto => "auto",
    }
}

impl PerformanceSettingsDefaultProfile {
    /// The PowerChoice this is, `None` for 'none' and 'auto'.
    pub fn as_power_choice(&self) -> Option<PowerChoice> {
        PowerChoice::from_str(self.as_str()).ok()
    }
}

impl From<PowerChoice> for PerformanceSettingsDefaultProfile {
    fn from(choice: PowerChoice) -> Self {
        // Every PowerChoice string is one of this enum's.
        Self::from_str(choice.as_str()).unwrap_or(PerformanceSettingsDefaultProfile::None)
    }
}

/// `Settings.performance.dynamic`: Dynamic TDP (with the power helper): the frame rate to hold and an optional
/// watts floor and ceiling.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceSettingsDynamic {
    /// 20-240, default 60.
    pub target_fps: i64,
    /// Never below this many watts (null: the PC's minimum).
    #[serde(serialize_with = "js_num::serialize")]
    pub min_watts: Option<f64>,
    /// Never above this many watts (null: the PC's maximum).
    #[serde(serialize_with = "js_num::serialize")]
    pub max_watts: Option<f64>,
}

string_enum! {
    /// `Settings.music.gameStart`: when a game starts: keep what plays, play the game's playlist, or load it paused.
    MusicSettingsGameStart {
        Keep => "keep",
        Play => "play",
        Load => "load",
    }
}

/// One section of Settings (`$name`) and its patch (`$patch`: every field optional, as TS's `Partial<Settings[K]>`;
/// an absent field is left as it is, a present one replaces the whole field, `null` included for the nullable ones).
macro_rules! settings_section {
    (
        $(#[$m:meta])*
        $name:ident / $patch:ident {
            $( $(#[$fm:meta])* $field:ident : $ty:ty ),+ $(,)?
        }
    ) => {
        $(#[$m])*
        #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
        #[serde(rename_all = "camelCase")]
        pub struct $name {
            $( $(#[$fm])* pub $field: $ty ),+
        }

        #[doc = concat!("A partial `", stringify!($name), "` (a section of SettingsPatch).")]
        #[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
        #[serde(rename_all = "camelCase")]
        pub struct $patch {
            $(
                $(#[$fm])*
                #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_some")]
                pub $field: Option<$ty>
            ),+
        }

        impl $patch {
            /// Lay the patch over the section: every field it carries replaces the section's.
            pub fn apply_to(&self, target: &mut $name) {
                $(
                    if let Some(value) = &self.$field {
                        target.$field = value.clone();
                    }
                )+
            }

            /// No field is set.
            pub fn is_empty(&self) -> bool {
                true $( && self.$field.is_none() )+
            }
        }
    };
}

settings_section! {
    /// `Settings.library`.
    LibrarySettings / LibrarySettingsPatch {
        roms_root: Option<String>,
        /// Show games that are not installed (owned store games, games a rescan no longer found) greyed out.
        /// Default true.
        show_uninstalled: bool,
        show_hidden: bool,
        /// Show duplicates: every copy of a game on consoles has its own card, and only a game's PC store copies
        /// share one (Steam > GOG > Epic > Xbox), as before 0.1.125. Off (default): one card per game across PC
        /// stores and the PS3, PS2, GameCube, Xbox 360 and Xbox ROMs, recompilations first.
        show_duplicates: bool,
        sources: IndexMap<SourceId, EnabledSetting>,
        /// ES-DE home (contains gamelists/ and downloaded_media/); null = auto-detect ~/ES-DE.
        esde_home: Option<String>,
        /// The Emulation folder (EmuDeck's layout: bios, roms, saves, tools…): where Convert finds keys and BIOS
        /// files. null = PlayOut's own, `<settings folder>/Emulation`, generated at launch.
        emulation_dir: Option<String>,
        /// Trim Games (Settings › Convert): every ROM game new to the library is converted to its smaller format
        /// through Settings › Convert's runs (PS2 ISO → CHD, Xbox ISO → XISO, PlayStation CUE/BIN → CHD, PSP ISO →
        /// CSO, PS3 disc folder → ISO, Wii and GameCube ISO → RVZ). Games already in the library are not touched.
        /// Default false.
        trim_games: bool,
        /// Compress games automatically (Settings › Convert): a PC game that has just finished installing is
        /// compressed with the game page's Upgrade › Compress game (Windows compact.exe), one game at a time. Games
        /// already installed when it is switched on are not touched. Default false.
        auto_compress_games: bool,
        /// PC Saves: the saves of PC games the user added are copied to <Emulation folder>/PC Saves before and after
        /// play, for each game whose save folder was chosen (its Edit sheet). Default true.
        copy_pc_saves: bool,
        /// Offline Mode (Settings › Library): every PC game without anti-cheat starts through
        /// code-reviewer-x/PeerParty's nightly build, with its online services answered on this PC and internet play
        /// off. Games with anti-cheat, or whose anti-cheat PlayOut can't check, start normally. Per PC: never synced
        /// to paired PCs (no settings sync carries settings.library). Default false.
        offline_mode: bool,
        /// The user's own filters (a game's options menu > Create a filter; Filters > Custom): each a name, an icon
        /// and the games put in it (by Game.id, the id Favorites follow). Ids of games no longer in the library stay
        /// and match nothing. shared custom_filters has the limits and the icons. Default [].
        custom_filters: Vec<CustomFilter>,
    }
}

settings_section! {
    /// `Settings.emulators`.
    EmulatorsSettings / EmulatorsSettingsPatch {
        /// emulator id (e.g. 'RETROARCH') -> executable path.
        overrides: IndexMap<String, String>,
        /// RetroArch cores directory override.
        cores_dir: Option<String>,
        /// system id -> preferred emulator command id.
        preferred: IndexMap<String, String>,
        /// PS3 games get their missing updates by themselves: Sony's update list is checked at start and when a PS3
        /// game is added, and the updates are installed through RPCS3 while it is closed. The game menu's "Update
        /// PS3 game" works either way. Default true.
        ps3_auto_update: bool,
    }
}

settings_section! {
    /// `Settings.scrapers`.
    ScrapersSettings / ScrapersSettingsPatch {
        steamgriddb: SteamgriddbCredentials,
        igdb: IgdbCredentials,
        screenscraper: ScreenscraperCredentials,
        thegamesdb: ThegamesdbCredentials,
        steam: SteamCredentials,
        /// RetroAchievements account (Settings > Emulators): progress for ROM games.
        retroachievements: RetroachievementsCredentials,
        hltb: EnabledSetting,
        /// Read Steam's user tags for every game (keyless). Default true.
        steam_tags: EnabledSetting,
        game_database: GameDatabaseSettings,
        auto_scrape: bool,
        region: ScrapersSettingsRegion,
        language: ScrapersSettingsLanguage,
        /// Order in which art sources are tried by the full lane.
        art_priority: Vec<ScraperId>,
        /// Read art already on this PC (Steam librarycache, GOG Galaxy webcache, Epic catalog, ES-DE media, Playnite)
        /// before any download. Default true; Settings > Metadata "Use art from installed store clients".
        local_art: bool,
    }
}

settings_section! {
    /// `Settings.ui`.
    UiSettings / UiSettingsPatch {
        start_fullscreen: bool,
        clock24h: bool,
        /// Retired with the Home screen: how many cards its row showed. Nothing reads it; kept so settings.json
        /// files and the settings patches of older paired PCs (a strict schema) still load.
        recent_count: i64,
        /// Retired with the Home screen: what its row of games showed ('recent', 'added', 'favorites' or 'played').
        /// Nothing reads it; kept for the same back-compat as recentCount.
        home_row: HomeRowMode,
        animations: bool,
        minimize_while_playing: bool,
        /// The Library's tabs, left to right (after the fixed Settings tab), each its filters and sort. null until
        /// the first run made them from the platform tabs of earlier versions (the UI's migrateTabs).
        library_tabs: Option<Vec<LibraryTabDef>>,
        /// The Library tab shown last: a LibraryTabDef id, or 'settings'; '' = the first tab.
        library_tab: String,
        /// Per Library tab id: the game whose card was focused last, so each tab opens where it was left.
        library_positions: IndexMap<String, String>,
        /// Per Library tab id: how far its grid was scrolled, so each tab opens scrolled where it was left.
        library_scroll: IndexMap<String, LibraryScrollPosition>,
        /// Size of the Library's covers, every tab alike (Settings > Library > Cover size): a step of
        /// COVER_SCALE_STEPS (shared cover_scale), which picks the covers per row (six at 1); the covers are then
        /// sized to fill the row. Default 1.
        #[serde(serialize_with = "js_num::serialize")]
        library_cover_scale: f64,
        /// The Library's tabs show the icons of their filters' choices (the Filters sub-menus' icons) instead of
        /// their names (Settings > Library "Icons for tabs"); a choice without an icon keeps its words. Default off.
        /// This PC only (the tabs themselves sync with paired PCs, this does not).
        library_tab_icons: bool,
    }
}

settings_section! {
    /// `Settings.input`.
    InputSettings / InputSettingsPatch {
        /// 0-1 analog stick deadzone.
        #[serde(serialize_with = "js_num::serialize")]
        deadzone: f64,
        vibration: bool,
        #[serde(rename = "swapAB")]
        swap_ab: bool,
        /// Initial repeat delay when holding a direction, ms.
        repeat_delay_ms: i64,
        /// Repeat interval when holding a direction, ms.
        repeat_rate_ms: i64,
        /// The home button opens the overlay over games PlayOut launched; outside them it brings PlayOut forward
        /// (docs/home-overlay.md). Default true.
        home_button_enabled: bool,
        /// The buttons held together that open it. Default ['guide'] (the Home / Guide / PS button).
        home_combo: Vec<PadButton>,
        /// How long the combo must be held before it opens, ms (0 = at once).
        home_hold_ms: i64,
        /// The buttons held together that open the on-screen keyboard (Windows' touch keyboard), over any game or in
        /// PlayOut. Default [] (not set).
        keyboard_combo: Vec<PadButton>,
        /// Turn Steam's "Guide button focuses Steam" and in-game overlay off while the combo uses Guide (Steam
        /// restarts if it is running).
        home_override_steam: bool,
        /// Turn Xbox Game Bar off while the home button is on: its controller shortcuts, its links (any program
        /// opening it gets nothing) and Game Bar itself, closed whenever it starts. Everything is put back when
        /// turned off.
        home_override_game_bar: bool,
        /// Pause (suspend) the program the overlay opens over, so it takes no input until the overlay closes.
        home_pause_game: bool,
        /// A swipe from the left edge of a touchscreen opens the overlay while a game runs (docs/home-overlay.md,
        /// "Touch swipe"). Default on; does nothing without a touchscreen.
        touch_swipe_overlay: bool,
        /// The in-game overlay (docs/home-overlay.md, "In-game overlay"): over a game in true exclusive full screen
        /// the overlay is drawn inside the game (an injected DLL) instead of as a window, so the game does not
        /// minimize. Never for a game with anti-cheat. Default on.
        ingame_overlay: bool,
        /// Game ids the in-game overlay is never used for (the game's own choice, or turned off after a crash).
        ingame_never: Vec<String>,
    }
}

settings_section! {
    /// `Settings.performance`: power profiles (the overlay's Power section).
    PerformanceSettings / PerformanceSettingsPatch {
        /// Profile used during PlayOut-launched games without their own ('Default for games'; never outside those
        /// games, where Windows keeps its own settings); 'none' leaves Windows as it is. 'auto' (the default, never
        /// picked in the UI): Dynamic TDP when the power helper is ready, else 'none'. With a ready helper the
        /// fallback profiles (silent, balanced, performance) also apply as Dynamic TDP.
        default_profile: PerformanceSettingsDefaultProfile,
        profiles: IndexMap<PowerProfileId, PowerProfileConfig>,
        /// Apply each game's own profile when it starts. Default true.
        per_game: bool,
        /// Set watts through the power helper when it is installed. Default true.
        use_watts: bool,
        /// Dynamic TDP (with the power helper): the frame rate to hold and an optional watts floor and ceiling.
        dynamic: PerformanceSettingsDynamic,
        /// The performance overlay drawn by RTSS during games (0 = off). Default 0.
        perf_overlay: PerfOverlayLevel,
        /// The frame limit follows the display's refresh rate (re-applied on refresh changes and game start).
        /// Default false.
        sync_fps_to_refresh: bool,
        /// The overlay's CPU boost tile on a built-in preset: its boost replaced while that preset is in effect
        /// (absent = the preset's own). Custom's boost is its own cpuBoost. Default {}.
        boost_overrides: IndexMap<BoostPresetId, bool>,
        /// Free up memory while PlayOut is running (shared memory): background programs' working sets are trimmed
        /// when a game starts and when available memory runs low; with the power helper also Windows' memory lists.
        /// Temporary only: nothing is stopped or disabled. Default off.
        memory: EnabledSetting,
    }
}

settings_section! {
    /// `Settings.music`: the overlay's music player.
    MusicSettings / MusicSettingsPatch {
        /// The folder of music files; null = none chosen.
        folder: Option<String>,
        /// When a game starts: keep what plays, play the game's playlist, or load it paused.
        game_start: MusicSettingsGameStart,
        /// Player volume, 0-1.
        #[serde(serialize_with = "js_num::serialize")]
        volume: f64,
        /// The player is muted (the overlay's Mute under Music volume); moving the volume unmutes it. Default false.
        muted: bool,
    }
}

settings_section! {
    /// `Settings.system`.
    SystemSettings / SystemSettingsPatch {
        /// PlayOut's own language (Settings > System > Language; shared i18n): a language code such as "es", or ''
        /// until the first start picks one from Steam's or Windows' language. Not the metadata language
        /// (scrapers.language).
        language: String,
        launch_at_login: bool,
        confirm_power_actions: bool,
        /// Closing the window hides it to the system tray instead of quitting.
        minimize_to_tray: bool,
        /// Enhanced Sleep/Wake (docs/sleep-wake.md): the running game is frozen while the PC sleeps or the screen is
        /// locked, and network adapters and fingerprint readers no longer wake the PC, which hibernates after 48
        /// hours of sleep (undone when turned off).
        enhanced_sleep_wake: bool,
        /// Wake with the Xbox button: an Xbox controller's Xbox button wakes the PC from sleep, through the Xbox
        /// Wireless Adapter or a USB cable (one administrator step; undone when turned off). Off by default.
        controller_wake: bool,
    }
}

string_enum! {
    /// Moonlight stream resolution; 'auto' = this PC's screen.
    StreamResolution {
        Auto => "auto",
        R720 => "720",
        R1080 => "1080",
        R1440 => "1440",
        R4K => "4K",
    }
}

settings_section! {
    /// Settings > Streaming (ARCHITECTURE.md §4.13).
    StreamingSettings / StreamingSettingsPatch {
        /// This PC lets paired PlayOut computers see its games, stream them (Sunshine) and download its ROMs. On for
        /// new installs (0.1.129); a PC that had it off keeps it off.
        host_enabled: bool,
        /// TCP port of PlayOut's host service (pairing, library, art, ROM downloads). UDP port + 1 answers LAN
        /// discovery.
        host_port: i64,
        /// Show the games of paired hosts in this PC's library.
        show_host_games: bool,
        /// Moonlight stream resolution; 'auto' = this PC's screen.
        resolution: StreamResolution,
        /// 30, 60 or 120.
        fps: i64,
        /// Moonlight bitrate in kbps; 0 = Moonlight's default for the resolution and frame rate.
        bitrate_kbps: i64,
        /// Keep the Emulation folder the same on this PC and the PCs it is paired with, both ways (everything but its
        /// roms and texturepacks folders). Both PCs must have it on.
        sync_emulation: bool,
        /// As a host: give paired computers this PC's metadata and RetroAchievements logins (Settings › Metadata, the
        /// RetroAchievements account), which they use where they have none of their own. Default true.
        share_logins: bool,
        /// Keep the Library tabs (their filters, sort and order) the same on this PC and the PCs it is paired with,
        /// both ways: the newest change wins. Each tab's search text stays per PC. With it off, this PC neither
        /// sends its tabs nor takes another's. Default true.
        sync_library_tabs: bool,
        /// Keep the favourites the same on this PC and the PCs it is paired with, both ways, game by game: the newest
        /// change wins. Also lets a host's game shown here be made a favourite (on the host). With it off, this PC
        /// neither sends its favourites nor takes another's. Default true.
        sync_favorites: bool,
        /// Add up the play time of the games this PC and the PCs it is paired with both have: each PC's play sessions
        /// of them are copied to the other, so play time, last played, Most played and Recently played count both
        /// PCs; a host's offer also says when each of its games was last played, which a client shows on the games
        /// only the host has, and the last played of the store games a host does not offer passes through it from
        /// one client to the others. With it off, this PC neither sends its sessions nor takes another's, and
        /// neither offers, passes on nor shows those dates. Default true.
        sync_playtime: bool,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    /// See `SETTINGS_VERSION` in shared defaults (4).
    pub version: i64,
    pub library: LibrarySettings,
    pub emulators: EmulatorsSettings,
    pub scrapers: ScrapersSettings,
    pub ui: UiSettings,
    pub input: InputSettings,
    /// Power profiles (the overlay's Power section).
    pub performance: PerformanceSettings,
    /// The overlay's music player.
    pub music: MusicSettings,
    pub system: SystemSettings,
    /// Settings > Streaming (ARCHITECTURE.md §4.13).
    pub streaming: StreamingSettings,
}

/// Deep partial used by updateSettings: each section a partial of its fields (one level, as TS: a field given
/// replaces the whole field).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SettingsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<LibrarySettingsPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emulators: Option<EmulatorsSettingsPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scrapers: Option<ScrapersSettingsPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<UiSettingsPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<InputSettingsPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub performance: Option<PerformanceSettingsPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub music: Option<MusicSettingsPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<SystemSettingsPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streaming: Option<StreamingSettingsPatch>,
}

impl SettingsPatch {
    /// Lay the patch over `settings`: per section, every field the patch carries replaces the section's.
    /// (Port helper: the TypeScript settings store spreads the patch itself.)
    pub fn apply_to(&self, settings: &mut Settings) {
        if let Some(version) = self.version {
            settings.version = version;
        }
        if let Some(patch) = &self.library {
            patch.apply_to(&mut settings.library);
        }
        if let Some(patch) = &self.emulators {
            patch.apply_to(&mut settings.emulators);
        }
        if let Some(patch) = &self.scrapers {
            patch.apply_to(&mut settings.scrapers);
        }
        if let Some(patch) = &self.ui {
            patch.apply_to(&mut settings.ui);
        }
        if let Some(patch) = &self.input {
            patch.apply_to(&mut settings.input);
        }
        if let Some(patch) = &self.performance {
            patch.apply_to(&mut settings.performance);
        }
        if let Some(patch) = &self.music {
            patch.apply_to(&mut settings.music);
        }
        if let Some(patch) = &self.system {
            patch.apply_to(&mut settings.system);
        }
        if let Some(patch) = &self.streaming {
            patch.apply_to(&mut settings.streaming);
        }
    }
}

// ---------------------------------------------------------------------------
// Streaming (ARCHITECTURE.md §4.13): two PlayOut PCs paired with a 4-digit PIN. The host's installed store games and
// its ROM games appear on the client; PC games stream through Moonlight (client) and Sunshine (host), ROM games can
// also be downloaded.
// ---------------------------------------------------------------------------

string_enum! {
    /// `StreamingToolStatus.state`.
    StreamingToolStatusState {
        Missing => "missing",
        Downloading => "downloading",
        Installed => "installed",
        Running => "running",
        Error => "error",
    }
}

/// A downloaded helper program (Sunshine on the host, Moonlight on the client).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StreamingToolStatus {
    pub state: StreamingToolStatusState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// 0-100 while downloading.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_num::serialize"
    )]
    pub percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A computer this PC is paired with (a client on the host side, a host on the client side).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PairedComputer {
    pub id: String,
    pub name: String,
    pub paired_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
    /// Last address it was reached at (client side) or connected from (host side).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

string_enum! {
    /// `StreamingHostStatus.state`.
    StreamingHostStatusState {
        Off => "off",
        Starting => "starting",
        Ready => "ready",
        Error => "error",
    }
}

string_enum! {
    /// `StreamingHostStatus.portForwarding.state`. 'mapped': reachable over the internet at externalIp;
    /// 'unavailable': the router has no UPnP, so only computers on the same network can connect.
    StreamingHostStatusPortForwardingState {
        Off => "off",
        Checking => "checking",
        Mapped => "mapped",
        Unavailable => "unavailable",
    }
}

/// `StreamingHostStatus.portForwarding`: automatic port forwarding (UPnP) on this network.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StreamingHostStatusPortForwarding {
    pub state: StreamingHostStatusPortForwardingState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `StreamingHostStatus.pairing`: the PIN shown while a client may pair, valid until expiresAt.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StreamingHostStatusPairing {
    pub pin: String,
    pub expires_at: String,
}

/// `StreamingHostStatus.streaming`: a client is streaming a game from this PC right now.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StreamingHostStatusStreaming {
    pub client_name: String,
    pub game_id: String,
    pub title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StreamingHostStatus {
    pub enabled: bool,
    pub state: StreamingHostStatusState,
    /// The host service is up, so other PCs can pair and download ROMs. Also true while Sunshine is still
    /// downloading ('starting') or failed ('error'): only streaming needs Sunshine.
    pub listening: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub sunshine: StreamingToolStatus,
    /// Automatic port forwarding (UPnP) on this network.
    pub port_forwarding: StreamingHostStatusPortForwarding,
    /// This PC's local network addresses (for "Enter address" on a client).
    pub lan_addresses: Vec<String>,
    pub port: i64,
    /// The PIN shown while a client may pair, valid until expiresAt.
    pub pairing: Option<StreamingHostStatusPairing>,
    /// Too many wrong PINs: pairing is refused until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_until: Option<String>,
    pub clients: Vec<PairedComputer>,
    /// A virtual gamepad driver (ViGEmBus) is installed, so streamed controllers work on this PC.
    pub controller_driver: bool,
    /// A client is streaming a game from this PC right now.
    pub streaming: Option<StreamingHostStatusStreaming>,
}

/// A host this PC is paired with (client side).
///
/// PORT-NOTE: TS `interface PairedHost extends PairedComputer`; the inherited fields are repeated here so the JSON
/// and the field access stay the same.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PairedHost {
    pub id: String,
    pub name: String,
    pub paired_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
    /// Last address it was reached at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    pub online: bool,
    /// Addresses tried in order: the local network one, then the internet one (when the host has port forwarding).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wan_address: Option<String>,
    pub port: i64,
    /// Games it offers (last refresh).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub games: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The Emulation folder sync with this host (absent: it has not run yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emulation_sync: Option<EmulationSyncStatus>,
}

impl PairedHost {
    /// The PairedComputer this extends.
    pub fn computer(&self) -> PairedComputer {
        PairedComputer {
            id: self.id.clone(),
            name: self.name.clone(),
            paired_at: self.paired_at.clone(),
            last_seen: self.last_seen.clone(),
            address: self.address.clone(),
        }
    }
}

string_enum! {
    /// `EmulationSyncStatus.state`. 'waiting': not now (a game is running on one of the PCs, or the host has the
    /// sync turned off: see `message`).
    EmulationSyncStatusState {
        Syncing => "syncing",
        Synced => "synced",
        Waiting => "waiting",
        Error => "error",
    }
}

/// `EmulationSyncStatus.last`: the last complete pass: files copied each way, deleted, and conflicts (the older
/// copy went to the backups).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulationSyncStatusLast {
    pub downloaded: i64,
    pub uploaded: i64,
    pub deleted: i64,
    pub conflicts: i64,
    pub failed: i64,
}

/// The Emulation folder sync with one host (client side).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulationSyncStatus {
    pub state: EmulationSyncStatusState,
    /// When the last complete pass ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync: Option<String>,
    /// While syncing: files done of total.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<i64>,
    /// Why it waits or failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<EmulationSyncStatusLast>,
}

/// A PlayOut host found on the local network.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredHost {
    pub id: String,
    pub name: String,
    pub address: String,
    pub port: i64,
    pub paired: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StreamingClientStatus {
    pub moonlight: StreamingToolStatus,
    pub hosts: Vec<PairedHost>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StreamingStatus {
    pub host: StreamingHostStatus,
    pub client: StreamingClientStatus,
}

/// What a paired host offers for one game (client side).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteGameInfo {
    pub host_id: String,
    pub host_name: String,
    /// The game's id on the host.
    pub host_game_id: String,
    /// Installed on the host, so it can be streamed (store games and ROM games).
    pub streamable: bool,
    /// A ROM game whose files can be downloaded into this PC's ROM folder.
    pub downloadable: bool,
    /// ROM games: size of every file of the ROM (cue/bin, m3u discs, folders).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<i64>,
    /// The host is not reachable now: this is the game as it offered it when last reached. Only ever `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline: Option<bool>,
    /// ROM games: the RetroAchievements hash of the host's file (lower-case MD5), when the host worked it out. This
    /// PC matches the ROM with its own RetroAchievements account by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ra_hash: Option<String>,
}

/// The paired hosts' games as this PC shows them. `games`: games only a host has (id
/// `remote:<hostId>:<hostGameId>`, `installed` false, `remote` set, media served through `media://remote/...`).
/// `alsoOnHost`: this PC's own game id -> the hosts that have the same game (offered as "Stream from <host>" in its
/// Play menu).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteLibrary {
    pub games: Vec<Game>,
    pub also_on_host: IndexMap<String, Vec<RemoteGameInfo>>,
    /// A recompilation-only card's original game on the paired hosts (by this PC's id of the card): the host ROMs
    /// that match the same recompilation title and can be downloaded, so the card offers Download to give the
    /// recompilation the original's files. Absent or empty: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recomp_sources: Option<IndexMap<String, Vec<RemoteGameInfo>>>,
    pub updated_at: String,
}

/// The remote library as the screens get it: its games as LibraryGames (api.get_game_details has the long fields).
/// The same struct as RemoteLibrary, as LibraryGame is Game (see LibraryGame).
pub type ScreenRemoteLibrary = RemoteLibrary;

string_enum! {
    /// `StreamSession.state`.
    StreamSessionState {
        Preparing => "preparing",
        Pairing => "pairing",
        Connecting => "connecting",
        Streaming => "streaming",
        Ended => "ended",
        Error => "error",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StreamSession {
    /// The game the user picked (this PC's game id or a `remote:` id).
    pub game_id: String,
    pub host_id: String,
    pub host_name: String,
    pub state: StreamSessionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

string_enum! {
    /// `RomDownloadProgress.state`. 'paused': stopped by pauseInstall (the game waits paused in the install queue);
    /// bytesDone / percent keep what it has, and resumeInstall continues from there.
    RomDownloadProgressState {
        Downloading => "downloading",
        Paused => "paused",
        Done => "done",
        Failed => "failed",
        Cancelled => "cancelled",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RomDownloadProgress {
    /// The `remote:` game id being downloaded.
    pub game_id: String,
    pub host_id: String,
    pub state: RomDownloadProgressState,
    pub bytes_done: i64,
    pub bytes_total: i64,
    /// 0-100
    #[serde(serialize_with = "js_num::serialize")]
    pub percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// On a 'failed' event: not a failure, the host cannot be reached and the download keeps its place in the queue
    /// (`message` says "Waiting for <host> to come back online" in the user's language). The UI goes by this flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_offline: Option<bool>,
    /// This PC's game id once the downloaded ROM was added to the library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_game_id: Option<String>,
}
