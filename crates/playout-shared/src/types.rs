// PlayOut — domain types shared by the core (the Electron main process) and the UI.
// This file is the contract between every module.
//
// PORT-NOTE: the TypeScript file is one 2200-line module; here it is split into private submodules (types/*.rs), all
// re-exported, so every item is still `crate::types::<Item>`.
//
// PORT-NOTE: naming of items that are anonymous in TypeScript:
// - an inline object type of field `f` of interface `Parent` is the struct `ParentF` (`Game.installSize` →
//   `GameInstallSize`, `GameMetadata.hltb` → `GameMetadataHltb`), an inline string union the enum `ParentF`
//   (`Platform.kind` → `PlatformKind`, `LaunchError.kind` → `LaunchErrorKind`);
// - the sections of `Settings` are `<Section>Settings` (as TS's own `StreamingSettings`), each with a generated
//   `<Section>SettingsPatch`;
// - the inline payload of an event is `<Variant>Payload` (`'library:changed'` → `LibraryChangedPayload`).
// Integers are `i64` throughout (ids, counts, bytes, minutes, ports); only values that can be fractional are `f64`,
// and those serialize the way JavaScript writes them (`85`, not `85.0`): see `js_num`.

use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

mod events;
mod games;
mod services;
mod settings;
mod system;

pub use events::*;
pub use games::*;
pub use services::*;
pub use settings::*;
pub use system::*;

// ---------------------------------------------------------------------------
// Helpers of the port (no TypeScript counterpart)
// ---------------------------------------------------------------------------

/// A string that is not one of a string enum's values (`FromStr` of every enum made by `string_enum!`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown {type_name} value: {value:?}")]
pub struct ParseEnumError {
    pub type_name: &'static str,
    pub value: String,
}

/// A TypeScript string-literal union: an enum that serializes as the original strings, with `as_str()`, `ALL`
/// (the values in the union's order), `FromStr` and `Display`.
macro_rules! string_enum {
    ($(#[$m:meta])* $name:ident { $( $(#[$vm:meta])* $variant:ident => $s:literal ),+ $(,)? }) => {
        $(#[$m])*
        #[derive(
            ::serde::Serialize, ::serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord,
        )]
        pub enum $name {
            $( $(#[$vm])* #[serde(rename = $s)] $variant ),+
        }

        impl $name {
            /// Every value, in the order of the original union.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            /// The original string.
            pub const fn as_str(&self) -> &'static str {
                match self { $($name::$variant => $s),+ }
            }
        }

        impl ::std::str::FromStr for $name {
            type Err = $crate::types::ParseEnumError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($s => Ok($name::$variant),)+
                    _ => Err($crate::types::ParseEnumError {
                        type_name: stringify!($name),
                        value: s.to_string(),
                    }),
                }
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}
pub(crate) use string_enum;

/// Numbers as JavaScript's JSON.stringify writes them: a whole `f64` without a fraction (`85`, not `85.0`), NaN and
/// the infinities as `null`. Use as `#[serde(serialize_with = "js_num::serialize")]` on `f64`, `Option<f64>` and
/// `Option<Option<f64>>` fields, so files and payloads stay byte-compatible with the TypeScript version.
pub mod js_num {
    use serde::Serializer;

    pub trait JsNum {
        fn ser<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error>;
    }

    impl JsNum for f64 {
        fn ser<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            if !self.is_finite() {
                serializer.serialize_unit()
            } else if self.fract() == 0.0 && self.abs() < 9_007_199_254_740_992.0 {
                serializer.serialize_i64(*self as i64)
            } else {
                serializer.serialize_f64(*self)
            }
        }
    }

    impl<T: JsNum> JsNum for Option<T> {
        fn ser<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            match self {
                Some(value) => value.ser(serializer),
                None => serializer.serialize_none(),
            }
        }
    }

    pub fn serialize<T: JsNum, S: Serializer>(value: &T, serializer: S) -> Result<S::Ok, S::Error> {
        value.ser(serializer)
    }
}

/// For patch fields typed `Option<Option<T>>` / `Option<T>`: a present value (a JSON `null` included) is `Some`,
/// only an absent field is `None` (with `#[serde(default)]`).
pub fn deserialize_some<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// For an optional field whose value may be one this version does not know (a newer PlayOut's enum value): such a
/// value reads as `None` instead of failing the whole record around it.
pub fn deserialize_known<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: serde::de::DeserializeOwned,
    D: Deserializer<'de>,
{
    Ok(serde_json::from_value(Value::deserialize(deserializer)?).ok())
}

