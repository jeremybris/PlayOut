// PlayOut's own resources (mame-assets.json) and everything in the ROM folders are read from the disk as it is: the
// TS kept Electron's asar-patched fs away from the ROM folders (util/real-fs.ts), which Rust has no need for.
//
// PORT-NOTE: GAME_FOLDER_EXECUTABLES, is_game_folder_executable_name, rom_game_folder, stale_game_folder_size and
// path_key were ported first (batch core:store:1, for store/library_store.rs); the rest of the file follows them, so
// the order of the items is not the TS file's.

use std::collections::HashSet;
use std::path::{Path, PathBuf, MAIN_SEPARATOR_STR};
use std::sync::{Arc, LazyLock};

use anyhow::anyhow;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use playout_shared::collation::locale_compare_en;
use playout_shared::types::{
    Game, GameInstallSizeHow, LaunchSpec, ScannedGame, SourceId, SystemDefinition, TrackingSpec,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::sfo::sfo_file_string;
use super::systems::zod;
use crate::logger::Logger;
use crate::services::held_files::is_held_dir_name;
use crate::util::fs::{is_file, list_dir, read_text_if_exists, stat_safe, Dirent};
use crate::util::paths::resolve;
use crate::util::text::clean_rom_title;

/// One platform's dumped-game executable rule (see the comment on the TS `GAME_FOLDER_EXECUTABLES`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GameFolderExecutableRule {
    pub file: &'static str,
    pub emulator_id: Option<&'static str>,
    pub nested: bool,
    pub alone: bool,
}

/// The file that makes a folder one game of a platform to the ROM scan, by platform key: a PS4 / PS5 dump's eboot.bin,
/// an extracted Xbox / Xbox 360 game folder's default.xbe / default.xex. `nested`: the rule holds only below the
/// system folder; `alone`: a folder holding only that file is still a game.
pub(crate) const GAME_FOLDER_EXECUTABLES: &[(&str, GameFolderExecutableRule)] = &[
    (
        "ps4",
        GameFolderExecutableRule {
            file: "eboot.bin",
            emulator_id: Some("shadps4-eboot-bin-standalone"),
            nested: false,
            alone: false,
        },
    ),
    (
        "ps5",
        GameFolderExecutableRule {
            file: "eboot.bin",
            emulator_id: None,
            nested: false,
            alone: false,
        },
    ),
    (
        "xbox",
        GameFolderExecutableRule {
            file: "default.xbe",
            emulator_id: Some("cxbx-reloaded-standalone"),
            nested: true,
            alone: true,
        },
    ),
    (
        "xbox360",
        GameFolderExecutableRule {
            file: "default.xex",
            emulator_id: None,
            nested: true,
            alone: true,
        },
    ),
];

fn game_folder_executable_rule(platform_key: &str) -> Option<&'static GameFolderExecutableRule> {
    GAME_FOLDER_EXECUTABLES
        .iter()
        .find(|(key, _)| *key == platform_key)
        .map(|(_, rule)| rule)
}

/// `name` is a dumped game's executable (eboot.bin), the file that makes its folder a game to the ROM scan.
pub fn is_game_folder_executable_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    GAME_FOLDER_EXECUTABLES
        .iter()
        .any(|(_, rule)| rule.file == lower)
}

/// The fields `rom_game_folder` reads of a game: the TS takes any object with `externalId`, `platformId?` and
/// `extra?` (a library `Game` as well as a freshly scanned `ScannedGame`).
pub trait RomFolderGame {
    fn external_id(&self) -> &str;
    fn platform_id(&self) -> Option<&str>;
    fn extra(&self) -> Option<&IndexMap<String, Value>>;
}

impl RomFolderGame for Game {
    fn external_id(&self) -> &str {
        &self.external_id
    }
    fn platform_id(&self) -> Option<&str> {
        Some(&self.platform_id)
    }
    fn extra(&self) -> Option<&IndexMap<String, Value>> {
        self.extra.as_ref()
    }
}

impl RomFolderGame for ScannedGame {
    fn external_id(&self) -> &str {
        &self.external_id
    }
    fn platform_id(&self) -> Option<&str> {
        Some(&self.platform_id)
    }
    fn extra(&self) -> Option<&IndexMap<String, Value>> {
        self.extra.as_ref()
    }
}

