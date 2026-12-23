//! What a valid settings.json and a valid settings patch are (port of `src/main/store/settings-schema.ts`).
//!
//! PORT-NOTE: the TypeScript file is written with zod. There is no zod here: [`Schema`] is a small validator over
//! `serde_json::Value` with the pieces of zod the file uses (strict objects, records, arrays, enums, literals,
//! unions, `nullable` / `optional` / `default`, `transform`, `refine`, `preprocess`, `pipe`), each with zod's
//! leniency and strictness. A schema's `parse` gives the value as zod would output it (defaults filled, transforms
//! applied, object keys in the schema's order); the typed readers (`parse_settings_patch`, `normalize_settings`,
//! `parse_library_tab_def`) then read that output with serde.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use indexmap::IndexMap;
use playout_shared::cover_scale::nearest_cover_scale;
use playout_shared::custom_filters::{
    clean_filter_name, custom_filter_icon, kept_game_keys, normalize_custom_filters,
    MAX_CUSTOM_FILTERS, MAX_CUSTOM_FILTER_GAMES, MAX_CUSTOM_FILTER_GAME_ID,
    MAX_CUSTOM_FILTER_GAME_KEY, MAX_CUSTOM_FILTER_NAME,
};
use playout_shared::defaults::{default_settings, SETTINGS_VERSION};
use playout_shared::overlay::{DYNAMIC_FPS, PAD_BUTTONS, POWER_CHOICES};
use playout_shared::types::{
    CredentialService, LibrarySortId, LibraryTabDef, ScraperId, Settings, SettingsPatch, SourceId,
    StoreSourceId, HOME_ROW_MODES,
};
use regex::Regex;
use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};
use tracing::error;

pub const SOURCE_IDS: [SourceId; 9] = [
    SourceId::Steam,
    SourceId::Epic,
    SourceId::Gog,
    SourceId::Ea,
    SourceId::Battlenet,
    SourceId::Ubisoft,
    SourceId::Xbox,
    SourceId::Manual,
    SourceId::Rom,
];

/// The store sources, for the checks of the account and install IPC payloads.
pub const STORE_SOURCE_IDS: [StoreSourceId; 7] = [
    StoreSourceId::Steam,
    StoreSourceId::Epic,
    StoreSourceId::Gog,
    StoreSourceId::Ea,
    StoreSourceId::Battlenet,
    StoreSourceId::Ubisoft,
    StoreSourceId::Xbox,
];

pub const SCRAPER_IDS: [ScraperId; 7] = [
    ScraperId::Steamgriddb,
    ScraperId::Igdb,
    ScraperId::Screenscraper,
    ScraperId::Thegamesdb,
    ScraperId::Steam,
    ScraperId::Hltb,
    ScraperId::Gog,
];

// ---------------------------------------------------------------------------
// The validator (zod's part)
// ---------------------------------------------------------------------------

/// Why a value did not pass a schema: where in the value, and what was wrong there.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{}", describe(.path, .message))]
pub struct SchemaError {
    /// The keys and indexes leading to the value that failed, outermost first.
    pub path: Vec<String>,
    pub message: String,
}

fn describe(path: &[String], message: &str) -> String {
    if path.is_empty() {
        message.to_string()
    } else {
        format!("{}: {message}", path.join("."))
    }
}

impl SchemaError {
    fn new(message: impl Into<String>) -> Self {
        SchemaError {
            path: Vec::new(),
            message: message.into(),
        }
    }

    /// The same error, one level further out.
    fn at(mut self, key: impl Into<String>) -> Self {
        self.path.insert(0, key.into());
        self
    }
}

/// `schema.safeParse(value)`: whether the value passed, and its parsed form or the reason it did not.
#[derive(Debug, Clone, PartialEq)]
pub struct SafeParse {
    pub success: bool,
    pub data: Option<Value>,
    pub error: Option<SchemaError>,
}

/// The parsed value, or None for a value that did not pass (or was left out by the schema: `undefined`).
type Parsed = Result<Option<Value>, SchemaError>;
type Check = dyn Fn(Option<&Value>) -> Parsed + Send + Sync;

/// A zod schema: checks a JSON value (`None` in is JS `undefined`: a key that is not there) and gives its parsed
/// form.
#[derive(Clone)]
pub struct Schema(Arc<Check>);

impl std::fmt::Debug for Schema {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Schema")
    }
}

impl Schema {
    fn new(check: impl Fn(Option<&Value>) -> Parsed + Send + Sync + 'static) -> Self {
        Schema(Arc::new(check))
    }

    fn run(&self, value: Option<&Value>) -> Parsed {
        (self.0)(value)
    }

    /// `schema.parse(value)`: the parsed value, or why it is not valid.
    pub fn parse(&self, value: &Value) -> Result<Value, SchemaError> {
        Ok(self.run(Some(value))?.unwrap_or(Value::Null))
    }

    /// `schema.safeParse(value)`.
    pub fn safe_parse(&self, value: &Value) -> SafeParse {
        match self.parse(value) {
            Ok(data) => SafeParse {
                success: true,
                data: Some(data),
                error: None,
            },
            Err(error) => SafeParse {
                success: false,
                data: None,
                error: Some(error),
            },
        }
    }

    /// `schema.safeParse(value).success`.
    pub fn is_valid(&self, value: &Value) -> bool {
        self.parse(value).is_ok()
    }

    /// `.nullable()`
    fn nullable(self) -> Schema {
        Schema::new(move |value| match value {
            Some(Value::Null) => Ok(Some(Value::Null)),
            other => self.run(other),
        })
    }

    /// `.optional()`
    fn optional(self) -> Schema {
        Schema::new(move |value| match value {
            None => Ok(None),
            other => self.run(other),
        })
    }