// ---------------------------------------------------------------------------
// Sources and platforms
// ---------------------------------------------------------------------------

string_enum! {
    /// Where a game record comes from. Stores scan their own client's install data; 'rom' is the ROM folder scanner;
    /// 'manual' is a user-added executable.
    SourceId {
        Steam => "steam",
        Epic => "epic",
        Gog => "gog",
        Ea => "ea",
        Battlenet => "battlenet",
        Ubisoft => "ubisoft",
        Xbox => "xbox",
        Manual => "manual",
        Rom => "rom",
    }
}

pub const STORE_SOURCES: &[SourceId] = &[
    SourceId::Steam,
    SourceId::Epic,
    SourceId::Gog,
    SourceId::Ea,
    SourceId::Battlenet,
    SourceId::Ubisoft,
    SourceId::Xbox,
];

string_enum! {
    /// The sources that are digital store fronts: they have a client, may have an account and an install URI.
    StoreSourceId {
        Steam => "steam",
        Epic => "epic",
        Gog => "gog",
        Ea => "ea",
        Battlenet => "battlenet",
        Ubisoft => "ubisoft",
        Xbox => "xbox",
    }
}

impl From<StoreSourceId> for SourceId {
    fn from(source: StoreSourceId) -> Self {
        match source {
            StoreSourceId::Steam => SourceId::Steam,
            StoreSourceId::Epic => SourceId::Epic,
            StoreSourceId::Gog => SourceId::Gog,
            StoreSourceId::Ea => SourceId::Ea,
            StoreSourceId::Battlenet => SourceId::Battlenet,
            StoreSourceId::Ubisoft => SourceId::Ubisoft,
            StoreSourceId::Xbox => SourceId::Xbox,
        }
    }
}

impl TryFrom<SourceId> for StoreSourceId {
    type Error = ParseEnumError;
    fn try_from(source: SourceId) -> Result<Self, Self::Error> {
        source.as_store().ok_or_else(|| ParseEnumError {
            type_name: "StoreSourceId",
            value: source.as_str().to_string(),
        })
    }
}

impl SourceId {
    /// The store this source is, `None` for 'manual' and 'rom'.
    pub fn as_store(&self) -> Option<StoreSourceId> {
        match self {
            SourceId::Steam => Some(StoreSourceId::Steam),
            SourceId::Epic => Some(StoreSourceId::Epic),
            SourceId::Gog => Some(StoreSourceId::Gog),
            SourceId::Ea => Some(StoreSourceId::Ea),
            SourceId::Battlenet => Some(StoreSourceId::Battlenet),
            SourceId::Ubisoft => Some(StoreSourceId::Ubisoft),
            SourceId::Xbox => Some(StoreSourceId::Xbox),
            SourceId::Manual | SourceId::Rom => None,
        }
    }

    /// Whether the source is a store (one of STORE_SOURCES).
    pub fn is_store(&self) -> bool {
        self.as_store().is_some()
    }
}

string_enum! {
    /// A Library sort order (the UI's LIBRARY_SORT_OPTIONS). The old 'playable' (Playable First) order is gone: a tab
    /// saved with it loads as 'recent' with `playableFirst` on (LibraryTabDef), the same order (a reversed one loads
    /// unreversed).
    LibrarySortId {
        TitleAsc => "title-asc",
        Recent => "recent",
        MostPlayed => "most-played",
        Players => "players",
        Reviews => "reviews",
        Added => "added",
        Release => "release",
        Size => "size",
        Difficulty => "difficulty",
        Hltb => "hltb",
    }
}