/// The folder that is the whole game when a ROM game is launched through a dumped-game executable (a PS4 dump's
/// eboot.bin): the folder holding `main_path`, absolute. None for every other ROM, and for an executable lying
/// directly in a system folder (`ps4\eboot.bin`: the system folder is never one game). The scanner records the folder
/// as extra.gameFolder; a record without it still counts when the file is its platform's executable.
pub fn rom_game_folder<G: RomFolderGame + ?Sized>(main_path: &str, game: &G) -> Option<String> {
    let segments = game
        .external_id()
        .split(['\\', '/'])
        .filter(|s| !s.is_empty())
        .count();
    if segments < 3 {
        return None;
    }
    let name = std::path::Path::new(main_path)
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if !is_game_folder_executable_name(&name) {
        return None;
    }
    let resolved = crate::util::paths::resolve(main_path);
    let folder = resolved
        .parent()
        .unwrap_or(resolved.as_path())
        .to_string_lossy()
        .into_owned();
    if let Some(recorded) = game
        .extra()
        .and_then(|extra| extra.get("gameFolder"))
        .and_then(Value::as_str)
    {
        if !recorded.is_empty() && path_key(recorded) == path_key(&folder) {
            return Some(folder);
        }
    }
    let rule = game
        .platform_id()
        .filter(|id| !id.is_empty())
        .and_then(game_folder_executable_rule);
    match rule {
        Some(rule) if rule.file == name => Some(folder),
        _ => None,
    }
}

/// A dumped-game ROM (rom_game_folder) whose stored measured size is not of its whole folder: one taken of its
/// eboot.bin alone before PlayOut measured the folder. Such a size is no size of the game; the install-size pass
/// measures the folder again (its measuredPath differs). False for every other game, and for the user's own or a
/// store's size.
pub fn stale_game_folder_size(game: &Game) -> bool {
    let Some(size) = game.install_size.as_ref() else {
        return false;
    };
    if game.source != SourceId::Rom || size.how == GameInstallSizeHow::Store {
        return false;
    }
    let main_path = game.rom_path.as_deref().unwrap_or(&game.external_id);
    let Some(folder) = rom_game_folder(main_path, game) else {
        return false;
    };
    match size.path.as_deref() {
        Some(path) if !path.is_empty() => path_key(path) != path_key(&folder),
        _ => true,
    }
}

/// A path as a comparison key: absolute, backslashes, lower-case.
pub(crate) fn path_key(p: &str) -> String {
    crate::util::paths::resolve(p)
        .to_string_lossy()
        .replace('/', "\\")
        .to_lowercase()
}

/// Says which system a ROM-root subfolder belongs to (`SystemCatalog::find_system_for_folder`).
pub type FindSystemForFolder = Arc<dyn Fn(&str) -> Option<SystemDefinition> + Send + Sync>;

/// Reports the scan's progress: the games found so far, and a message.
pub type RomScanProgress = Arc<dyn Fn(usize, Option<&str>) + Send + Sync>;