    /// `.default(value)`
    fn default(self, default: Value) -> Schema {
        Schema::new(move |value| match value {
            None => Ok(Some(default.clone())),
            other => self.run(other),
        })
    }

    /// `.transform(f)`
    fn transform(self, f: impl Fn(Value) -> Value + Send + Sync + 'static) -> Schema {
        Schema::new(move |value| Ok(self.run(value)?.map(&f)))
    }

    /// `.refine(check, message)`
    fn refine(
        self,
        check: impl Fn(&Value) -> bool + Send + Sync + 'static,
        message: &'static str,
    ) -> Schema {
        Schema::new(move |value| match self.run(value)? {
            Some(parsed) if !check(&parsed) => Err(SchemaError::new(message)),
            parsed => Ok(parsed),
        })
    }

    /// `.pipe(next)`
    fn pipe(self, next: Schema) -> Schema {
        Schema::new(move |value| next.run(self.run(value)?.as_ref()))
    }
}

/// JS `string.length`: UTF-16 code units.
fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// A JS number as JSON: a whole number without a fraction.
fn num_value(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() <= MAX_SAFE_INTEGER {
        Value::from(n as i64)
    } else {
        Value::from(n)
    }
}

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// `z.string().min(min).max(max)`
fn string(min: usize, max: Option<usize>) -> Schema {
    Schema::new(move |value| {
        let Some(Value::String(text)) = value else {
            return Err(SchemaError::new("expected a string"));
        };
        let len = utf16_len(text);
        if len < min {
            return Err(SchemaError::new(format!(
                "too short: at least {min} characters"
            )));
        }
        if max.is_some_and(|max| len > max) {
            return Err(SchemaError::new(format!(
                "too long: at most {} characters",
                max.unwrap_or_default()
            )));
        }
        Ok(Some(Value::String(text.clone())))
    })
}

/// `z.string().regex(pattern)`
fn string_matching(pattern: &'static str) -> Schema {
    let regex = Regex::new(pattern).expect("valid regex");
    Schema::new(move |value| match value {
        Some(Value::String(text)) if regex.is_match(text) => Ok(Some(Value::String(text.clone()))),
        Some(Value::String(_)) => Err(SchemaError::new("does not match the pattern")),
        _ => Err(SchemaError::new("expected a string")),
    })
}

/// `z.boolean()`
fn boolean() -> Schema {
    Schema::new(|value| match value {
        Some(Value::Bool(flag)) => Ok(Some(Value::Bool(*flag))),
        _ => Err(SchemaError::new("expected a boolean")),
    })
}

/// `z.number()` (`.int()` when `int`), within `min` and `max` when given. A whole number comes out without a
/// fraction (`12.0` in a file is the integer 12, as it is one number in JS).
fn number(int: bool, min: Option<f64>, max: Option<f64>) -> Schema {
    Schema::new(move |value| {
        let Some(n) = value.and_then(Value::as_f64).filter(|n| n.is_finite()) else {
            return Err(SchemaError::new("expected a number"));
        };
        if int && (n.fract() != 0.0 || n.abs() > MAX_SAFE_INTEGER) {
            return Err(SchemaError::new("expected a whole number"));
        }
        if min.is_some_and(|min| n < min) {
            return Err(SchemaError::new("too small"));
        }
        if max.is_some_and(|max| n > max) {
            return Err(SchemaError::new("too big"));
        }
        Ok(Some(num_value(n)))
    })
}

/// `z.number().int().min(min).max(max)`
fn int(min: i64, max: i64) -> Schema {
    number(true, Some(min as f64), Some(max as f64))
}

/// `z.enum(values)`
fn one_of(values: Vec<&'static str>) -> Schema {
    Schema::new(move |value| match value {
        Some(Value::String(text)) if values.contains(&text.as_str()) => {
            Ok(Some(Value::String(text.clone())))
        }
        _ => Err(SchemaError::new(format!(
            "expected one of {}",
            values.join(", ")
        ))),
    })
}

/// `z.literal('text')`
fn literal_str(literal: &'static str) -> Schema {
    one_of(vec![literal])
}

/// `z.union([z.literal(a), z.literal(b), ...])` of whole numbers.
fn one_of_numbers(values: &'static [i64]) -> Schema {
    Schema::new(move |value| {
        let n = value.and_then(Value::as_f64);
        match values.iter().find(|allowed| n == Some(**allowed as f64)) {
            Some(allowed) => Ok(Some(Value::from(*allowed))),
            None => Err(SchemaError::new("not one of the allowed numbers")),
        }
    })
}

/// `z.array(item).min(min).max(max)`
fn array(item: Schema, min: usize, max: Option<usize>) -> Schema {
    Schema::new(move |value| {
        let Some(Value::Array(items)) = value else {
            return Err(SchemaError::new("expected a list"));
        };
        if items.len() < min {
            return Err(SchemaError::new("too few items"));
        }
        if max.is_some_and(|max| items.len() > max) {
            return Err(SchemaError::new("too many items"));
        }
        let mut out = Vec::with_capacity(items.len());
        for (index, entry) in items.iter().enumerate() {
            match item.run(Some(entry)) {
                Ok(parsed) => out.push(parsed.unwrap_or(Value::Null)),
                Err(err) => return Err(err.at(index.to_string())),
            }
        }
        Ok(Some(Value::Array(out)))
    })
}

/// Whether the values of a list are each there once (`new Set(list).size === list.length`).
fn all_distinct(list: &Value) -> bool {
    let Some(items) = list.as_array() else {
        return true;
    };
    let mut seen = HashSet::new();
    items.iter().all(|item| seen.insert(item.to_string()))
}

