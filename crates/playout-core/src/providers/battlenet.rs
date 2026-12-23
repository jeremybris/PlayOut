//! Battle.net provider (port of `src/main/providers/battlenet.ts`): installed products from the Add/Remove Programs
//! entries and the Agent's `product.db`, launched through the client.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf, MAIN_SEPARATOR};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use playout_shared::platforms::STORE_PLATFORMS;
use playout_shared::types::{
    ClientInfo, LaunchSpec, Platform, ScannedGame, SourceId, StoreSourceId, TrackingSpec,
};

use crate::i18n::t_main;
use crate::logger::{create_logger, Logger};
use crate::util::fs::{error_code, is_directory, is_file, read_json};
use crate::util::paths::{known_folders, lexical_normalize, normalize_path};
use crate::util::text::js_trim;

use super::types::{GameProvider, ScanContext};

static LOG: LazyLock<Logger> = LazyLock::new(|| create_logger("providers:battlenet"));

// Shared helpers live in core: system/uninstall.rs (Add/Remove Programs) and util/text.rs (remove_trademarks,
// display_icon_path). Re-exported so the sibling providers' existing imports keep working.
pub use crate::system::uninstall::{
    read_uninstall_entries, uninstall_entries_from_key, UninstallEntry,
};
pub use crate::util::text::{display_icon_path, remove_trademarks};

/// Node's `path.join`: the parts are appended (a part is never taken as a new root) and the whole normalized.
fn join(parts: &[&str]) -> String {
    let joined = parts
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(&MAIN_SEPARATOR.to_string());
    lexical_normalize(Path::new(&joined))
        .to_string_lossy()
        .into_owned()
}

/// Node's `path.dirname`.
fn dirname(path: &str) -> String {
    match Path::new(path).parent() {
        Some(parent) if parent.as_os_str().is_empty() => ".".to_string(),
        Some(parent) => parent.to_string_lossy().into_owned(),
        None => path.to_string(),
    }
}

/// Node's `path.basename`.
fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `path.replace(/[\\]+$/, '')`.
fn trim_backslashes(path: &str) -> &str {
    path.trim_end_matches('\\')
}

// ---------------------------------------------------------------------------
// Product table (resources/systems/battlenet-products.json)
// ---------------------------------------------------------------------------

/// How a product is installed and launched: through the Battle.net client, or a classic installer of its own.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BattlenetProductType {
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "classic")]
    Classic,
}

impl BattlenetProductType {
    pub fn as_str(&self) -> &'static str {
        match self {
            BattlenetProductType::Default => "default",
            BattlenetProductType::Classic => "classic",
        }
    }
}