#[derive(Clone)]
pub struct RomScanOptions {
    pub roms_root: PathBuf,
    pub find_system_for_folder: FindSystemForFolder,
    pub log: Logger,
    pub progress: Option<RomScanProgress>,
    /// Maximum directory depth below a system folder (default 8).
    pub max_depth: Option<usize>,
    /// Lower-cased MAME BIOS and device set names (resources/systems/mame-assets.json, see load_mame_assets). Files
    /// with such a stem are not games in arcade / Neo Geo folders, as in ES-DE (FileData::isArcadeAsset). Without
    /// the set nothing is filtered.
    pub arcade_assets: Option<Arc<HashSet<String>>>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RomScanResult {
    pub games: Vec<ScannedGame>,
    /// ROM-root subfolders that matched no system.
    pub unknown_folders: Vec<String>,
    /// Ids of the systems whose folders were scanned (including empty ones).
    pub systems_scanned: Vec<String>,
}

/// Folders that hold art, manuals, BIOS files or saves rather than games (anywhere below the ROM root).
const SKIPPED_FOLDERS: &[&str] = &[
    "media",
    "images",
    "manuals",
    "videos",
    "downloaded_media",
    "bios",
    "saves",
    "savestates",
    // Emulation\roms\PS3 HDD: where RPCS3's dev_hdd0 was before 0.1.120 (now Updates and DLC\PS3); not a system
    // folder.
    "ps3 hdd",
];

static PLAYOUT_SET_ASIDE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.playout-(new|old(-[0-9]+)?)$").expect("static regex"));

/// A folder the scan never looks into: SKIPPED_FOLDERS, and PlayOut's own set-aside and in-progress folders
/// (roms\PS3 HDD.playout-old after the PS3 HDD moved to Updates and DLC, a .playout-new copy).
fn is_skipped_folder(name: &str) -> bool {
    let lower = name.to_lowercase();
    SKIPPED_FOLDERS.contains(&lower.as_str()) || PLAYOUT_SET_ASIDE.is_match(&lower)
}

/// Housekeeping files that are never games even when their extension matches.
const IGNORED_FILES: &[&str] = &[
    "desktop.ini",
    "thumbs.db",
    "noload.txt",
    "flatten.txt",
    "systeminfo.txt",
    "systems.txt",
    "gamelist.xml",
];

/// ES-DE hides MAME BIOS and device sets as "arcade assets" for systems on the arcade and neogeo platforms. PlayOut
/// maps ES-DE's `mame` system to its own platformKey, so it is listed here too.
const ARCADE_PLATFORM_KEYS: &[&str] = &["arcade", "mame", "neogeo"];

/// `mameAssetsSchema`: { _license?: string, bioses: string[], devices: string[] } (no empty names).
fn parse_mame_assets_file(raw: &Value) -> Result<(Vec<String>, Vec<String>), Vec<zod::Issue>> {
    let mut issues = Vec::new();
    let Value::Object(object) = raw else {
        zod::invalid_type(&mut issues, &[], "object", Some(raw));
        return Err(issues);
    };
    zod::optional_string(
        &mut issues,
        &["_license".to_string()],
        object.get("_license"),
    );
    let bioses = zod::string_array(
        &mut issues,
        &["bioses".to_string()],
        object.get("bioses"),
        false,
    );
    let devices = zod::string_array(
        &mut issues,
        &["devices".to_string()],
        object.get("devices"),
        false,
    );
    match (bioses, devices) {
        (Some(bioses), Some(devices)) if issues.is_empty() => Ok((bioses, devices)),
        _ => Err(issues),
    }
}

/// Parse the JSON text of mame-assets.json into one lower-cased set of BIOS + device names. `source` (default
/// 'mame-assets.json') names the file in the error.
pub fn parse_mame_assets(text: &str, source: Option<&str>) -> anyhow::Result<HashSet<String>> {
    let source = source.unwrap_or("mame-assets.json");
    let raw: Value = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(text))
        .map_err(|err| anyhow!("{source} is not valid JSON: {err}"))?;
    let (bioses, devices) = parse_mame_assets_file(&raw)
        .map_err(|issues| anyhow!("{source} is malformed: {}", zod::format_issues(&issues)))?;
    let mut names = HashSet::new();
    for name in bioses.iter().chain(devices.iter()) {
        names.insert(name.to_lowercase());
    }
    if names.is_empty() {
        return Err(anyhow!("{source} lists no MAME BIOS or device sets"));
    }
    Ok(names)
}

/// Read resources/systems/mame-assets.json once (synchronously, at service creation): the MAME BIOS and device set
/// names ES-DE ships in resources/MAME/mamebioses.xml and mamedevices.xml, generated by scripts/build-systems.mjs.
pub fn load_mame_assets(file: impl AsRef<Path>) -> anyhow::Result<HashSet<String>> {
    let file = file.as_ref();
    let bytes = std::fs::read(file).map_err(|err| {
        anyhow!(
            "Cannot read the MAME BIOS/device list at {}: {err}",
            file.display()
        )
    })?;
    // readFileSync(file, 'utf8'): bytes that are not UTF-8 become U+FFFD.
    let text = String::from_utf8_lossy(&bytes);
    parse_mame_assets(&text, Some(&file.to_string_lossy()))
}

/// A PS3 game folder's kind: a disc dump (it holds PS3_GAME: Convert makes an ISO of it) or a PSN / HDD game (USRDIR
/// at its top: Convert makes a package of it). Recorded as extra.ps3Kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Ps3Kind {
    #[serde(rename = "disc")]
    Disc,
    #[serde(rename = "psn")]
    Psn,
}

impl Ps3Kind {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Ps3Kind::Disc => "disc",
            Ps3Kind::Psn => "psn",
        }
    }
}

impl std::str::FromStr for Ps3Kind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "disc" => Ok(Ps3Kind::Disc),
            "psn" => Ok(Ps3Kind::Psn),
            other => Err(anyhow!("not a PS3 folder kind: {other}")),
        }
    }
}