/// `z.record(key, value)`
fn record(key: Schema, value: Schema) -> Schema {
    Schema::new(move |input| {
        let Some(Value::Object(entries)) = input else {
            return Err(SchemaError::new("expected an object"));
        };
        let mut out = Map::new();
        for (name, entry) in entries {
            if let Err(err) = key.run(Some(&Value::String(name.clone()))) {
                return Err(SchemaError::new(format!("invalid key: {}", err.message)).at(name));
            }
            match value.run(Some(entry)) {
                Ok(parsed) => {
                    out.insert(name.clone(), parsed.unwrap_or(Value::Null));
                }
                Err(err) => return Err(err.at(name)),
            }
        }
        Ok(Some(Value::Object(out)))
    })
}

/// `z.record(z.enum(keys), value)` (every key must be there) or, when `partial`, `z.partialRecord(...)` (any of
/// them). A key that is not one of `keys` fails either way.
fn enum_record(keys: Vec<&'static str>, value: Schema, partial: bool) -> Schema {
    Schema::new(move |input| {
        let Some(Value::Object(entries)) = input else {
            return Err(SchemaError::new("expected an object"));
        };
        if let Some(unknown) = entries.keys().find(|name| !keys.contains(&name.as_str())) {
            return Err(SchemaError::new("invalid key").at(unknown));
        }
        let mut out = Map::new();
        for key in &keys {
            match entries.get(*key) {
                None if partial => {}
                entry => match value.run(entry) {
                    Ok(Some(parsed)) => {
                        out.insert((*key).to_string(), parsed);
                    }
                    Ok(None) => {}
                    Err(err) => return Err(err.at(*key)),
                },
            }
        }
        Ok(Some(Value::Object(out)))
    })
}

/// The fields of an object schema, in the order zod was given them (the order of the parsed value's keys).
type Fields = Vec<(&'static str, Schema)>;

fn object_of(fields: Fields, partial: bool) -> Schema {
    Schema::new(move |input| {
        let Some(Value::Object(entries)) = input else {
            return Err(SchemaError::new("expected an object"));
        };
        let mut out = Map::new();
        for (name, schema) in &fields {
            let entry = entries.get(*name);
            if partial && entry.is_none() {
                continue;
            }
            match schema.run(entry) {
                Ok(Some(parsed)) => {
                    out.insert((*name).to_string(), parsed);
                }
                Ok(None) => {}
                Err(err) => return Err(err.at(*name)),
            }
        }
        if let Some(unknown) = entries
            .keys()
            .find(|key| !fields.iter().any(|(name, _)| name == key))
        {
            return Err(SchemaError::new(format!("unrecognized key \"{unknown}\"")));
        }
        Ok(Some(Value::Object(out)))
    })
}

/// `z.object(fields).strict()`
fn object(fields: Fields) -> Schema {
    object_of(fields, false)
}

/// `z.object(fields).strict().partial()`
fn partial_object(fields: Fields) -> Schema {
    object_of(fields, true)
}

/// `z.preprocess(f, schema)`
fn preprocess(f: impl Fn(&Value) -> Value + Send + Sync + 'static, schema: Schema) -> Schema {
    Schema::new(move |value| match value {
        Some(value) => schema.run(Some(&f(value))),
        None => schema.run(None),
    })
}

fn names<T: Copy>(values: &[T], as_str: impl Fn(&T) -> &'static str) -> Vec<&'static str> {
    values.iter().map(as_str).collect()
}

fn source_names() -> Vec<&'static str> {
    names(&SOURCE_IDS, SourceId::as_str)
}

// ---------------------------------------------------------------------------
// The fields
// ---------------------------------------------------------------------------

fn path() -> Schema {
    string(0, Some(4096))
}
fn secret() -> Schema {
    string(0, Some(500))
}
fn short_id() -> Schema {
    string(1, Some(100))
}
/// `z.object({ enabled: z.boolean() }).strict()`
fn enabled() -> Schema {
    object(vec![("enabled", boolean())])
}

/// One of the user's own filters (shared custom_filters): its name trimmed (1-40 characters), an icon this version
/// does not know becomes the default one, its game ids each once.
fn custom_filter() -> Schema {
    object(vec![
        ("id", short_id()),
        (
            "name",
            string(0, Some(500))
                .transform(|name| Value::String(clean_filter_name(name.as_str().unwrap_or(""))))
                .pipe(string(1, Some(MAX_CUSTOM_FILTER_NAME))),
        ),
        (
            "icon",
            string(0, Some(100)).transform(|icon| {
                Value::String(
                    custom_filter_icon(icon.as_str().unwrap_or(""))
                        .as_str()
                        .to_string(),
                )
            }),
        ),
        // Repeats removed before the limit is checked, as the loader (normalize_custom_filters) does.
        (
            "gameIds",
            preprocess(
                |ids| match ids {
                    Value::Array(items) => {
                        // `[...new Set(ids)]`: primitives once each; objects and lists are never the same value.
                        let mut seen = HashSet::new();
                        Value::Array(
                            items
                                .iter()
                                .filter(|item| {
                                    item.is_object()
                                        || item.is_array()
                                        || seen.insert(item.to_string())
                                })
                                .cloned()
                                .collect(),
                        )
                    }
                    other => other.clone(),
                },
                array(
                    string(1, Some(MAX_CUSTOM_FILTER_GAME_ID)),
                    0,
                    Some(MAX_CUSTOM_FILTER_GAMES),
                ),
            ),
        ),
        (
            "gameKeys",
            record(
                string(1, Some(MAX_CUSTOM_FILTER_GAME_ID)),
                string(1, Some(MAX_CUSTOM_FILTER_GAME_KEY)),
            )
            .refine(
                |keys| {
                    keys.as_object()
                        .is_none_or(|keys| keys.len() <= MAX_CUSTOM_FILTER_GAMES)
                },
                "too many game keys",
            )
            .optional(),
        ),
    ])
    // Keys only for the filter's own games (as the loader keeps them).
    .transform(|filter| {
        let mut filter = match filter {
            Value::Object(filter) => filter,
            other => return other,
        };
        let Some(all) = filter.shift_remove("gameKeys") else {
            return Value::Object(filter);
        };
        let game_ids: Vec<String> = filter
            .get("gameIds")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| id.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(game_keys) = kept_game_keys(&all, &game_ids) {
            filter.insert(
                "gameKeys".to_string(),
                Value::Object(
                    game_keys
                        .into_iter()
                        .map(|(id, key)| (id, Value::String(key)))
                        .collect(),
                ),
            );
        }
        Value::Object(filter)
    })
}

/// The user's filters: at most MAX_CUSTOM_FILTERS, ids and names (case-insensitive) each once.
fn custom_filters() -> Schema {
    let distinct = |field: &'static str, fold: bool| {
        move |list: &Value| {
            let Some(filters) = list.as_array() else {
                return true;
            };
            let mut seen = HashSet::new();
            filters.iter().all(|filter| {
                let text = filter.get(field).and_then(Value::as_str).unwrap_or("");
                seen.insert(if fold {
                    text.to_lowercase()
                } else {
                    text.to_string()
                })
            })
        }
    };
    array(custom_filter(), 0, Some(MAX_CUSTOM_FILTERS))
        .refine(distinct("id", false), "repeated filter id")
        .refine(distinct("name", true), "repeated filter name")
}