impl std::str::FromStr for BattlenetProductType {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "default" => Ok(BattlenetProductType::Default),
            "classic" => Ok(BattlenetProductType::Classic),
            other => Err(anyhow::anyhow!("unknown Battle.net product type: {other}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BattlenetProduct {
    /// Product code: launch argument and externalId (WoW, Pro, D2R...).
    pub code: String,
    /// uid prefix in the Uninstall string / product.db; the Uninstall DisplayName for classic products.
    pub uid: String,
    pub name: String,
    #[serde(rename = "type")]
    pub type_: BattlenetProductType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classic_executable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_folder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executables: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_names: Option<Vec<String>>,
}

fn string_field(object: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    object.get(key).and_then(Value::as_str).map(str::to_string)
}

fn string_list_field(object: &serde_json::Map<String, Value>, key: &str) -> Option<Vec<String>> {
    object.get(key).and_then(Value::as_array).map(|list| {
        list.iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    })
}

/// The TS `isProduct` guard: an object whose code, uid and name are strings and whose type is known.
///
/// PORT-NOTE: the guard checked those four fields only and the rest was taken as typed; here an optional field of
/// another type than the interface names (a number where a string is expected) reads as absent.
fn as_product(value: &Value) -> Option<BattlenetProduct> {
    let p = value.as_object()?;
    Some(BattlenetProduct {
        code: string_field(p, "code")?,
        uid: string_field(p, "uid")?,
        name: string_field(p, "name")?,
        type_: p.get("type")?.as_str()?.parse().ok()?,
        classic_executable: string_field(p, "classicExecutable"),
        install_folder: string_field(p, "installFolder"),
        executables: string_list_field(p, "executables"),
        process_names: string_list_field(p, "processNames"),
    })
}

/// The product table. `logger`: where trouble with the file is reported (default: this module's logger).
pub async fn load_product_table(
    resources_dir: impl AsRef<Path>,
    logger: Option<&Logger>,
) -> Vec<BattlenetProduct> {
    let logger = logger.unwrap_or(&LOG);
    let file = resources_dir.as_ref().join("battlenet-products.json");
    let data: Option<Value> = read_json(&file).await;
    let Some(list) = data
        .as_ref()
        .and_then(|data| data.get("products"))
        .and_then(Value::as_array)
    else {
        logger.error(format!(
            "battlenet: product table missing or invalid at {}",
            file.display()
        ));
        return Vec::new();
    };
    let products: Vec<BattlenetProduct> = list.iter().filter_map(as_product).collect();
    if products.len() != list.len() {
        logger.warn(format!(
            "battlenet: {} malformed entries ignored in {}",
            list.len() - products.len(),
            file.display()
        ));
    }
    products
}

// ---------------------------------------------------------------------------
// product.db (protobuf) — schema from docs/research/battlenet-products.json (FriendsOfGalaxy product_db.proto);
// PlayOut reads product_installs[].{uid, product_code, settings.install_path} only, like Playnite.
// ---------------------------------------------------------------------------

pub const PRODUCT_DB_PROTO: &str = r#"syntax = "proto3";
message ProductDb { repeated ProductInstall product_installs = 1; repeated InstallHandshake active_installs = 2; repeated ActiveProcess active_processes = 3; repeated ProductConfig product_configs = 4; DownloadSettings download_settings = 5; }
message ProductInstall { string uid = 1; string product_code = 2; UserSettings settings = 3; CachedProductState cached_product_state = 4; ProductOperations product_operations = 5; }
message UserSettings { string install_path = 1; string play_region = 2; ShortcutOption desktop_shortcut = 3; ShortcutOption startmenu_shortcut = 4; LanguageSettingType language_settings = 5; string selected_text_language = 6; string selected_speech_language = 7; repeated LanguageSetting languages = 8; string gfx_override_tags = 9; string versionbranch = 10; }
message CachedProductState { BaseProductState base_product_state = 1; BackfillProgress backfill_progress = 2; RepairProgress repair_progress = 3; UpdateProgress update_progress = 4; }
message BaseProductState { bool installed = 1; bool playable = 2; bool update_complete = 3; bool background_download_available = 4; bool background_download_complete = 5; string current_version = 6; string current_version_str = 7; repeated BuildConfig installed_build_config = 8; repeated BuildConfig background_download_build_config = 9; string decryption_key = 10; repeated string completed_install_actions = 11; }
message BuildConfig { string region = 1; string build_config = 2; }
message BackfillProgress { double progress = 1; bool backgrounddownload = 2; bool paused = 3; uint64 download_limit = 4; }
message RepairProgress { double progress = 1; }
message UpdateProgress { string last_disc_set_used = 1; double progress = 2; bool disc_ignored = 3; uint64 total_to_download = 4; uint64 download_remaining = 5; }
message ProductOperations { Operation active_operation = 1; uint64 priority = 2; }
message InstallHandshake { string product = 1; string uid = 2; UserSettings settings = 3; }
message ProductConfig { string product_code = 1; string metadata_hash = 2; string timestamp = 3; }
message ActiveProcess { string process_name = 1; int32 pid = 2; repeated string uri = 3; }
message DownloadSettings { int32 download_limit = 1; int32 backfill_limit = 2; }
message LanguageSetting { string language = 1; LanguageOption option = 2; }
enum LanguageOption { NONE = 0; TEXT = 1; SPEECH = 2; TEXT_AND_SPEECH = 3; }
enum LanguageSettingType { NONE = 0; SINGLE = 1; SIMPLE = 2; ADVANCED = 3; }
enum ShortcutOption { NONE = 0; USER = 1; ALL_USERS = 2; }
enum Operation { UPDATE = 0; BACKFILL = 1; REPAIR = 2; NONE = -1; }
"#;

/// The messages of [`PRODUCT_DB_PROTO`], written by hand for `prost` (the TS parsed the schema text at run time
/// with protobufjs). Field names are the schema's (`keepCase`).
///
/// PORT-NOTE: `productDbType()` returned protobufjs's reflective `Type` of `ProductDb`; its counterpart is the
/// static type [`proto::ProductDb`] (`prost::Message::decode` / `encode_to_vec`). The two booleans PlayOut reads are
/// declared `optional` (the same bytes on the wire) so that "absent" stays apart from `false`, as
/// `toObject(message, { defaults: false })` kept it. Enum fields are their numbers (`i32`). Text fields are declared
/// `bytes` (again the same bytes on the wire) and read with [`text`]: `prost` refuses the whole file over one
/// `string` that is not UTF-8, which protobufjs decoded all the same.
pub mod proto {
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ProductDb {
        #[prost(message, repeated, tag = "1")]
        pub product_installs: Vec<ProductInstall>,
        #[prost(message, repeated, tag = "2")]
        pub active_installs: Vec<InstallHandshake>,
        #[prost(message, repeated, tag = "3")]
        pub active_processes: Vec<ActiveProcess>,
        #[prost(message, repeated, tag = "4")]
        pub product_configs: Vec<ProductConfig>,
        #[prost(message, optional, tag = "5")]
        pub download_settings: Option<DownloadSettings>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ProductInstall {
        #[prost(bytes = "vec", tag = "1")]
        pub uid: Vec<u8>,
        #[prost(bytes = "vec", tag = "2")]
        pub product_code: Vec<u8>,
        #[prost(message, optional, tag = "3")]
        pub settings: Option<UserSettings>,
        #[prost(message, optional, tag = "4")]
        pub cached_product_state: Option<CachedProductState>,
        #[prost(message, optional, tag = "5")]
        pub product_operations: Option<ProductOperations>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct UserSettings {
        #[prost(bytes = "vec", tag = "1")]
        pub install_path: Vec<u8>,
        #[prost(bytes = "vec", tag = "2")]
        pub play_region: Vec<u8>,
        /// `ShortcutOption`.
        #[prost(int32, tag = "3")]
        pub desktop_shortcut: i32,
        /// `ShortcutOption`.
        #[prost(int32, tag = "4")]
        pub startmenu_shortcut: i32,
        /// `LanguageSettingType`.
        #[prost(int32, tag = "5")]
        pub language_settings: i32,
        #[prost(bytes = "vec", tag = "6")]
        pub selected_text_language: Vec<u8>,
        #[prost(bytes = "vec", tag = "7")]
        pub selected_speech_language: Vec<u8>,
        #[prost(message, repeated, tag = "8")]
        pub languages: Vec<LanguageSetting>,
        #[prost(bytes = "vec", tag = "9")]
        pub gfx_override_tags: Vec<u8>,
        #[prost(bytes = "vec", tag = "10")]
        pub versionbranch: Vec<u8>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct CachedProductState {
        #[prost(message, optional, tag = "1")]
        pub base_product_state: Option<BaseProductState>,
        #[prost(message, optional, tag = "2")]
        pub backfill_progress: Option<BackfillProgress>,
        #[prost(message, optional, tag = "3")]
        pub repair_progress: Option<RepairProgress>,
        #[prost(message, optional, tag = "4")]
        pub update_progress: Option<UpdateProgress>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct BaseProductState {
        #[prost(bool, optional, tag = "1")]
        pub installed: Option<bool>,
        #[prost(bool, optional, tag = "2")]
        pub playable: Option<bool>,
        #[prost(bool, tag = "3")]
        pub update_complete: bool,
        #[prost(bool, tag = "4")]
        pub background_download_available: bool,
        #[prost(bool, tag = "5")]
        pub background_download_complete: bool,
        #[prost(bytes = "vec", tag = "6")]
        pub current_version: Vec<u8>,
        #[prost(bytes = "vec", tag = "7")]
        pub current_version_str: Vec<u8>,
        #[prost(message, repeated, tag = "8")]
        pub installed_build_config: Vec<BuildConfig>,
        #[prost(message, repeated, tag = "9")]
        pub background_download_build_config: Vec<BuildConfig>,
        #[prost(bytes = "vec", tag = "10")]
        pub decryption_key: Vec<u8>,
        #[prost(bytes = "vec", repeated, tag = "11")]
        pub completed_install_actions: Vec<Vec<u8>>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct BuildConfig {
        #[prost(bytes = "vec", tag = "1")]
        pub region: Vec<u8>,
        #[prost(bytes = "vec", tag = "2")]
        pub build_config: Vec<u8>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct BackfillProgress {
        #[prost(double, tag = "1")]
        pub progress: f64,
        #[prost(bool, tag = "2")]
        pub backgrounddownload: bool,
        #[prost(bool, tag = "3")]
        pub paused: bool,
        #[prost(uint64, tag = "4")]
        pub download_limit: u64,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct RepairProgress {
        #[prost(double, tag = "1")]
        pub progress: f64,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct UpdateProgress {
        #[prost(bytes = "vec", tag = "1")]
        pub last_disc_set_used: Vec<u8>,
        #[prost(double, tag = "2")]
        pub progress: f64,
        #[prost(bool, tag = "3")]
        pub disc_ignored: bool,
        #[prost(uint64, tag = "4")]
        pub total_to_download: u64,
        #[prost(uint64, tag = "5")]
        pub download_remaining: u64,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ProductOperations {
        /// `Operation`.
        #[prost(int32, tag = "1")]
        pub active_operation: i32,
        #[prost(uint64, tag = "2")]
        pub priority: u64,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct InstallHandshake {
        #[prost(bytes = "vec", tag = "1")]
        pub product: Vec<u8>,
        #[prost(bytes = "vec", tag = "2")]
        pub uid: Vec<u8>,
        #[prost(message, optional, tag = "3")]
        pub settings: Option<UserSettings>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ProductConfig {
        #[prost(bytes = "vec", tag = "1")]
        pub product_code: Vec<u8>,
        #[prost(bytes = "vec", tag = "2")]
        pub metadata_hash: Vec<u8>,
        #[prost(bytes = "vec", tag = "3")]
        pub timestamp: Vec<u8>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ActiveProcess {
        #[prost(bytes = "vec", tag = "1")]
        pub process_name: Vec<u8>,
        #[prost(int32, tag = "2")]
        pub pid: i32,
        #[prost(bytes = "vec", repeated, tag = "3")]
        pub uri: Vec<Vec<u8>>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct DownloadSettings {
        #[prost(int32, tag = "1")]
        pub download_limit: i32,
        #[prost(int32, tag = "2")]
        pub backfill_limit: i32,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct LanguageSetting {
        #[prost(bytes = "vec", tag = "1")]
        pub language: Vec<u8>,
        /// `LanguageOption`.
        #[prost(int32, tag = "2")]
        pub option: i32,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
    #[repr(i32)]
    pub enum LanguageOption {
        None = 0,
        Text = 1,
        Speech = 2,
        TextAndSpeech = 3,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
    #[repr(i32)]
    pub enum LanguageSettingType {
        None = 0,
        Single = 1,
        Simple = 2,
        Advanced = 3,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
    #[repr(i32)]
    pub enum ShortcutOption {
        None = 0,
        User = 1,
        AllUsers = 2,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
    #[repr(i32)]
    pub enum Operation {
        Update = 0,
        Backfill = 1,
        Repair = 2,
        None = -1,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProductInstall {
    pub uid: String,
    pub product_code: String,
    /// Install path with Windows separators, or '' when absent.
    pub install_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playable: Option<bool>,
}

/// A text field of [`proto`]: bytes that are not UTF-8 become U+FFFD.
fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Decode the raw bytes of product.db into the product installs Playnite reads. Fails on malformed input.
pub fn parse_product_db(buffer: &[u8]) -> anyhow::Result<Vec<ProductInstall>> {
    let db = <proto::ProductDb as prost::Message>::decode(buffer)?;
    let mut installs = Vec::new();
    for item in db.product_installs {
        if item.uid.is_empty() && item.product_code.is_empty() {
            continue;
        }
        let state = item
            .cached_product_state
            .as_ref()
            .and_then(|cached| cached.base_product_state.as_ref());
        let install_path = item
            .settings
            .as_ref()
            .map(|settings| text(&settings.install_path).replace('/', "\\"))
            .unwrap_or_default();
        installs.push(ProductInstall {
            install_path: trim_backslashes(&install_path).to_string(),
            installed: state.and_then(|s| s.installed),
            playable: state.and_then(|s| s.playable),
            uid: text(&item.uid),
            product_code: text(&item.product_code),
        });
    }
    Ok(installs)
}

pub fn product_db_path() -> PathBuf {
    known_folders()
        .program_data
        .join("Battle.net")
        .join("Agent")
        .join("product.db")
}

// ---------------------------------------------------------------------------
// Detection (pure functions over registry entries / product.db rows)
// ---------------------------------------------------------------------------

/// Where a product was found.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DetectedVia {
    #[serde(rename = "registry")]
    Registry,
    #[serde(rename = "product.db")]
    ProductDb,
    #[serde(rename = "classic")]
    Classic,
}

impl DetectedVia {
    pub fn as_str(&self) -> &'static str {
        match self {
            DetectedVia::Registry => "registry",
            DetectedVia::ProductDb => "product.db",
            DetectedVia::Classic => "classic",
        }
    }
}

impl std::str::FromStr for DetectedVia {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "registry" => Ok(DetectedVia::Registry),
            "product.db" => Ok(DetectedVia::ProductDb),
            "classic" => Ok(DetectedVia::Classic),
            other => Err(anyhow::anyhow!("unknown detection source: {other}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DetectedProduct {
    pub product: BattlenetProduct,
    pub install_dir: String,
    /// The uid as found (registry --uid=... or product.db uid); classic products have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    pub via: DetectedVia,
}

static UID_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)Battle\.net.*--uid=(.*?)[\s\x{FEFF}]").expect("uid regex"));
static TEST_BUILD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(test|beta)$").expect("test build regex"));
/// product.db uids such as `pro_beta` or `wow_ptr` that only prefix-match a product are test builds, not the game.
static TEST_UID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)[_-](beta|test|ptr|alpha)$").expect("test uid regex"));

pub fn find_product_by_uid<'a>(
    products: &'a [BattlenetProduct],
    uid: &str,
) -> Option<&'a BattlenetProduct> {
    let lower = uid.to_lowercase();
    let exact = products
        .iter()
        .find(|p| p.type_ == BattlenetProductType::Default && p.uid.to_lowercase() == lower);
    if exact.is_some() {
        return exact;
    }
    if TEST_UID.is_match(uid) {
        return None;
    }
    products.iter().find(|p| {
        p.type_ == BattlenetProductType::Default && lower.starts_with(&p.uid.to_lowercase())
    })
}

/// Playnite's registry pass: Battle.net uninstall strings (`--uid=wow_enus`) and the two classic installers.
pub fn detect_from_uninstall_entries(
    entries: &[UninstallEntry],
    products: &[BattlenetProduct],
    exists: impl Fn(&str) -> bool,
) -> Vec<DetectedProduct> {
    let mut found: Vec<DetectedProduct> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for entry in entries {
        if entry.uninstall_string.is_empty() || entry.install_location.is_empty() {
            continue;
        }
        if let Some(captures) = UID_REGEX.captures(&entry.uninstall_string) {
            if TEST_BUILD.is_match(js_trim(&entry.display_name)) {
                continue;
            }
            let uid = captures.get(1).map_or("", |m| m.as_str());
            let Some(product) = find_product_by_uid(products, uid) else {
                continue;
            };
            if seen.contains(&product.code) {
                continue;
            }
            let install_dir = entry.install_location.replace('/', "\\");
            let install_dir = trim_backslashes(&install_dir).to_string();
            if !exists(&install_dir) {
                continue;
            }
            seen.insert(product.code.clone());
            found.push(DetectedProduct {
                product: product.clone(),
                install_dir,
                uid: Some(uid.to_string()),
                via: DetectedVia::Registry,
            });
            continue;
        }
        if entry.publisher != "Blizzard Entertainment" {
            continue;
        }
        for product in products {
            if product.type_ != BattlenetProductType::Classic
                || product.uid != entry.display_name
                || seen.contains(&product.code)
            {
                continue;
            }
            let install_dir = trim_backslashes(&entry.install_location).to_string();
            let Some(classic_executable) = product
                .classic_executable
                .as_deref()
                .filter(|exe| !exe.is_empty())
            else {
                continue;
            };
            if !exists(&join(&[&install_dir, classic_executable])) {
                continue;
            }
            seen.insert(product.code.clone());
            found.push(DetectedProduct {
                product: product.clone(),
                install_dir,
                uid: None,
                via: DetectedVia::Classic,
            });
        }
    }
    found
}

/// product.db pass: adds products the registry did not list (exact uid match first, then prefix).
pub fn detect_from_product_db(
    installs: &[ProductInstall],
    products: &[BattlenetProduct],
    already: &[DetectedProduct],
    exists: impl Fn(&str) -> bool,
) -> Vec<DetectedProduct> {
    let mut seen: HashSet<String> = already.iter().map(|d| d.product.code.clone()).collect();
    let mut found = Vec::new();
    for install in installs {
        if install.uid.is_empty() {
            continue;
        }
        let Some(product) = find_product_by_uid(products, &install.uid) else {
            continue;
        };
        if seen.contains(&product.code) {
            continue;
        }
        if install.install_path.is_empty() || !exists(&install.install_path) {
            continue;
        }
        seen.insert(product.code.clone());
        found.push(DetectedProduct {
            product: product.clone(),
            install_dir: install.install_path.clone(),
            uid: Some(install.uid.clone()),
            via: DetectedVia::ProductDb,
        });
    }
    found
}

// ---------------------------------------------------------------------------
// ScannedGame construction
// ---------------------------------------------------------------------------

pub fn build_scanned_game(
    detected: &DetectedProduct,
    client_exe: Option<&str>,
    exe_path: Option<&str>,
) -> ScannedGame {
    let product = &detected.product;
    let install_dir = &detected.install_dir;
    let client_exe = client_exe.filter(|exe| !exe.is_empty());
    let classic_executable = product
        .classic_executable
        .as_deref()
        .filter(|exe| !exe.is_empty());
    let launch = match (product.type_, classic_executable, client_exe) {
        (BattlenetProductType::Classic, Some(classic_executable), _) => LaunchSpec::Exec {
            file: join(&[install_dir, classic_executable]),
            args: Vec::new(),
            cwd: Some(install_dir.clone()),
        },
        // Playnite: "<client>\Battle.net.exe" --exec="launch <code>"; the client must already be running.
        (_, _, Some(client_exe)) => LaunchSpec::Exec {
            file: client_exe.to_string(),
            args: vec![format!("--exec=launch {}", product.code)],
            cwd: Some(dirname(client_exe)),
        },
        _ => LaunchSpec::Uri {
            uri: format!("battlenet://{}", product.code),
        },
    };
    let process_names: Vec<String> = product
        .process_names
        .iter()
        .flatten()
        .filter(|name| !js_trim(name).is_empty())
        .cloned()
        .collect();
    let tracking = if process_names.is_empty() {
        TrackingSpec::InstallDir {
            install_dir: install_dir.clone(),
        }
    } else {
        TrackingSpec::Process { process_names }
    };
    let mut extra: IndexMap<String, Value> = IndexMap::new();
    extra.insert("productCode".into(), Value::from(product.code.clone()));
    extra.insert("installedVia".into(), Value::from(detected.via.as_str()));
    extra.insert(
        "launchesViaClient".into(),
        Value::from(product.type_ != BattlenetProductType::Classic),
    );
    if let Some(uid) = detected.uid.as_deref().filter(|uid| !uid.is_empty()) {
        extra.insert("uid".into(), Value::from(uid));
    }
    if let Some(client_exe) = client_exe {
        extra.insert("clientPath".into(), Value::from(client_exe));
    }
    ScannedGame {
        source: SourceId::Battlenet,
        external_id: product.code.clone(),
        platform_id: "battlenet".to_string(),
        title: remove_trademarks(&product.name),
        install_dir: Some(install_dir.clone()),
        exe_path: exe_path.map(str::to_string),
        rom_path: None,
        launch,
        tracking,
        launch_options: None,
        launch_name: None,
        store_playtime_minutes: None,
        last_played: None,
        local_media: None,
        metadata: None,
        extra: Some(extra),
    }
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

pub fn client_dir_from_uninstall_entries(entries: &[UninstallEntry]) -> Option<String> {
    entries
        .iter()
        .find(|e| e.uninstall_string.contains("-uid=battle.net") && !e.install_location.is_empty())
        .map(|entry| trim_backslashes(&entry.install_location).to_string())
}

async fn find_client_exe() -> anyhow::Result<Option<String>> {
    let entries = read_uninstall_entries(Default::default()).await?;
    let mut candidates: Vec<String> = Vec::new();
    if let Some(from_registry) = client_dir_from_uninstall_entries(&entries) {
        candidates.push(join(&[&from_registry, "Battle.net.exe"]));
    }
    let folders = known_folders();
    for root in [&folders.program_files_x86, &folders.program_files] {
        candidates.push(
            root.join("Battle.net")
                .join("Battle.net.exe")
                .to_string_lossy()
                .into_owned(),
        );
    }
    for candidate in candidates {
        if is_file(&candidate).await {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

async fn read_product_db(logger: &Logger) -> Vec<ProductInstall> {
    let file = product_db_path();
    let buffer = match tokio::fs::read(&file).await {
        Ok(buffer) => buffer,
        Err(err) => {
            if error_code(&err) != "ENOENT" {
                logger.warn(format!("battlenet: cannot read {}: {err}", file.display()));
            }
            return Vec::new();
        }
    };
    match parse_product_db(&buffer) {
        Ok(installs) => installs,
        Err(err) => {
            logger.warn(format!(
                "battlenet: {} could not be decoded ({} bytes): {err}",
                file.display(),
                buffer.len()
            ));
            Vec::new()
        }
    }
}

async fn first_existing_executable(
    install_dir: &str,
    product: &BattlenetProduct,
) -> Option<String> {
    let classic = product
        .classic_executable
        .as_ref()
        .filter(|exe| product.type_ == BattlenetProductType::Classic && !exe.is_empty());
    let relatives: Vec<&String> = match classic {
        Some(classic) => vec![classic],
        None => product.executables.iter().flatten().collect(),
    };
    for rel in relatives {
        let candidate = join(&[install_dir, rel]);
        if is_file(&candidate).await {
            return Some(candidate);
        }
    }
    None
}

async fn scan(ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
    let products = load_product_table(&ctx.resources_dir, Some(&ctx.log)).await;
    if products.is_empty() {
        return Ok(Vec::new());
    }
    let client_exe = find_client_exe().await?;
    let entries = read_uninstall_entries(Default::default()).await?;

    // Existence checks are synchronous in the pure matchers; resolve them up front for the paths that matter.
    let mut dir_checks: HashMap<String, bool> = HashMap::new();
    let mut registry_paths: Vec<String> = Vec::new();
    let mut add_path = |path: String| {
        if !registry_paths.contains(&path) {
            registry_paths.push(path);
        }
    };
    for e in &entries {
        if e.install_location.is_empty() {
            continue;
        }
        let dir = e.install_location.replace('/', "\\");
        let dir = trim_backslashes(&dir).to_string();
        if UID_REGEX.is_match(&e.uninstall_string) {
            add_path(dir.clone());
        }
        if e.publisher == "Blizzard Entertainment" {
            for p in &products {
                let Some(classic_executable) = p
                    .classic_executable
                    .as_deref()
                    .filter(|exe| !exe.is_empty())
                else {
                    continue;
                };
                if p.type_ == BattlenetProductType::Classic && p.uid == e.display_name {
                    add_path(join(&[&dir, classic_executable]));
                }
            }
        }
    }
    let checked = futures::future::join_all(registry_paths.iter().map(|p| async move {
        let found = if basename(p).to_lowercase().ends_with(".exe") {
            is_file(p).await
        } else {
            is_directory(p).await
        };
        (normalize_path(p), found)
    }))
    .await;
    dir_checks.extend(checked);
    let from_registry = detect_from_uninstall_entries(&entries, &products, |path| {
        dir_checks
            .get(&normalize_path(path))
            .copied()
            .unwrap_or(false)
    });
    (ctx.progress)(
        from_registry.len(),
        Some(&t_main("mainApp.scan.battlenet", None)),
    );

    let installs = read_product_db(&ctx.log).await;
    let checked =
        futures::future::join_all(installs.iter().filter(|i| !i.install_path.is_empty()).map(
            |i| async move {
                (
                    normalize_path(&i.install_path),
                    is_directory(&i.install_path).await,
                )
            },
        ))
        .await;
    dir_checks.extend(checked);
    let from_db = detect_from_product_db(&installs, &products, &from_registry, |path| {
        dir_checks
            .get(&normalize_path(path))
            .copied()
            .unwrap_or(false)
    });

    // PORT-NOTE: the TS wrapped each game in a try/catch that skipped it with a warning; nothing in the loop can
    // fail here (a missing executable is `None`), so there is nothing to catch.
    let mut games: Vec<ScannedGame> = Vec::new();
    for d in from_registry.iter().chain(from_db.iter()) {
        let exe_path = first_existing_executable(&d.install_dir, &d.product).await;
        games.push(build_scanned_game(
            d,
            client_exe.as_deref(),
            exe_path.as_deref(),
        ));
        (ctx.progress)(games.len(), Some(&d.product.name));
    }
    ctx.log.info(format!(
        "battlenet: {} game(s) ({} from registry, {} from product.db, {} product.db rows)",
        games.len(),
        from_registry.len(),
        from_db.len(),
        installs.len()
    ));
    Ok(games)
}

/// The Battle.net provider (`battlenetProvider`); see [`battlenet_provider`] for the shared instance.
#[derive(Debug, Clone, Copy, Default)]
pub struct BattlenetProvider;

#[async_trait]
impl GameProvider for BattlenetProvider {
    fn id(&self) -> SourceId {
        SourceId::Battlenet
    }

    fn name(&self) -> String {
        "Battle.net".to_string()
    }

    fn platforms(&self) -> Vec<Platform> {
        STORE_PLATFORMS
            .get(&StoreSourceId::Battlenet)
            .cloned()
            .into_iter()
            .collect()
    }

    async fn detect_client(&self) -> anyhow::Result<ClientInfo> {
        Ok(match find_client_exe().await {
            Ok(Some(exe)) => ClientInfo {
                installed: true,
                path: Some(exe),
                version: None,
            },
            Ok(None) => ClientInfo::default(),
            Err(err) => {
                LOG.warn(format!("detectClient failed: {err}"));
                ClientInfo::default()
            }
        })
    }

    async fn scan_installed(&self, ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
        match scan(ctx).await {
            Ok(games) => Ok(games),
            Err(err) => {
                ctx.log.error_with("battlenet: scan failed", &err);
                Ok(Vec::new())
            }
        }
    }
}

/// The one Battle.net provider of the app (the TS `battlenetProvider` constant).
pub fn battlenet_provider() -> Arc<dyn GameProvider> {
    static PROVIDER: LazyLock<Arc<BattlenetProvider>> =
        LazyLock::new(|| Arc::new(BattlenetProvider));
    PROVIDER.clone()
}