/// One ROM file or game directory the walk found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Candidate {
    pub path: PathBuf,
    pub name: String,
    pub is_directory: bool,
    pub size: u64,
    /// Game folder whose name gives the title (a PS4 dump launched through the eboot.bin at `path`).
    pub game_folder: Option<PathBuf>,
    /// Emulator command that takes `path`, used unless the user picked another one for the game.
    pub emulator_id: Option<String>,
    /// A PS3 game folder's kind (see [`Ps3Kind`]).
    pub ps3_kind: Option<Ps3Kind>,
    /// A folder whose name has no extension to strip (a PS3 game folder named without .ps3).
    pub plain_folder: bool,
}

// Systems whose games are dumped as a folder of files with one executable to launch, by platformKey
// (GAME_FOLDER_EXECUTABLES above). A PS4 dump (`PS4\DRIVECLUB - [EU]\`) holds eboot.bin plus many other .bin files
// (in sce_module and elsewhere), and ES-DE's ps4 system lists .bin as a game extension: the folder is the game,
// launched through its eboot.bin with shadPS4's eboot.bin command, and nothing else inside it is a game. A PS5 dump
// (`PS5\Astro Bot - [US]\`) is the same: eboot.bin beside sce_sys\ and sce_module\. No emulator runs PS5 games yet,
// so it has no emulatorId and Play says so (launch_command). An extracted Xbox or Xbox 360 game folder (what
// Convert makes of a disc image, a "Games on Demand" folder) is one game through its default.xbe / default.xex:
// other .xbe / .xex files and the 360's extensionless files in it ($SystemUpdate, nxeart) are not games. Those
// rules hold only below the system folder (`nested`: a default.xex lying in xbox360 itself is listed as a file),
// and a folder holding only that file is still a game (`alone`: homebrew is often just its default.xex). An Xbox
// folder starts in Cxbx-Reloaded: xemu boots only disc images.

/// The file that makes a folder one game of this platform to the ROM scan (eboot.bin, default.xex), if it has one.
pub fn game_folder_executable_file(platform_key: &str) -> Option<&'static str> {
    game_folder_executable_rule(platform_key).map(|rule| rule.file)
}

/// What a PS3 game folder is, by its layout, as RPCS3 boots it: a disc (JB folder: PS3_GAME in it) or a PSN game
/// (USRDIR in it). `strict` (default false; a folder whose name carries no .ps3 / .ps3dir) also wants the PSN
/// game's PARAM.SFO to say it is a game (category HG).
pub async fn ps3_folder_kind(
    dir: impl AsRef<Path>,
    strict: impl Into<Option<bool>>,
) -> Option<Ps3Kind> {
    let dir = dir.as_ref().to_path_buf();
    let strict = strict.into().unwrap_or(false);
    if stat_safe(dir.join("PS3_GAME"))
        .await
        .is_some_and(|s| s.is_dir())
    {
        return Some(Ps3Kind::Disc);
    }
    if !stat_safe(dir.join("USRDIR"))
        .await
        .is_some_and(|s| s.is_dir())
    {
        return None;
    }
    if !strict {
        return Some(Ps3Kind::Psn);
    }
    // Only a game RPCS3 boots (category HG): an update, DLC or game-data folder from a dev_hdd0 has the same
    // layout.
    if sfo_file_string(dir.join("PARAM.SFO"), "CATEGORY")
        .await
        .as_deref()
        == Some("HG")
    {
        Some(Ps3Kind::Psn)
    } else {
        None
    }
}

/// What `game_folder_executable` reads of a folder's entry (TS: any `{ name, isFile() }`).
pub trait FolderEntry {
    fn name(&self) -> &str;
    fn is_file(&self) -> bool;
}

impl FolderEntry for Dirent {
    fn name(&self) -> &str {
        &self.name
    }
    fn is_file(&self) -> bool {
        Dirent::is_file(self)
    }
}

/// The dumped-game executable `game_folder_executable` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameFolderExecutable {
    /// The file's name as the folder spells it.
    pub name: String,
    pub emulator_id: Option<String>,
    /// A folder holding only this file is still a game.
    pub alone: bool,
}

/// The dumped-game executable among a folder's entries (case-insensitive), when the platform has one. `nested`
/// (default true): the folder lies below the system folder.
pub fn game_folder_executable<E: FolderEntry>(
    platform_key: &str,
    entries: &[E],
    nested: impl Into<Option<bool>>,
) -> Option<GameFolderExecutable> {
    let nested = nested.into().unwrap_or(true);
    let rule = game_folder_executable_rule(platform_key)?;
    if rule.nested && !nested {
        return None;
    }
    let hit = entries
        .iter()
        .find(|e| FolderEntry::is_file(*e) && e.name().to_lowercase() == rule.file)?;
    Some(GameFolderExecutable {
        name: hit.name().to_string(),
        emulator_id: rule.emulator_id.map(str::to_string),
        alone: rule.alone,
    })
}