// One schema per Settings field. The strict patch schema (updateSettings) and the lenient loader (settings.json)
// are both derived from these so the two can never disagree about what a valid value is.
fn library() -> Fields {
    vec![
        ("romsRoot", path().nullable()),
        ("showUninstalled", boolean()),
        ("showHidden", boolean()),
        ("showDuplicates", boolean()),
        ("sources", enum_record(source_names(), enabled(), false)),
        ("esdeHome", path().nullable()),
        ("emulationDir", path().nullable()),
        ("trimGames", boolean()),
        ("autoCompressGames", boolean()),
        ("copyPcSaves", boolean()),
        ("offlineMode", boolean()),
        ("customFilters", custom_filters()),
    ]
}

fn emulators() -> Fields {
    vec![
        ("overrides", record(short_id(), path())),
        ("coresDir", path().nullable()),
        ("preferred", record(short_id(), short_id())),
        ("ps3AutoUpdate", boolean()),
    ]
}

fn scrapers() -> Fields {
    vec![
        ("steamgriddb", object(vec![("apiKey", secret())])),
        (
            "igdb",
            object(vec![
                ("clientId", secret()),
                ("clientSecret", secret()),
                ("changedAt", string(0, Some(40)).optional()),
            ]),
        ),
        (
            "screenscraper",
            object(vec![
                ("devId", secret()),
                ("devPassword", secret()),
                ("user", secret()),
                ("password", secret()),
            ]),
        ),
        ("thegamesdb", object(vec![("apiKey", secret())])),
        (
            "steam",
            object(vec![
                ("apiKey", secret()),
                ("steamId64", string(0, Some(32))),
            ]),
        ),
        (
            "retroachievements",
            object(vec![
                ("username", string(0, Some(100))),
                ("apiKey", secret()),
            ]),
        ),
        ("hltb", enabled()),
        ("steamTags", enabled()),
        (
            "gameDatabase",
            object(vec![("enabled", boolean()), ("contribute", boolean())]),
        ),
        ("autoScrape", boolean()),
        ("region", one_of(vec!["us", "eu", "jp", "wor"])),
        ("language", literal_str("en")),
        (
            "artPriority",
            array(
                one_of(names(&SCRAPER_IDS, ScraperId::as_str)),
                0,
                Some(SCRAPER_IDS.len()),
            ),
        ),
        ("localArt", boolean()),
    ]
}

pub const CREDENTIAL_SERVICES: [CredentialService; 6] = [
    CredentialService::Steamgriddb,
    CredentialService::Igdb,
    CredentialService::Screenscraper,
    CredentialService::Thegamesdb,
    CredentialService::Steam,
    CredentialService::Retroachievements,
];

/// The credential objects Settings › Metadata (and › Emulators, for RetroAchievements) can test before (or while)
/// they are saved (testCredentials).
pub static CREDENTIAL_SCHEMAS: LazyLock<IndexMap<CredentialService, Schema>> =
    LazyLock::new(|| {
        let fields = scrapers();
        CREDENTIAL_SERVICES
            .iter()
            .filter_map(|service| {
                fields
                    .iter()
                    .find(|(name, _)| *name == service.as_str())
                    .map(|(_, schema)| (*service, schema.clone()))
            })
            .collect()
    });

/// Most Library tabs kept (the strip scrolls); and choices per filter list.
pub const MAX_LIBRARY_TABS: usize = 40;

fn choice() -> Schema {
    string(1, Some(200))
}
fn choices() -> Schema {
    array(choice(), 0, Some(100))
}
/// Filters > Platform: up to every system (a migrated Other tab holds every system folded into it).
fn platform_choices() -> Schema {
    array(choice(), 0, Some(400))
}

pub const LIBRARY_SORT_IDS: [LibrarySortId; 10] = [
    LibrarySortId::TitleAsc,
    LibrarySortId::Recent,
    LibrarySortId::MostPlayed,
    LibrarySortId::Players,
    LibrarySortId::Reviews,
    LibrarySortId::Added,
    LibrarySortId::Release,
    LibrarySortId::Size,
    LibrarySortId::Difficulty,
    LibrarySortId::Hltb,
];