/// A Library tab's filters (the Filters menu): each list a set of choices, a game matching any one of a list shows,
/// different lists narrow together. Empty everywhere = All Games.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LibraryTabFilters {
    /// Filters > Platform: platform ids (consoles and other systems; stores are `stores`).
    pub platforms: Vec<String>,
    /// Filters > Platform, below the line: store source ids.
    pub stores: Vec<String>,
    pub genres: Vec<String>,
    /// Filters > Release: RELEASE_ERAS ids.
    pub eras: Vec<String>,
    /// Filters > Tags: TAG_FILTERS ids.
    pub tags: Vec<String>,
    /// Filters > Size: SIZE_BUCKETS ids.
    pub sizes: Vec<String>,
    /// Filters > H.L.T.B.: HLTB_BUCKETS ids.
    pub hltb: Vec<String>,
    /// Filters > Difficulty: DifficultyLevel ids (shared difficulty). Optional and left out of a saved tab while
    /// empty, like `developers`: a tab without it stays what an older PlayOut (a paired PC syncing tabs) accepts.
    /// Absent reads as [].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub difficulty: Option<Vec<String>>,
    /// Filters > Reviews: review score bands ('r95' ... 'r0'). Optional and left out of a saved tab while empty, like
    /// `difficulty`. Absent reads as [].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviews: Option<Vec<String>>,
    /// Filters > Controls: CONTROLS_FILTERS ids (vr, controller, keyboard).
    pub controls: Vec<String>,
    /// Filters > Local Multiplayer: 'local-all' (Steam's local multiplayer tags) and player counts ('2', '3-4', '5+';
    /// older '2-4' / '4+' are read as '3-4' / '5+').
    pub players: Vec<String>,
    /// Filters > Online Multiplayer: 'pvp' (All Competitive), 'coop', 'online-all', 'esports', 'mmo', 'versus', 'team'
    /// (Steam tags).
    pub online: Vec<String>,
    pub hidden: bool,
    pub favorites: bool,
    /// Filters > Recompilations: only games with a recompilation available (Game.metadata.recomp).
    pub recomp: bool,
    /// Only games by any of these developers (Game.metadata.developers), case-insensitive; empty = any. Added and
    /// removed by the developer button on a game page; removed in Filters > Clear filters. Tabs saved before 0.9.42
    /// had one `developer` name: it loads as a list of one. Optional, and left out of a saved tab while empty: a tab
    /// without a developer / publisher filter is then exactly what an older PlayOut (a paired PC syncing tabs)
    /// accepts. Absent reads as [].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developers: Option<Vec<String>>,
    /// Only games by any of these publishers (Game.metadata.publishers), as `developers`: the publisher button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publishers: Option<Vec<String>>,
    /// Filters > Custom: the ids of the user's filters picked (settings.library.customFilters); a game in any of them
    /// shows. An id with no filter on this PC (deleted, or a tab synced from another PC) is ignored. Optional and
    /// left out of a saved tab while empty, like `difficulty`. Absent reads as [].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<Vec<String>>,
}

/// A filter the user made (settings.library.customFilters; shared custom_filters).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CustomFilter {
    /// Stable id ('cf…'), what a Library tab's `custom` list holds.
    pub id: String,
    /// Its name, trimmed, 1-40 characters, unique among the user's filters (case-insensitive).
    pub name: String,
    /// One of shared custom_filters CUSTOM_FILTER_ICONS.
    pub icon: String,
    /// The games in it (Game.id), each once.
    pub game_ids: Vec<String>,
    /// For the games in it whose id can change (a manual game: its exe moved; a ROM: moved to another folder), the
    /// key it is found again by (the favorites file's fallbackKey), by id. Kept by the core; absent when none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_keys: Option<IndexMap<String, String>>,
}

string_enum! {
    /// What the removed Home screen's row of games showed (settings.ui.homeRow: retired, kept so saved values load).
    HomeRowMode {
        Recent => "recent",
        Added => "added",
        Favorites => "favorites",
        Played => "played",
    }
}

/// What the removed Home screen's row of games showed (settings.ui.homeRow: retired, kept so saved values load).
pub const HOME_ROW_MODES: &[HomeRowMode] = HomeRowMode::ALL;

/// Where a Library tab's grid was scrolled: the game at the start of the top visible row, and how far (px) the view
/// was past that row's top. Kept as a game rather than pixels, so it still lands right after the window was resized
/// (other columns) or games were added above.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LibraryScrollPosition {
    pub game_id: String,
    #[serde(serialize_with = "js_num::serialize")]
    pub offset: f64,
}