/// Extension of a file name from its last dot, lower-case; '.' when there is none (ES-DE's extensionless marker).
pub fn extension_of(name: &str) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[dot..].to_lowercase(),
        _ => ".".to_string(),
    }
}

static EXTRACTING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.extracting\.[0-9a-f]{32}$").expect("static regex"));

/// Names the scan never looks at, mirroring ES-DE's FileSystemUtil::isHidden ('.'-prefixed names) plus the
/// housekeeping files above. Underscore-prefixed names are ordinary entries, as in ES-DE (`_Unsorted\Game.sfc` is a
/// game and its gamelist entry must stay importable).
pub fn is_hidden_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    // An unfinished conversion of PlayOut's Xbox helper (`Game.playout-partial.iso`, `Game.playout-partial`).
    // A disc image moved aside while its recompilation is tested (services/held_files) is a dot name too.
    // A PS5 package being unpacked by the PS5 package helper (PS5PKGTool stages it in `Game.extracting.<32 hex>`).
    name.starts_with('.')
        || is_held_dir_name(name)
        || IGNORED_FILES.contains(&lower.as_str())
        || lower.contains(".playout-partial")
        || EXTRACTING.is_match(&lower)
}

/// JS `String.prototype.trim` (WhiteSpace and LineTerminator: Rust's `trim` plus U+FEFF, minus U+0085).
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c == '\u{FEFF}' || (c.is_whitespace() && c != '\u{0085}'))
}

/// Node's `path.resolve(base_dir, line)`.
fn resolve_in(base_dir: &Path, line: &str) -> String {
    resolve(base_dir.join(line)).to_string_lossy().into_owned()
}

/// Files referenced by an .m3u playlist (one path per line, '#' comments), resolved against the playlist's folder.
pub fn parse_m3u(text: &str, base_dir: impl AsRef<Path>) -> Vec<String> {
    let base_dir = base_dir.as_ref();
    text.split('\n')
        .map(|line| js_trim(line.strip_suffix('\r').unwrap_or(line)))
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| resolve_in(base_dir, line))
        .collect()
}

// (?R): a line ends at \r as well as \n, as in JavaScript. U+FEFF is white space there too: a sheet saved with a byte
// order mark may name its data file on the very first line.
static CUE_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?imR)^[\s\x{FEFF}]*FILE[\s\x{FEFF}]+(?:"([^"]+)"|([^\s\x{FEFF}]+))"#)
        .expect("static regex")
});

/// Data files referenced by a .cue sheet (`FILE "name" BINARY` lines), resolved against the sheet's folder.
pub fn parse_cue_files(text: &str, base_dir: impl AsRef<Path>) -> Vec<String> {
    let base_dir = base_dir.as_ref();
    CUE_FILE
        .captures_iter(text)
        .filter_map(|m| m.get(1).or_else(|| m.get(2)))
        .map(|name| resolve_in(base_dir, name.as_str()))
        .collect()
}

fn path_key_of(p: &Path) -> String {
    path_key(&p.to_string_lossy())
}

fn stem_of(name: &str) -> &str {
    match name.rfind('.') {
        Some(dot) if dot > 0 => &name[..dot],
        _ => name,
    }
}

/// Node's `path.relative(from, to)`: both made absolute, the common start dropped (without regard to case on
/// Windows), one '..' for each folder of `from` that is left.
fn relative(from: &Path, to: &Path) -> String {
    let parts = |p: &Path| -> Vec<String> {
        resolve(p)
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect()
    };
    let (a, b) = (parts(from), parts(to));
    let same = |x: &String, y: &String| {
        if cfg!(windows) {
            x.to_lowercase() == y.to_lowercase()
        } else {
            x == y
        }
    };
    let common = a
        .iter()
        .zip(b.iter())
        .take_while(|(x, y)| same(x, y))
        .count();
    if common == 0 {
        // Another drive: there is no relative path, Node answers the target.
        return resolve(to).to_string_lossy().into_owned();
    }
    let mut out: Vec<&str> = vec![".."; a.len() - common];
    out.extend(b[common..].iter().map(String::as_str));
    out.join(MAIN_SEPARATOR_STR)
}