fn is_empty_list(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Array(items)) if items.is_empty())
}

/// JS `String.prototype.trim`.
fn js_trim(value: &str) -> &str {
    value.trim_matches(|c: char| {
        matches!(
            c,
            '\u{0009}'..='\u{000D}'
                | '\u{0020}'
                | '\u{00A0}'
                | '\u{1680}'
                | '\u{2000}'..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
        )
    })
}

/// The lists `migrate_creator_filters` leaves out while they are empty.
const LEFT_OUT_WHEN_EMPTY: [&str; 5] = [
    "developers",
    "publishers",
    "difficulty",
    "reviews",
    "custom",
];

/// A tab saved from 0.1.130 to 0.9.41 had one `developer` / `publisher` name (a game page's button); it is the
/// first name of the `developers` / `publishers` list now, so a tab filtered by a developer keeps its filter. An
/// empty or non-string old value is dropped.
fn migrate_creator_filters(raw: Value) -> Value {
    let mut rest = match raw {
        Value::Object(rest) => rest,
        other => return other,
    };
    // An empty list is left out, as the renderer saves it: a tab without a developer / publisher (or Difficulty /
    // Reviews) filter stays what an older PlayOut (a paired PC syncing tabs, whose schema is strict) accepts.
    if !rest.contains_key("developer")
        && !rest.contains_key("publisher")
        && !LEFT_OUT_WHEN_EMPTY
            .iter()
            .any(|key| is_empty_list(rest.get(*key)))
    {
        return Value::Object(rest);
    }
    let developer = rest.shift_remove("developer");
    let publisher = rest.shift_remove("publisher");
    for key in LEFT_OUT_WHEN_EMPTY {
        if is_empty_list(rest.get(key)) {
            rest.shift_remove(key);
        }
    }
    let merged = |one: Option<Value>, list: Option<&Value>| -> Option<Value> {
        let name = match &one {
            Some(Value::String(name)) => js_trim(name),
            _ => "",
        };
        if name.is_empty() {
            return list.cloned();
        }
        let Some(list) = list else {
            return Some(json!([name]));
        };
        let Value::Array(items) = list else {
            return Some(list.clone());
        };
        let folded = name.to_lowercase();
        if items.iter().any(|item| {
            item.as_str()
                .is_some_and(|item| js_trim(item).to_lowercase() == folded)
        }) {
            return Some(list.clone());
        }
        let mut with_name = vec![Value::String(name.to_string())];
        with_name.extend(items.iter().cloned());
        Some(Value::Array(with_name))
    };
    let developers = merged(developer, rest.get("developers"));
    let publishers = merged(publisher, rest.get("publishers"));
    if let Some(developers) = developers {
        rest.insert("developers".to_string(), developers);
    }
    if let Some(publishers) = publishers {
        rest.insert("publishers".to_string(), publishers);
    }
    Value::Object(rest)
}

/// The Nucleus Co-Op filter (`coop`, 0.1.42 to 0.9.135) was removed with Nucleus Co-op; PeerParty split-screen took
/// its place. The filters are strict, so a saved tab that still carries it would fail and be lost: the key is
/// dropped first, and a tab that had it on gets Local Multiplayer's Split-screen choice (`players`
/// 'split-screen') instead.
const SPLIT_SCREEN_CHOICE: &str = "split-screen";

fn migrate_nucleus_coop_filter(raw: Value) -> Value {
    let mut rest = match raw {
        Value::Object(rest) => rest,
        other => return other,
    };
    let Some(coop) = rest.shift_remove("coop") else {
        return Value::Object(rest);
    };
    if coop != Value::Bool(true) {
        return Value::Object(rest);
    }
    let mut players = match rest.get("players") {
        Some(Value::Array(players)) => players.clone(),
        _ => Vec::new(),
    };
    if !players
        .iter()
        .any(|choice| choice.as_str() == Some(SPLIT_SCREEN_CHOICE))
    {
        players.push(Value::String(SPLIT_SCREEN_CHOICE.to_string()));
    }
    rest.insert("players".to_string(), Value::Array(players));
    Value::Object(rest)
}

fn library_tab_filters() -> Schema {
    preprocess(
        |raw| migrate_creator_filters(migrate_nucleus_coop_filter(raw.clone())),
        object(vec![
            ("platforms", platform_choices()),
            ("stores", choices()),
            ("genres", choices()),
            ("eras", choices()),
            ("tags", choices()),
            ("sizes", choices()),
            ("hltb", choices()),
            // Filters > Difficulty (shared difficulty ids). Tabs saved before it have none; absent = none (an
            // empty list is left out above, like the developers below, so it never reaches an older PlayOut).
            ("difficulty", choices().optional()),
            // Filters > Reviews (the UI's review band ids). Optional and left out while empty, like Difficulty.
            ("reviews", choices().optional()),
            // Added in 0.1.135: tabs saved before it have none.
            ("controls", choices().default(json!([]))),
            // Added in 0.1.136: tabs saved before it have none.
            ("players", choices().default(json!([]))),
            // Added in 0.1.137: tabs saved before it have none.
            ("online", choices().default(json!([]))),
            ("hidden", boolean()),
            ("favorites", boolean()),
            // Added in 0.1.122: tabs saved before it read as off.
            ("recomp", boolean().default(json!(false))),
            // Added in 0.9.42: a game page's developer / publisher buttons add to these lists (before: one name
            // each, `developer` / `publisher`, migrated above). Tabs saved before either have none; absent = none
            // (an empty list is left out above, so it never reaches an older PlayOut).
            ("developers", choices().optional()),
            ("publishers", choices().optional()),
            // Filters > Custom (settings.library.customFilters ids). Optional and left out while empty, like
            // Difficulty.
            ("custom", choices().optional()),
        ]),
    )
}