/// One Library tab: its filters and sort. Its name comes from its filters (the UI's tabName).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LibraryTabDef {
    pub id: String,
    pub filters: LibraryTabFilters,
    pub sort: LibrarySortId,
    pub sort_reversed: bool,
    /// The Library's playable-first button: games installed on this PC before the rest, each part in `sort`'s own
    /// order (filters still decide which games show). On for new tabs and for tabs saved before it existed.
    pub playable_first: bool,
    /// The tab's search text (absent = none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
}

string_enum! {
    /// `Platform.kind`.
    PlatformKind {
        Store => "store",
        Pc => "pc",
        System => "system",
    }
}

/// A platform is a row in the library UI: one per store, one for plain PC games ('pc'), and one per emulated system
/// (ids follow ES-DE folder names: 'snes', 'psx', 'n64', ...).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Platform {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_name: Option<String>,
    pub kind: PlatformKind,
    /// simple-icons slug (stores, manufacturers) or lucide icon name, used by the PlatformBadge component.
    pub icon: String,
    pub sort_order: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_year: Option<i64>,
}

// ---------------------------------------------------------------------------
// Launch and tracking
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum LaunchSpec {
    /// Open a protocol URI with the shell (steam://rungameid/620, com.epicgames.launcher://apps/...).
    Uri { uri: String },
    /// Spawn an executable directly.
    Exec {
        file: String,
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    /// Launch a ROM through an emulator; the command is resolved at launch time from the system definition and
    /// settings.
    Emulator {
        system_id: String,
        rom_path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        emulator_id: Option<String>,
    },
    /// Launch a packaged (UWP / Microsoft Store) app by its application user model id.
    Uwp { aumid: String },
}

string_enum! {
    /// The discriminant of a LaunchSpec (`LaunchSpec['kind']`).
    LaunchSpecKind {
        Uri => "uri",
        Exec => "exec",
        Emulator => "emulator",
        Uwp => "uwp",
    }
}

impl LaunchSpec {
    pub fn kind(&self) -> LaunchSpecKind {
        match self {
            LaunchSpec::Uri { .. } => LaunchSpecKind::Uri,
            LaunchSpec::Exec { .. } => LaunchSpecKind::Exec,
            LaunchSpec::Emulator { .. } => LaunchSpecKind::Emulator,
            LaunchSpec::Uwp { .. } => LaunchSpecKind::Uwp,
        }
    }
}

/// One more way to start a game besides its own `launch` (the "default" entry): a store's extra launch entries (GOG
/// playTasks, Xbox Applications), another program found in a PC game's folder, or a program the user added. Emulator
/// games never have any (they keep Play with <emulator>). See shared launch_options and ARCHITECTURE.md §4.5.
///
/// PORT-NOTE: TS narrows this to the 'exec' | 'uwp' | 'uri' kinds of LaunchSpec. It is the same enum here, so an
/// option's spec goes wherever a LaunchSpec is launched without a conversion; an 'emulator' spec is never written
/// into one (shared launch_options builds them).
pub type LaunchOptionSpec = LaunchSpec;

string_enum! {
    LaunchOptionSource {
        Store => "store",
        Scan => "scan",
        User => "user",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LaunchOption {
    /// Stable across rescans: 'gog:<hash>', 'xbox:<AppId>', 'scan:<hash>', 'user:<uuid>'. 'default' is reserved.
    pub id: String,
    pub name: String,
    pub spec: LaunchOptionSpec,
    /// false = a tool (config utility, editor): Play menu only, never in the chooser, no play session.
    pub is_play: bool,
    pub source: LaunchOptionSource,
    /// The program it starts, when known (uwp options: the config's exe). Used for tracking and the in-game gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_path: Option<String>,
    /// scan only: found in the folder; listed in the Play menu but offered at Play only once the user turns it on.
    /// Only ever `true` (absent otherwise).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested: Option<bool>,
}

/// The user's launch-option state for one game (GameUserData.launch); never touched by scans, never synced.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameLaunchUserData {
    /// Programs the user added (source 'user', spec kind 'exec' only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<Vec<LaunchOption>>,
    /// Store/scan option ids the user hid (non-destructive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<Vec<String>>,
    /// Renames, by option id ('default' included).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub names: Option<IndexMap<String, String>>,
    /// Extra arguments per store/scan option ('default' keeps user.extraArgs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<IndexMap<String, String>>,
    /// The user's order of option ids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<Vec<String>>,
    /// Suggested scan ids the user turned on for the chooser.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offered: Option<Vec<String>>,
    /// The remembered choice at Play.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_id: Option<String>,
    /// Ask at every Play even with a remembered choice. Only ever `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub always_ask: Option<bool>,
    /// Steam: start with steam://launch/<appid>/Dialog so Steam shows its own launch menu. Only ever `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam_dialog: Option<bool>,
    /// The saved fields this version does not know (see Game.unknown).
    #[serde(flatten)]
    pub unknown: serde_json::Map<String, Value>,
}

/// How the session tracker decides that the game is running after launch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "mode", rename_all_fields = "camelCase")]
pub enum TrackingSpec {
    /// Any process whose executable lives under installDir counts as the game (Playnite's default for store games).
    #[serde(rename = "installDir")]
    InstallDir { install_dir: String },
    /// The game is running while any process with one of these names (without .exe, case-insensitive) exists.
    #[serde(rename = "process")]
    Process { process_names: Vec<String> },
    /// The spawned process itself is the game; the session ends when it exits (emulators, plain exes).
    #[serde(rename = "spawned")]
    Spawned,
    /// A packaged app: tracked by package family name.
    #[serde(rename = "uwp")]
    Uwp { package_family_name: String },
    /// Cannot be tracked; session is recorded as a launch only.
    #[serde(rename = "none")]
    None,
}

string_enum! {
    /// The discriminant of a TrackingSpec (`TrackingSpec['mode']`).
    TrackingSpecMode {
        InstallDir => "installDir",
        Process => "process",
        Spawned => "spawned",
        Uwp => "uwp",
        None => "none",
    }
}

impl TrackingSpec {
    pub fn mode(&self) -> TrackingSpecMode {
        match self {
            TrackingSpec::InstallDir { .. } => TrackingSpecMode::InstallDir,
            TrackingSpec::Process { .. } => TrackingSpecMode::Process,
            TrackingSpec::Spawned => TrackingSpecMode::Spawned,
            TrackingSpec::Uwp { .. } => TrackingSpecMode::Uwp,
            TrackingSpec::None => TrackingSpecMode::None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LaunchResult {
    pub ok: bool,
    /// Set when ok is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<LaunchError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
}

string_enum! {
    /// `LaunchError.kind`. save-conflict: a game the user added has a saves question open (PC Saves: both sides
    /// changed, or "Use the copy from <PC>?"); the dialog asks it.
    LaunchErrorKind {
        EmulatorMissing => "emulator-missing",
        CoreMissing => "core-missing",
        ClientMissing => "client-missing",
        FileMissing => "file-missing",
        Failed => "failed",
        SaveConflict => "save-conflict",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LaunchError {
    pub kind: LaunchErrorKind,
    pub message: String,
    /// For emulator-missing / core-missing: which emulator or core could not be found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emulator_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_file: Option<String>,
}

// PORT-NOTE: types.ts has no test file; these check the wire shapes the port must keep (tags, renames, `null`
// against absent, JavaScript's number formatting).
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::str::FromStr;

    #[test]
    fn launch_spec_keeps_the_typescript_shape() {
        let spec = LaunchSpec::Emulator {
            system_id: "snes".into(),
            rom_path: "C:\\roms\\a.sfc".into(),
            emulator_id: None,
        };
        let value = serde_json::to_value(&spec).unwrap();
        assert_eq!(
            value,
            json!({ "kind": "emulator", "systemId": "snes", "romPath": "C:\\roms\\a.sfc" })
        );
        assert_eq!(serde_json::from_value::<LaunchSpec>(value).unwrap(), spec);
        assert_eq!(spec.kind(), LaunchSpecKind::Emulator);
    }

    #[test]
    fn tracking_spec_keeps_the_typescript_shape() {
        let spec = TrackingSpec::InstallDir {
            install_dir: "D:\\Games\\X".into(),
        };
        assert_eq!(
            serde_json::to_value(&spec).unwrap(),
            json!({ "mode": "installDir", "installDir": "D:\\Games\\X" })
        );
        assert_eq!(
            serde_json::from_value::<TrackingSpec>(json!({ "mode": "none" })).unwrap(),
            TrackingSpec::None
        );
    }

    #[test]
    fn string_enums_round_trip_their_original_strings() {
        assert_eq!(LibrarySortId::MostPlayed.as_str(), "most-played");
        assert_eq!(
            LibrarySortId::from_str("title-asc").unwrap(),
            LibrarySortId::TitleAsc
        );
        assert!(LibrarySortId::from_str("playable").is_err());
        assert_eq!(
            serde_json::to_value(StreamResolution::R4K).unwrap(),
            json!("4K")
        );
        assert_eq!(STORE_SOURCES.len(), StoreSourceId::ALL.len());
        assert_eq!(SourceId::Rom.as_store(), None);
        assert_eq!(HOME_ROW_MODES.len(), 4);
    }

    #[test]
    fn events_carry_their_name_and_payload() {
        let event = PlayOutEvent::WindowFocus(WindowFocusPayload { focused: true });
        assert_eq!(event.name(), PlayOutEventName::WindowFocus);
        assert_eq!(event.name().as_str(), "window:focus");
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({ "event": "window:focus", "payload": { "focused": true } })
        );
        assert_eq!(event.payload_json().unwrap(), json!({ "focused": true }));
        assert_eq!(
            PlayOutEvent::from_payload_json(PlayOutEventName::WindowParking, json!({})).unwrap(),
            PlayOutEvent::WindowParking(EmptyPayload {})
        );
        assert_eq!(
            PlayOutEventName::from_str("peerparty:offline-notice").unwrap(),
            PlayOutEventName::PeerpartyOfflineNotice
        );
        assert_eq!(PlayOutEventName::ALL.len(), 66);
    }

    #[test]
    fn a_patch_tells_null_from_absent() {
        let patch: GameUserPatch =
            serde_json::from_value(json!({ "user": { "notes": null, "extraArgs": "-w" } }))
                .unwrap();
        let user_patch = patch.user.clone().unwrap();
        assert_eq!(user_patch.notes, Some(None));
        assert_eq!(user_patch.extra_args, Some(Some("-w".to_string())));
        assert_eq!(user_patch.title_override, None);
        let mut user = GameUserData {
            notes: Some("old".into()),
            title_override: Some("kept".into()),
            ..Default::default()
        };
        user_patch.apply_to(&mut user);
        assert_eq!(user.notes, None);
        assert_eq!(user.extra_args.as_deref(), Some("-w"));
        assert_eq!(user.title_override.as_deref(), Some("kept"));
        assert_eq!(
            serde_json::to_value(&patch).unwrap(),
            json!({ "user": { "extraArgs": "-w", "notes": null } })
        );
    }

    #[test]
    fn a_settings_patch_keeps_field_names_and_null() {
        let patch: SettingsPatch = serde_json::from_value(json!({
            "library": { "romsRoot": null, "showHidden": true },
            "input": { "swapAB": true, "deadzone": 0.25 },
            "music": { "volume": 1 }
        }))
        .unwrap();
        let library = patch.library.clone().unwrap();
        assert_eq!(library.roms_root, Some(None));
        assert_eq!(library.show_hidden, Some(true));
        assert_eq!(library.esde_home, None);
        assert_eq!(patch.input.as_ref().unwrap().swap_ab, Some(true));
        assert_eq!(
            serde_json::to_value(&patch).unwrap(),
            json!({
                "library": { "romsRoot": null, "showHidden": true },
                "input": { "deadzone": 0.25, "swapAB": true },
                "music": { "volume": 1 }
            })
        );
        assert!(!library.is_empty());
        assert!(SystemSettingsPatch::default().is_empty());
    }

    #[test]
    fn numbers_are_written_as_javascript_writes_them() {
        let scroll = LibraryScrollPosition {
            game_id: "steam:620".into(),
            offset: 120.0,
        };
        assert_eq!(
            serde_json::to_string(&scroll).unwrap(),
            r#"{"gameId":"steam:620","offset":120}"#
        );
        let scroll = LibraryScrollPosition {
            game_id: "steam:620".into(),
            offset: 12.5,
        };
        assert_eq!(
            serde_json::to_string(&scroll).unwrap(),
            r#"{"gameId":"steam:620","offset":12.5}"#
        );
        let sample = PerfSample {
            cpu_percent: Some(40.0),
            updated_at: "t".into(),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&sample).unwrap(),
            r#"{"cpuPercent":40,"memoryUsedMb":null,"memoryTotalMb":null,"gpuPercent":null,"updatedAt":"t"}"#
        );
    }
}