/// Build the ScannedGame for one ROM file or game directory.
pub fn rom_to_scanned_game(
    system: &SystemDefinition,
    roms_root: impl AsRef<Path>,
    candidate: &Candidate,
) -> ScannedGame {
    let external_id = relative(roms_root.as_ref(), &candidate.path).replace('\\', "/");
    let rom_path = candidate.path.to_string_lossy().into_owned();
    // A folder name has no extension to strip ("DRIVECLUB - [EU] [EN] [1.28]" would lose ".28]").
    let cleaned = match &candidate.game_folder {
        Some(folder) => clean_rom_title(
            &folder
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            false,
        ),
        None => clean_rom_title(&candidate.name, !candidate.plain_folder),
    };
    let mut extra: IndexMap<String, Value> = IndexMap::new();
    extra.insert("tags".to_string(), Value::from(cleaned.tags.join(", ")));
    extra.insert(
        "extension".to_string(),
        Value::from(if candidate.plain_folder {
            String::new()
        } else {
            extension_of(&candidate.name)
        }),
    );
    extra.insert("fileSize".to_string(), Value::from(candidate.size));
    if candidate.is_directory {
        extra.insert("directory".to_string(), Value::Bool(true));
    }
    if let Some(folder) = &candidate.game_folder {
        extra.insert(
            "gameFolder".to_string(),
            Value::from(folder.to_string_lossy().into_owned()),
        );
    }
    if let Some(kind) = candidate.ps3_kind {
        extra.insert("ps3Kind".to_string(), Value::from(kind.as_str()));
    }
    ScannedGame {
        source: SourceId::Rom,
        external_id,
        platform_id: system.id.clone(),
        title: cleaned.title,
        install_dir: None,
        exe_path: None,
        rom_path: Some(rom_path.clone()),
        launch: LaunchSpec::Emulator {
            system_id: system.id.clone(),
            rom_path,
            emulator_id: candidate.emulator_id.clone().filter(|id| !id.is_empty()),
        },
        tracking: TrackingSpec::Spawned,
        launch_options: None,
        launch_name: None,
        store_playtime_minutes: None,
        last_played: None,
        local_media: None,
        metadata: None,
        extra: Some(extra),
    }
}

/// A folder's entries the scan looks at (no hidden or housekeeping names), in English order.
fn visible(log: &Logger, dir: &Path, entries: Vec<Dirent>) -> Vec<Dirent> {
    let mut out: Vec<Dirent> = entries
        .into_iter()
        .filter(|e| {
            if !is_hidden_name(&e.name) {
                return true;
            }
            log.debug(format!(
                "skipping {}: hidden or housekeeping name",
                dir.join(&e.name).display()
            ));
            false
        })
        .collect();
    out.sort_by(|a, b| locale_compare_en(&a.name, &b.name));
    out
}

/// What the walk of one system folder knows.
struct SystemWalk<'a> {
    log: &'a Logger,
    extensions: HashSet<String>,
    dir_extensions: Vec<String>,
    platform_key: &'a str,
    arcade_assets: Option<&'a HashSet<String>>,
    max_depth: usize,
}

/// What the walk of one system folder gathers.
#[derive(Default)]
struct WalkFound {
    candidates: Vec<Candidate>,
    excluded: HashSet<String>,
    visited: HashSet<String>,
}