/// A tab saved on the removed Playable First sort ('playable': installed games first, then by last played) becomes
/// Recently played with the playable-first button on, which is the same order. A reversed one (not-installed games
/// first) has no match (the button always puts the playable games first), so it loads unreversed: the default
/// order.
fn migrate_playable_sort(raw: &Value) -> Value {
    let mut tab = raw.clone();
    if let Value::Object(fields) = &mut tab {
        if fields.get("sort").and_then(Value::as_str) == Some("playable") {
            fields.insert("sort".to_string(), json!("recent"));
            fields.insert("sortReversed".to_string(), json!(false));
            fields.insert("playableFirst".to_string(), json!(true));
        }
    }
    tab
}

fn library_tab_def() -> Schema {
    preprocess(
        migrate_playable_sort,
        object(vec![
            ("id", short_id()),
            ("filters", library_tab_filters()),
            (
                "sort",
                one_of(names(&LIBRARY_SORT_IDS, LibrarySortId::as_str)),
            ),
            ("sortReversed", boolean()),
            // Added after 0.1.151 (the playable-first button): tabs saved before it have it on.
            ("playableFirst", boolean().default(json!(true))),
            ("query", string(0, Some(200)).optional()),
        ]),
    )
}

/// `libraryTabDefSchema`: one Library tab (types LibraryTabDef), old shapes migrated.
pub static LIBRARY_TAB_DEF_SCHEMA: LazyLock<Schema> = LazyLock::new(library_tab_def);

/// `libraryTabDefSchema`, as a function (the same schema as [`LIBRARY_TAB_DEF_SCHEMA`]).
pub fn library_tab_def_schema() -> &'static Schema {
    &LIBRARY_TAB_DEF_SCHEMA
}

/// A value as a Library tab, when it is a valid one (port helper: `libraryTabDefSchema.safeParse(value)` read into
/// the type).
pub fn parse_library_tab_def(value: &Value) -> Option<LibraryTabDef> {
    let parsed = LIBRARY_TAB_DEF_SCHEMA.parse(value).ok()?;
    serde_json::from_value(parsed).ok()
}

/// A tab's scroll (types LibraryScrollPosition): a game of the tab, and px past its row's top.
fn library_scroll_position() -> Schema {
    object(vec![
        ("gameId", string(1, Some(300))),
        ("offset", number(false, Some(0.0), Some(10_000.0))),
    ])
}

fn ui() -> Fields {
    vec![
        ("startFullscreen", boolean()),
        ("clock24h", boolean()),
        ("recentCount", int(4, 40)),
        (
            "homeRow",
            one_of(names(HOME_ROW_MODES, |mode| mode.as_str())),
        ),
        ("animations", boolean()),
        ("minimizeWhilePlaying", boolean()),
        (
            "libraryTabs",
            array(library_tab_def(), 0, Some(MAX_LIBRARY_TABS)).nullable(),
        ),
        ("libraryTab", string(0, Some(100))),
        ("libraryPositions", record(short_id(), string(1, Some(300)))),
        (
            "libraryScroll",
            record(short_id(), library_scroll_position()),
        ),
        // Snapped to the nearest step (out of range = the nearest end); not a number = the default on load.
        (
            "libraryCoverScale",
            number(false, None, None).transform(|scale| {
                num_value(nearest_cover_scale(scale.as_f64().unwrap_or(f64::NAN)))
            }),
        ),
        // Missing (a settings.json written before 0.9.98) or malformed: the default, on.
        ("libraryTabIcons", boolean()),
    ]
}

fn pad_buttons(min: usize) -> Schema {
    array(
        one_of(names(&PAD_BUTTONS, |button| button.as_str())),
        min,
        Some(4),
    )
    .refine(all_distinct, "repeated button")
}

fn input() -> Fields {
    vec![
        ("deadzone", number(false, Some(0.0), Some(0.9))),
        ("vibration", boolean()),
        ("swapAB", boolean()),
        ("repeatDelayMs", int(0, 5000)),
        ("repeatRateMs", int(0, 5000)),
        ("homeButtonEnabled", boolean()),
        ("homeCombo", pad_buttons(1)),
        ("homeHoldMs", int(0, 3000)),
        ("keyboardCombo", pad_buttons(0)),
        ("homeOverrideSteam", boolean()),
        ("homeOverrideGameBar", boolean()),
        ("homePauseGame", boolean()),
        ("touchSwipeOverlay", boolean()),
        ("ingameOverlay", boolean()),
        ("ingameNever", array(short_id(), 0, Some(5000))),
    ]
}

fn watts() -> Schema {
    int(3, 200).nullable()
}

fn power_profile_config() -> Schema {
    object(vec![
        (
            "powerMode",
            one_of(vec!["efficiency", "balanced", "performance"]),
        ),
        ("cpuMaxPercent", int(5, 100)),
        ("cpuBoost", boolean()),
        ("watts", watts()),
        ("boostWatts", watts()),
    ])
}

