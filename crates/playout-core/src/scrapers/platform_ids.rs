// Maps PlayOut platform keys (resources/systems/platform-ids.json) to the numeric platform ids of IGDB,
// ScreenScraper and TheGamesDB, and derives the key and search name a scraper should use for a game.
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use indexmap::IndexMap;
use playout_shared::types::{Game, SourceId};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::candidate_match::ConsoleYears;
use crate::logger::{create_logger, Logger};
use crate::util::text::{clean_rom_title, js_trim};

/// The scrapers the data file has platform ids for.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlatformScraper {
    #[serde(rename = "igdb")]
    Igdb,
    #[serde(rename = "screenscraper")]
    Screenscraper,
    #[serde(rename = "thegamesdb")]
    Thegamesdb,
}

impl PlatformScraper {
    pub const fn as_str(&self) -> &'static str {
        match self {
            PlatformScraper::Igdb => "igdb",
            PlatformScraper::Screenscraper => "screenscraper",
            PlatformScraper::Thegamesdb => "thegamesdb",
        }
    }
}

impl std::str::FromStr for PlatformScraper {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "igdb" => Ok(PlatformScraper::Igdb),
            "screenscraper" => Ok(PlatformScraper::Screenscraper),
            "thegamesdb" => Ok(PlatformScraper::Thegamesdb),
            other => Err(anyhow::anyhow!("unknown platform scraper: {other}")),
        }
    }
}

impl std::fmt::Display for PlatformScraper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlatformIdEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub igdb: Option<i64>,
    #[serde(default)]
    pub screenscraper: Option<i64>,
    #[serde(default)]
    pub thegamesdb: Option<i64>,
    /// The years the console had new games, `[first, last]` (last null while it still has): consoles only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub years: Option<ConsoleYears>,
    /// Set on entries that only mirror another key (ES-DE folder names such as 'sfc' -> 'snes').
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
}

pub const PLATFORM_IDS_FILE: &str = "platform-ids.json";
/// Key used for store, manual and other Windows games.
pub const PC_PLATFORM_KEY: &str = "pc";

static LOG: LazyLock<Logger> = LazyLock::new(|| create_logger("scrapers:platform-ids"));

type Table = Arc<IndexMap<String, PlatformIdEntry>>;

#[derive(Default)]
struct State {
    configured_dir: Option<PathBuf>,
    table: Option<Table>,
}

// PORT-NOTE: the module state (`configuredDir`, `table`). Under `cfg(test)` it is per thread: vitest gave every test
// file its own copy of the module, and here every test runs on its own thread, so a test that points the loader at a
// directory of its own does not change what the tests of other modules read.
#[cfg(not(test))]
static STATE: LazyLock<parking_lot::Mutex<State>> =
    LazyLock::new(|| parking_lot::Mutex::new(State::default()));

#[cfg(test)]
thread_local! {
    static STATE: std::cell::RefCell<State> = std::cell::RefCell::new(State::default());
}

#[cfg(not(test))]
fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    f(&mut STATE.lock())
}

#[cfg(test)]
fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|state| f(&mut state.borrow_mut()))
}

/// Where to look for the data file: the configured directory, then the source tree, the built bundle and the cwd.
// PORT-NOTE: TS resolved the source tree and the bundle from the module's own URL (`import.meta.url`); here the
// source tree is the workspace this crate was built in, and the bundle is the folder of the running program.
fn candidate_dirs(configured_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = configured_dir {
        dirs.push(dir.to_path_buf());
    }
    // Not in a release build: its users do not have the source tree, and the path would name the builder's folders.
    #[cfg(any(test, debug_assertions))]
    if let Some(workspace) = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
    {
        dirs.push(workspace.join("resources").join("systems"));
    }
    if let Some(here) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        dirs.push(here.join("resources").join("systems"));
    }
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd.join("resources").join("systems"));
    }
    let mut unique: Vec<PathBuf> = Vec::with_capacity(dirs.len());
    for dir in dirs {
        if !unique.contains(&dir) {
            unique.push(dir);
        }
    }
    unique
}

/// Point the loader at the app's resources/systems directory; clears any table loaded before.
pub fn configure_platform_ids(dir: impl AsRef<Path>) {
    let dir = dir.as_ref().to_path_buf();
    with_state(|state| {
        state.configured_dir = Some(dir);
        state.table = None;
    });
}

fn normalize_key(key: &str) -> String {
    js_trim(key).to_lowercase()
}

/// A whole number of a JSON value (`typeof v === 'number'` for an id or a year).
// PORT-NOTE: a number with a fraction is no platform id and no year; TS kept it as it was, here it counts as absent.
fn whole_number(value: Option<&Value>) -> Option<i64> {
    let number = value?.as_number()?;
    if let Some(i) = number.as_i64() {
        return Some(i);
    }
    let f = number.as_f64()?;
    (f.is_finite() && f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0).then_some(f as i64)
}