fn walk<'a>(
    ctx: &'a SystemWalk<'a>,
    found: &'a mut WalkFound,
    dir: PathBuf,
    depth: usize,
) -> BoxFuture<'a, ()> {
    Box::pin(async move {
        let log = ctx.log;
        let real = tokio::fs::canonicalize(&dir)
            .await
            .unwrap_or_else(|_| dir.clone());
        let real_key = path_key_of(&real);
        if found.visited.contains(&real_key) {
            log.warn(format!("skipping {}: directory loop", dir.display()));
            return;
        }
        found.visited.insert(real_key);

        let entries = visible(log, &dir, list_dir(&dir).await);
        // A dumped game folder (PS4: it holds eboot.bin) is one game launched through that file; nothing in it is
        // listed.
        let executable = game_folder_executable(ctx.platform_key, &entries, depth > 0);
        if let Some(executable) = &executable {
            // A folder holding nothing but the executable is not a game (shadPS4 needs the rest of the dump): what
            // an older PlayOut left when a host's PS4 game was downloaded as its eboot.bin alone. Left out, the
            // host's game shows its Download again, and that download completes the folder. A warning: the folder
            // is in the library folder and its game is not listed, which the log has to explain.
            if !executable.alone && entries.len() == 1 {
                log.warn(format!(
                    "not listing {}: it holds only {}, not a whole game",
                    dir.display(),
                    executable.name
                ));
                return;
            }
            // A folder a download is still filling (a .part beside its executable) is not a game yet either; the
            // download puts the executable in place last, so this only guards against a part left over (a warning
            // for the same reason).
            if let Some(part) = entries
                .iter()
                .find(|e| e.is_file() && e.name.to_lowercase().ends_with(".part"))
            {
                log.warn(format!(
                    "not listing {}: a download into it is not finished ({} is still there)",
                    dir.display(),
                    part.name
                ));
                return;
            }
            let full = dir.join(&executable.name);
            if let Some(stat) = stat_safe(&full).await.filter(|s| s.is_file()) {
                found.candidates.push(Candidate {
                    path: full,
                    name: executable.name.clone(),
                    is_directory: false,
                    size: stat.len(),
                    game_folder: Some(dir.clone()),
                    emulator_id: executable.emulator_id.clone().filter(|id| !id.is_empty()),
                    ps3_kind: None,
                    plain_folder: false,
                });
                return;
            }
        }
        for e in &entries {
            let full = dir.join(&e.name);
            let is_dir = is_directory_entry(e.is_directory(), e.is_symbolic_link(), &full).await;
            if is_dir {
                let lower = e.name.to_lowercase();
                // ES-DE: a directory named like a game file IS the game ('.' marks extensionless files, never
                // folders).
                let dir_ext = extension_of(&e.name);
                if (dir_ext != "." && ctx.extensions.contains(&dir_ext))
                    || ctx.dir_extensions.iter().any(|ext| lower.ends_with(ext))
                {
                    let ps3_kind = if ctx.platform_key == "ps3" {
                        ps3_folder_kind(&full, false).await
                    } else {
                        None
                    };
                    found.candidates.push(Candidate {
                        path: full,
                        name: e.name.clone(),
                        is_directory: true,
                        size: 0,
                        game_folder: None,
                        emulator_id: None,
                        ps3_kind,
                        plain_folder: false,
                    });
                    continue;
                }
                // A PS3 game folder named without .ps3 (a JB folder as dumped, what Convert unpacks a disc image
                // into) is a game too: RPCS3 boots it the same way.
                let ps3_kind = if ctx.platform_key == "ps3" {
                    ps3_folder_kind(&full, true).await
                } else {
                    None
                };
                if ps3_kind.is_some() {
                    found.candidates.push(Candidate {
                        path: full,
                        name: e.name.clone(),
                        is_directory: true,
                        size: 0,
                        game_folder: None,
                        emulator_id: None,
                        ps3_kind,
                        plain_folder: true,
                    });
                    continue;
                }
                if is_skipped_folder(&lower) {
                    continue;
                }
                if depth >= ctx.max_depth {
                    log.warn(format!(
                        "not descending into {}: deeper than {} levels",
                        full.display(),
                        ctx.max_depth
                    ));
                    continue;
                }
                if is_file(full.join("noload.txt")).await {
                    continue;
                }
                walk(ctx, &mut *found, full, depth + 1).await;
                continue;
            }
            let ext = extension_of(&e.name);
            if !ctx.extensions.contains(&ext) {
                continue;
            }
            let Some(stat) = stat_safe(&full).await.filter(|s| s.is_file()) else {
                continue;
            };
            if ctx
                .arcade_assets
                .is_some_and(|assets| assets.contains(&stem_of(&e.name).to_lowercase()))
            {
                log.debug(format!("skipping MAME BIOS/device set {}", e.name));
                continue;
            }
            if ext == ".m3u" || ext == ".cue" {
                if let Some(text) = read_text_if_exists(&full).await {
                    let referenced = if ext == ".m3u" {
                        parse_m3u(&text, &dir)
                    } else {
                        parse_cue_files(&text, &dir)
                    };
                    for reference in referenced {
                        found.excluded.insert(path_key(&reference));
                    }
                }
            }
            found.candidates.push(Candidate {
                path: full,
                name: e.name.clone(),
                is_directory: false,
                size: stat.len(),
                game_folder: None,
                emulator_id: None,
                ps3_kind: None,
                plain_folder: false,
            });
        }
    })
}