fn performance() -> Fields {
    let mut default_profiles = vec!["none", "auto"];
    default_profiles.extend(POWER_CHOICES.iter().map(|choice| choice.as_str()));
    vec![
        ("defaultProfile", one_of(default_profiles)),
        (
            "profiles",
            object(vec![
                ("silent", power_profile_config()),
                ("balanced", power_profile_config()),
                ("performance", power_profile_config()),
                ("custom", power_profile_config()),
            ]),
        ),
        ("perGame", boolean()),
        ("useWatts", boolean()),
        (
            "dynamic",
            object(vec![
                ("targetFps", int(DYNAMIC_FPS.min, DYNAMIC_FPS.max)),
                ("minWatts", watts()),
                ("maxWatts", watts()),
            ]),
        ),
        ("perfOverlay", one_of_numbers(&[0, 1, 2, 3])),
        ("syncFpsToRefresh", boolean()),
        (
            "boostOverrides",
            object(vec![
                ("silent", boolean().optional()),
                ("balanced", boolean().optional()),
                ("performance", boolean().optional()),
            ]),
        ),
        ("memory", enabled()),
    ]
}

fn music() -> Fields {
    vec![
        ("folder", path().nullable()),
        ("gameStart", one_of(vec!["keep", "play", "load"])),
        ("volume", number(false, Some(0.0), Some(1.0))),
        ("muted", boolean()),
    ]
}

fn system() -> Fields {
    vec![
        // A language code ("es", "pt-BR") or '' for not chosen yet; one PlayOut lacks shows as English (shared
        // i18n).
        (
            "language",
            string_matching(r"^(?:[a-z]{2,3}(?:-[A-Za-z0-9]{2,8})*)?$"),
        ),
        ("launchAtLogin", boolean()),
        ("confirmPowerActions", boolean()),
        ("minimizeToTray", boolean()),
        ("enhancedSleepWake", boolean()),
        ("controllerWake", boolean()),
    ]
}

fn streaming() -> Fields {
    vec![
        ("hostEnabled", boolean()),
        ("hostPort", int(1024, 65534)),
        ("showHostGames", boolean()),
        (
            "resolution",
            one_of(vec!["auto", "720", "1080", "1440", "4K"]),
        ),
        ("fps", one_of_numbers(&[30, 60, 120])),
        ("bitrateKbps", int(0, 500_000)),
        ("syncEmulation", boolean()),
        ("shareLogins", boolean()),
        ("syncLibraryTabs", boolean()),
        ("syncFavorites", boolean()),
        ("syncPlaytime", boolean()),
    ]
}

/// The sections of Settings and their fields, in the order TS lists them.
static SECTIONS: LazyLock<Vec<(&'static str, Fields)>> = LazyLock::new(|| {
    vec![
        ("library", library()),
        ("emulators", emulators()),
        ("scrapers", scrapers()),
        ("ui", ui()),
        ("input", input()),
        ("system", system()),
        ("streaming", streaming()),
        ("performance", performance()),
        ("music", music()),
    ]
});

/// What `updateSettings` accepts: any subset of sections, each any subset of its fields, every value fully typed
/// and in range. Unknown keys (including `version`) are rejected, as are `null`/wrong-typed values that would
/// otherwise be deep-merged into settings.json verbatim. `sources` may be partial (per-source toggles merge).
pub static SETTINGS_PATCH_SCHEMA: LazyLock<Schema> = LazyLock::new(|| {
    partial_object(
        SECTIONS
            .iter()
            .map(|(name, fields)| {
                let mut fields = fields.clone();
                if *name == "library" {
                    for (field, schema) in fields.iter_mut() {
                        if *field == "sources" {
                            *schema = enum_record(source_names(), enabled(), true);
                        }
                    }
                }
                (*name, partial_object(fields))
            })
            .collect(),
    )
});

/// `settingsPatchSchema`, as a function (the same schema as [`SETTINGS_PATCH_SCHEMA`]).
pub fn settings_patch_schema() -> &'static Schema {
    &SETTINGS_PATCH_SCHEMA
}

pub fn parse_settings_patch(patch: &Value) -> Result<SettingsPatch, SchemaError> {
    let parsed = SETTINGS_PATCH_SCHEMA.parse(patch)?;
    serde_json::from_value(parsed).map_err(|err| SchemaError::new(err.to_string()))
}

fn as_object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    match value {
        Some(Value::Object(object)) => Some(object),
        _ => None,
    }
}

/// Keep the entries of a raw record whose key and value both pass; drop the rest.
fn repair_record(raw: Option<&Value>, key: &Schema, value: &Schema) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(entries) = as_object(raw) else {
        return out;
    };
    for (name, entry) in entries {
        if key.run(Some(&Value::String(name.clone()))).is_ok() {
            if let Ok(Some(parsed)) = value.run(Some(entry)) {
                out.insert(name.clone(), parsed);
            }
        }
    }
    out
}

/// A section of the repaired settings as its type. Every field passed its schema, so this reads; should the types
/// and the schemas ever disagree, the section's defaults are used and the disagreement is logged.
fn typed<T: DeserializeOwned>(out: &mut Map<String, Value>, name: &str, fallback: T) -> T {
    let section = out.remove(name).unwrap_or(Value::Null);
    match serde_json::from_value(section) {
        Ok(section) => section,
        Err(err) => {
            error!(target: "store", "settings.{name} passed its schema but is not its type: {err}; using its defaults");
            fallback
        }
    }
}