fn parse_table(text: &str) -> anyhow::Result<IndexMap<String, PlatformIdEntry>> {
    let raw: Value = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(text))?;
    let Value::Object(raw) = raw else {
        anyhow::bail!("expected an object of platform entries");
    };
    let empty = serde_json::Map::new();
    let mut out: IndexMap<String, PlatformIdEntry> = IndexMap::new();
    for (key, value) in &raw {
        // `!value || typeof value !== 'object'`: objects and arrays pass (an array has none of the fields).
        let v = match value {
            Value::Object(v) => v,
            Value::Array(_) => &empty,
            _ => continue,
        };
        let text_of = |field: &str| v.get(field).and_then(Value::as_str).map(str::to_string);
        let years = v.get("years").and_then(Value::as_array);
        let from = years.and_then(|y| y.first());
        let to = years.and_then(|y| y.get(1));
        let years = whole_number(from).map(|from| ConsoleYears {
            from,
            to: to
                .and_then(Value::as_f64)
                .filter(|to| *to >= from as f64)
                .map(|to| to as i64),
        });
        out.insert(
            normalize_key(key),
            PlatformIdEntry {
                name: text_of("name"),
                igdb: whole_number(v.get("igdb")),
                screenscraper: whole_number(v.get("screenscraper")),
                thegamesdb: whole_number(v.get("thegamesdb")),
                years,
                alias: text_of("alias"),
            },
        );
    }
    Ok(out)
}

fn load() -> Table {
    with_state(|state| {
        if let Some(table) = &state.table {
            return Arc::clone(table);
        }
        let dirs = candidate_dirs(state.configured_dir.as_deref());
        for dir in &dirs {
            let file = dir.join(PLATFORM_IDS_FILE);
            if !file.exists() {
                continue;
            }
            // Lossy, as Node's 'utf8': a bad byte in a name does not lose the whole table.
            let parsed = std::fs::read(&file)
                .map_err(anyhow::Error::from)
                .and_then(|bytes| parse_table(&String::from_utf8_lossy(&bytes)));
            match parsed {
                Ok(table) => {
                    LOG.debug(format!(
                        "loaded {} platform entries from {}",
                        table.len(),
                        file.display()
                    ));
                    let table = Arc::new(table);
                    state.table = Some(Arc::clone(&table));
                    return table;
                }
                Err(err) => LOG.error(format!("cannot read {}: {err}", file.display())),
            }
        }
        LOG.error(format!(
            "{PLATFORM_IDS_FILE} not found; looked in {}",
            dirs.iter()
                .map(|dir| dir.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        let table: Table = Arc::new(IndexMap::new());
        state.table = Some(Arc::clone(&table));
        table
    })
}

/// The scraper's numeric id for a platform key ('snes', 'pc', ...), or `None` when unknown or not mapped.
pub fn platform_id_for(scraper: PlatformScraper, platform_key: &str) -> Option<i64> {
    let table = load();
    let entry = table.get(&normalize_key(platform_key))?;
    let id = match scraper {
        PlatformScraper::Igdb => entry.igdb,
        PlatformScraper::Screenscraper => entry.screenscraper,
        PlatformScraper::Thegamesdb => entry.thegamesdb,
    };
    id.filter(|id| *id > 0)
}

/// Display name of a platform key from the data file, when known.
pub fn platform_name_for(platform_key: &str) -> Option<String> {
    load().get(&normalize_key(platform_key))?.name.clone()
}

/// The years the console of a platform key had new games (`None` for a computer, an arcade board, an engine, or a
/// console the data file gives none for): which of several same-titled games a ROM in that console's folder can be.
pub fn platform_years_for(platform_key: &str) -> Option<ConsoleYears> {
    load().get(&normalize_key(platform_key))?.years
}

/// Every key in the data file (aliases included).
pub fn known_platform_keys() -> Vec<String> {
    load().keys().cloned().collect()
}

/// The platform key a scraper should look up for a game: `extra.platformKey` when the ROM scanner recorded one,
/// the system id for ROMs (system ids follow ES-DE folder names, which the data file also lists), 'pc' otherwise.
pub fn platform_key_for_game(game: &Game) -> String {
    let explicit = game
        .extra
        .as_ref()
        .and_then(|extra| extra.get("platformKey"))
        .and_then(Value::as_str);
    if let Some(explicit) = explicit {
        if !js_trim(explicit).is_empty() {
            return normalize_key(explicit);
        }
    }
    if game.source != SourceId::Rom {
        return PC_PLATFORM_KEY.to_string();
    }
    let key = normalize_key(&game.platform_id);
    if key.is_empty() {
        PC_PLATFORM_KEY.to_string()
    } else {
        key
    }
}

static TRADEMARKS: LazyLock<Regex> = LazyLock::new(|| Regex::new("[™®©]").expect("valid regex"));
// The JS `\s` counts the BOM as white space, the crate's does not.
static SPACES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\s\x{FEFF}]+").expect("valid regex"));

/// The name to search for: an explicit query, else the user's title override or the game title with ROM tags
/// such as "(USA)" / "[!]" and trademark symbols removed.
pub fn search_name_for(game: &Game, query: Option<&str>) -> String {
    let explicit = query.map(js_trim).unwrap_or("");
    if !explicit.is_empty() {
        return explicit.to_string();
    }
    let base = game
        .user
        .title_override
        .as_deref()
        .map(js_trim)
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| js_trim(&game.title));
    let cleaned = clean_rom_title(base, false).title;
    let cleaned = TRADEMARKS.replace_all(&cleaned, "");
    let cleaned = SPACES.replace_all(&cleaned, " ");
    let cleaned = js_trim(&cleaned);
    if cleaned.is_empty() {
        base.to_string()
    } else {
        cleaned.to_string()
    }
}