/// Walk `roms_root/<system folder>/**` for every subfolder that matches a system and return one ScannedGame per ROM.
/// A directory whose name ends with one of the system's extensions (other than the extensionless '.' marker) or one
/// of its dirExtensions is a game itself and is not descended into, as ES-DE's populateFolder does (ROM-hack
/// folders like `snes\Hacks\Game.zip\`, `wiiu\Game.wua\`, `psx\Game.m3u\`). .m3u playlists hide the discs they
/// reference, .cue sheets hide their data tracks, folders holding a noload.txt are skipped, and in arcade folders
/// MAME BIOS/device sets (options.arcade_assets) are not games, as in ES-DE. A dumped PS4 or PS5 game folder (one
/// holding eboot.bin, see GAME_FOLDER_EXECUTABLES) is one game titled from the folder and launched through its
/// eboot.bin.
pub async fn scan_rom_root(options: RomScanOptions) -> RomScanResult {
    let log = &options.log;
    let roms_root = resolve(&options.roms_root);
    let max_depth = options.max_depth.unwrap_or(8);
    let mut games: Vec<ScannedGame> = Vec::new();
    let mut unknown_folders: Vec<String> = Vec::new();
    let mut systems_scanned: Vec<String> = Vec::new();
    let report = |found: usize, message: &str| {
        if let Some(progress) = &options.progress {
            progress(found, Some(message));
        }
    };

    if !stat_safe(&roms_root).await.is_some_and(|s| s.is_dir()) {
        log.warn(format!(
            "ROM folder does not exist or is not a directory: {}",
            roms_root.display()
        ));
        return RomScanResult {
            games,
            unknown_folders,
            systems_scanned,
        };
    }

    let top_level = visible(log, &roms_root, list_dir(&roms_root).await);

    for entry in &top_level {
        let folder = roms_root.join(&entry.name);
        if !is_directory_entry(entry.is_directory(), entry.is_symbolic_link(), &folder).await {
            continue;
        }
        if is_skipped_folder(&entry.name) {
            continue;
        }
        let Some(system) = (options.find_system_for_folder)(&entry.name) else {
            unknown_folders.push(entry.name.clone());
            continue;
        };
        if is_file(folder.join("noload.txt")).await {
            log.info(format!("skipping {}: noload.txt present", entry.name));
            continue;
        }
        systems_scanned.push(system.id.clone());
        report(games.len(), &format!("Scanning {}…", system.name));

        let ctx = SystemWalk {
            log,
            extensions: system.extensions.iter().map(|e| e.to_lowercase()).collect(),
            dir_extensions: system
                .dir_extensions
                .as_deref()
                .unwrap_or_default()
                .iter()
                .map(|e| e.to_lowercase())
                .collect(),
            platform_key: &system.platform_key,
            arcade_assets: if ARCADE_PLATFORM_KEYS.contains(&system.platform_key.as_str()) {
                options.arcade_assets.as_deref()
            } else {
                None
            },
            max_depth,
        };
        let mut found = WalkFound::default();
        walk(&ctx, &mut found, folder, 0).await;

        let mut count = 0usize;
        for candidate in &found.candidates {
            if found.excluded.contains(&path_key_of(&candidate.path)) {
                continue;
            }
            games.push(rom_to_scanned_game(&system, &roms_root, candidate));
            count += 1;
        }
        log.info(format!(
            "{}: {} games ({} playlist/cue members hidden)",
            system.id,
            count,
            found.candidates.len() - count
        ));
        report(games.len(), &format!("{}: {} games", system.name, count));
    }

    let mut seen: HashSet<String> = HashSet::new();
    let unique: Vec<ScannedGame> = games
        .into_iter()
        .filter(|g| seen.insert(g.external_id.to_lowercase()))
        .collect();
    if !unknown_folders.is_empty() {
        log.info(format!(
            "folders matching no system: {}",
            unknown_folders.join(", ")
        ));
    }
    RomScanResult {
        games: unique,
        unknown_folders,
        systems_scanned,
    }
}

async fn is_directory_entry(is_directory: bool, is_symbolic_link: bool, full_path: &Path) -> bool {
    if is_directory {
        return true;
    }
    if !is_symbolic_link {
        return false;
    }
    stat_safe(full_path).await.is_some_and(|s| s.is_dir())
}

/// Name of the ROM-root subfolder a ROM lives in (first path segment of its relative path).
pub fn system_folder_of(roms_root: impl AsRef<Path>, rom_path: impl AsRef<Path>) -> String {
    let rel = relative(roms_root.as_ref(), rom_path.as_ref()).replace('\\', "/");
    // `split` always gives a first segment (TS fell back to the ROM's folder name for one that could not be absent).
    rel.split('/').next().unwrap_or_default().to_string()
}