/// Turn whatever settings.json contained into a valid `Settings`: every field is validated against its schema and
/// replaced by its default when it is missing or malformed, so a hand-edited or legacy file can never reintroduce a
/// shape the rest of the app does not expect (ARCHITECTURE.md 4.2: validated on load). Records are repaired entry
/// by entry so one bad emulator override does not discard the others. Returns None when `raw` is not an object at
/// all (the store then keeps a .bak and starts from defaults).
pub fn normalize_settings(raw: &Value) -> Option<Settings> {
    let raw = as_object(Some(raw))?;
    let empty = Map::new();
    let typed_defaults = default_settings();
    let defaults = match serde_json::to_value(&typed_defaults) {
        Ok(Value::Object(defaults)) => defaults,
        _ => return Some(typed_defaults),
    };
    let mut out = defaults.clone();
    for (name, fields) in SECTIONS.iter() {
        let raw_section = as_object(raw.get(*name)).unwrap_or(&empty);
        let fallback = as_object(defaults.get(*name)).unwrap_or(&empty);
        let mut target = Map::new();
        for (field, schema) in fields {
            let value = match schema.run(raw_section.get(*field)) {
                Ok(Some(parsed)) => parsed,
                _ => fallback.get(*field).cloned().unwrap_or(Value::Null),
            };
            target.insert((*field).to_string(), value);
        }
        out.insert((*name).to_string(), Value::Object(target));
    }
    /// A field of a section of `out`.
    fn set(out: &mut Map<String, Value>, section: &str, field: &str, value: Value) {
        if let Some(Value::Object(section)) = out.get_mut(section) {
            section.insert(field.to_string(), value);
        }
    }
    let lib = as_object(raw.get("library")).unwrap_or(&empty);
    let mut sources = defaults
        .get("library")
        .and_then(|library| library.get("sources"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (id, entry) in repair_record(lib.get("sources"), &one_of(source_names()), &enabled()) {
        sources.insert(id, entry);
    }
    set(&mut out, "library", "sources", Value::Object(sources));
    // The user's filters are repaired entry by entry: one malformed filter must not cost the others.
    let custom_filters = normalize_custom_filters(lib.get("customFilters").unwrap_or(&Value::Null));
    set(
        &mut out,
        "library",
        "customFilters",
        serde_json::to_value(custom_filters).unwrap_or_else(|_| json!([])),
    );
    // Library tabs and positions are repaired entry by entry: one malformed tab must not cost the others (a null
    // list would make the UI build them afresh from the platforms).
    let raw_ui = as_object(raw.get("ui")).unwrap_or(&empty);
    if let Some(Value::Array(tabs)) = raw_ui.get("libraryTabs") {
        let mut seen: HashSet<String> = HashSet::new();
        let tabs: Vec<Value> = tabs
            .iter()
            .filter_map(|tab| LIBRARY_TAB_DEF_SCHEMA.parse(tab).ok())
            .filter(|tab| {
                let id = tab.get("id").and_then(Value::as_str).unwrap_or("");
                seen.insert(id.to_string())
            })
            .take(MAX_LIBRARY_TABS)
            .collect();
        set(&mut out, "ui", "libraryTabs", Value::Array(tabs));
    }
    set(
        &mut out,
        "ui",
        "libraryPositions",
        Value::Object(repair_record(
            raw_ui.get("libraryPositions"),
            &short_id(),
            &string(1, Some(300)),
        )),
    );
    set(
        &mut out,
        "ui",
        "libraryScroll",
        Value::Object(repair_record(
            raw_ui.get("libraryScroll"),
            &short_id(),
            &library_scroll_position(),
        )),
    );
    let emu = as_object(raw.get("emulators")).unwrap_or(&empty);
    set(
        &mut out,
        "emulators",
        "overrides",
        Value::Object(repair_record(emu.get("overrides"), &short_id(), &path())),
    );
    set(
        &mut out,
        "emulators",
        "preferred",
        Value::Object(repair_record(
            emu.get("preferred"),
            &short_id(),
            &short_id(),
        )),
    );
    // Migration 1 -> 2: `library.showUninstalled` defaulted to false before store accounts existed and every build
    // wrote the whole settings object, so a version-1 file pins false without the user having chosen it; the owned
    // games would then never appear. Version 2 files keep whatever the user set.
    let version = match raw.get("version") {
        Some(Value::Number(version)) => version.as_f64().unwrap_or(1.0),
        _ => 1.0,
    };
    if version < 2.0 && lib.get("showUninstalled") == Some(&Value::Bool(false)) {
        set(&mut out, "library", "showUninstalled", json!(true));
    }
    // Migration -> 3: every build wrote the whole settings object, so an older 'none' is the old default, not a
    // choice: it becomes 'auto' (Dynamic TDP once the power helper is ready, else still Windows as it is).
    let default_profile_is_none = out
        .get("performance")
        .and_then(|performance| performance.get("defaultProfile"))
        .and_then(Value::as_str)
        == Some("none");
    if version < 3.0 && default_profile_is_none {
        set(&mut out, "performance", "defaultProfile", json!("auto"));
    }
    // Migration -> 4 (0.1.189): "Home button opens the overlay" is on for everyone once (the user's request);
    // turning it off after that is kept.
    if version < 4.0 {
        set(&mut out, "input", "homeButtonEnabled", json!(true));
    }
    // Hosting (streaming.hostEnabled) is on by default only for a new install (no settings.json: the store's
    // defaults). An existing file that never chose it (written before Streaming existed, or a malformed value)
    // keeps it off.
    let raw_streaming = as_object(raw.get("streaming")).unwrap_or(&empty);
    if !matches!(raw_streaming.get("hostEnabled"), Some(Value::Bool(_))) {
        set(&mut out, "streaming", "hostEnabled", json!(false));
    }
    Some(Settings {
        version: SETTINGS_VERSION,
        library: typed(&mut out, "library", typed_defaults.library),
        emulators: typed(&mut out, "emulators", typed_defaults.emulators),
        scrapers: typed(&mut out, "scrapers", typed_defaults.scrapers),
        ui: typed(&mut out, "ui", typed_defaults.ui),
        input: typed(&mut out, "input", typed_defaults.input),
        performance: typed(&mut out, "performance", typed_defaults.performance),
        music: typed(&mut out, "music", typed_defaults.music),
        system: typed(&mut out, "system", typed_defaults.system),
        streaming: typed(&mut out, "streaming", typed_defaults.streaming),
    })
}
