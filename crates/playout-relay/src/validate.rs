//! Strict validation of a suggestion sent by PlayOut (POST /suggest).
//!
//! Only the editable metadata fields are accepted (the app's MetadataEdit, src/shared/metadata-edit.ts): anything
//! else, a wrong type, an over-long value or HTML/script-like text makes the whole request fail. A field set to
//! `null` asks for that field to be removed from the cloud record (back to what the scrapers find).

use std::collections::HashSet;
use std::str::FromStr;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::database::is_shard_path;
use crate::database_format::{
    game_db_shard_path, row_parts_problem, GameDbRow, RowParts, GAME_DB_MAX_ROWS_PER_REQUEST,
};
use crate::js;
use crate::platforms::DB_PLATFORMS;
use crate::recomp_consoles::RECOMP_CONSOLES;

pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// Declares a string-literal union as an enum with its exact strings.
macro_rules! string_enum {
    ($(#[$doc:meta])* $name:ident, $all:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name {
            $(#[serde(rename = $text)] $variant),+
        }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }
        }

        impl FromStr for $name {
            type Err = ();
            fn from_str(s: &str) -> Result<Self, ()> {
                match s {
                    $($text => Ok($name::$variant),)+
                    _ => Err(()),
                }
            }
        }

        const $all: &[&str] = &[$($text),+];
    };
}

string_enum!(ControllerSupport, CONTROLLER { Full => "full", Partial => "partial", None => "none" });
string_enum!(VrSupport, VR { Only => "only", Supported => "supported", None => "none" });
string_enum!(ReviewSource, REVIEW_SOURCES { Steam => "steam", Igdb => "igdb" });
string_enum!(Difficulty, DIFFICULTIES {
    Default => "",
    Story => "story",
    Easy => "easy",
    Medium => "medium",
    Hard => "hard",
    Impossible => "impossible",
});

/// The app's MetadataEdit, plus `null` per field. An empty value ('' / [] / 0 / no times / no score) is a real
/// correction: "the game has none".
///
/// A JSON object, keys in the order sent, holding only what `validate_fields` let through:
/// - `title`, `description`, `shortDescription`: text;
/// - `releaseDate`: 'YYYY-MM-DD', 'YYYY-MM', 'YYYY' or '' (no date);
/// - `developers`, `publishers`, `genres`, `tags`: lists of text;
/// - `localPlayers`: most local players; 0 = none shown;
/// - `controls`: the controls badge, `{ controller, vr, touch?, keyboard?, lightgun? }` (`ControllerSupport`,
///   `VrSupport`). `touch` = touch screen support, `keyboard` = full mouse and keyboard support where it is not
///   implied (beside a controller, or beside touch / a light gun), `lightgun` = played with a light gun: each only
///   present when true (a false one is dropped);
/// - `hltb`: HowLongToBeat hours `{ main?, extra?, completionist?, solo? }`; a time left out has none;
/// - `reviewScore`: `{ score?, source? }` (`ReviewSource`);
/// - `difficulty`: Filters > Difficulty's level (`Difficulty`); '' = Default (no pick: Medium).
///
/// PORT-NOTE: a JSON object rather than a struct of options, because the relay passes fields through as they
/// are: a cloud record's fields are whatever the repository holds, their key order is part of what is compared
/// and written, and "null" (remove the field) differs from "not sent".
pub type MetadataFields = Map<String, Value>;

/// Fields as stored in games/<key>.json (no nulls: a removed field is simply absent).
pub type StoredFields = Map<String, Value>;

#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    pub key: String,
    pub title: String,
    pub fields: MetadataFields,
    pub app_version: String,
    pub client_id: String,
}

/// `{ ok: true, value } | { ok: false, error }`.
pub type Validated<T> = Result<T, String>;

/// gameMetadataKey's forms (steam-<appid>, <store>-<id>, <systemId>-<serial|title>, <normalized title>):
/// lowercase a-z 0-9 . _ -, starting and ending with a letter, digit or '_', no '..'.
static KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9_](?:[a-z0-9._-]*[a-z0-9_])?$").expect("regex"));
static STEAM_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^steam-[1-9][0-9]{0,9}$").expect("regex"));
const MAX_KEY: usize = 250;
static CLIENT_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{8,64}$").expect("regex"));
static APP_VERSION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9]{1,4}\.[0-9]{1,4}\.[0-9]{1,6}(?:[-+][0-9A-Za-z.-]{1,20})?$").expect("regex")
});
// The same rule as PlayOut's own check (src/main/metadata-edits/schema.ts) and the repository's schema
// (metadata-repo/schema.json 'releaseDate'): change the three together. '' (no date) is let through below.
static RELEASE_DATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9]{4}(?:-(?:0[1-9]|1[0-2])(?:-(?:0[1-9]|[12][0-9]|3[01]))?)?$").expect("regex")
});

/// Tags (`<p`, `</div`, `<!--`, `<?php`), script URLs and control characters other than \t \n \r.
///
/// The letters ignore case as JavaScript's `/i` does without `/u`: ASCII only ("ſ" is no "s").
static UNSAFE_TEXT: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let ws = js::WS;
    [
        // No whitespace allowed after '<' in a tag, so plain text such as "a < b" passes.
        r"<[a-zA-Z/!?]".to_owned(),
        format!(r"(?i-u:javascript)[{ws}]*:"),
        format!(r"(?i-u:vbscript)[{ws}]*:"),
        format!(r"(?i-u:data)[{ws}]*:[{ws}]*(?i-u:text/html)"),
        r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]".to_owned(),
    ]
    .iter()
    .map(|re| Regex::new(re).expect("regex"))
    .collect()
});

pub fn is_valid_key(key: &str) -> bool {
    if key.is_empty() || js::utf16_len(key) > MAX_KEY {
        return false;
    }
    if !KEY_RE.is_match(key) || key.contains("..") {
        return false;
    }
    // A Steam key must carry a numeric app id.
    if key.starts_with("steam-") && !STEAM_KEY_RE.is_match(key) {
        return false;
    }
    true
}

#[derive(Debug, Clone, Copy, Default)]
struct TextOptions {
    multiline: bool,
    allow_empty: bool,
}

fn check_text(
    name: &str,
    v: Option<&Value>,
    max: usize,
    opts: TextOptions,
) -> Result<String, String> {
    let Some(Value::String(v)) = v else {
        return Err(format!("{name} must be a string"));
    };
    let s = js::trim(v);
    if s.is_empty() && !opts.allow_empty {
        return Err(format!("{name} must not be empty"));
    }
    if js::utf16_len(s) > max {
        return Err(format!("{name} is longer than {max} characters"));
    }
    if !opts.multiline && s.contains(['\r', '\n']) {
        return Err(format!("{name} must be a single line"));
    }
    if UNSAFE_TEXT.iter().any(|re| re.is_match(s)) {
        return Err(format!("{name} contains HTML or script-like text"));
    }
    Ok(s.to_owned())
}

fn check_list(name: &str, v: &Value, max_items: usize, max_len: usize) -> Result<Value, String> {
    let Value::Array(v) = v else {
        return Err(format!("{name} must be a list"));
    };
    if v.len() > max_items {
        return Err(format!("{name} has more than {max_items} entries"));
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in v {
        let s = check_text(
            &format!("{name} entry"),
            Some(item),
            max_len,
            TextOptions::default(),
        )?;
        if !seen.insert(s.to_lowercase()) {
            continue;
        }
        out.push(Value::String(s));
    }
    Ok(Value::Array(out))
}

fn check_number(
    name: &str,
    v: Option<&Value>,
    min: f64,
    max: f64,
    integer: bool,
) -> Result<Value, String> {
    let Some(Value::Number(n)) = v else {
        return Err(format!("{name} must be a number"));
    };
    let v = js::number_of(n);
    if !v.is_finite() {
        return Err(format!("{name} must be a number"));
    }
    if integer && !js::is_integer(v) {
        return Err(format!("{name} must be a whole number"));
    }
    if v < min || v > max {
        return Err(format!(
            "{name} must be between {} and {}",
            js::number_to_string(min),
            js::number_to_string(max)
        ));
    }
    Ok(js::json_number(if integer {
        v
    } else {
        js::math_round(v * 100.0) / 100.0
    }))
}

fn check_object<'a>(
    name: &str,
    v: &'a Value,
    allowed: &[&str],
) -> Result<&'a Map<String, Value>, String> {
    let Value::Object(v) = v else {
        return Err(format!("{name} must be an object"));
    };
    for k in v.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(format!("{name}.{k} is not an editable field"));
        }
    }
    Ok(v)
}

fn check_boolean(name: &str, v: &Value) -> Result<bool, String> {
    v.as_bool()
        .ok_or_else(|| format!("{name} must be true or false"))
}

fn check_enum(name: &str, v: Option<&Value>, values: &[&str]) -> Result<Value, String> {
    match v {
        Some(Value::String(s)) if values.contains(&s.as_str()) => Ok(Value::String(s.clone())),
        _ => Err(format!("{name} must be one of {}", values.join(", "))),
    }
}

type FieldValidator = fn(&Value) -> Result<Value, String>;

const HLTB_KEYS: [&str; 4] = ["main", "extra", "completionist", "solo"];

fn title_field(v: &Value) -> Result<Value, String> {
    check_text("title", Some(v), 200, TextOptions::default()).map(Value::String)
}

fn description_field(v: &Value) -> Result<Value, String> {
    check_text(
        "description",
        Some(v),
        20_000,
        TextOptions {
            multiline: true,
            allow_empty: true,
        },
    )
    .map(Value::String)
}

fn short_description_field(v: &Value) -> Result<Value, String> {
    check_text(
        "shortDescription",
        Some(v),
        1_000,
        TextOptions {
            multiline: true,
            allow_empty: true,
        },
    )
    .map(Value::String)
}

fn release_date_field(v: &Value) -> Result<Value, String> {
    let s = check_text(
        "releaseDate",
        Some(v),
        10,
        TextOptions {
            multiline: false,
            allow_empty: true,
        },
    )?;
    if !s.is_empty() && !RELEASE_DATE_RE.is_match(&s) {
        return Err("releaseDate must be YYYY, YYYY-MM or YYYY-MM-DD".to_owned());
    }
    Ok(Value::String(s))
}

fn controls_field(v: &Value) -> Result<Value, String> {
    let o = check_object(
        "controls",
        v,
        &["controller", "vr", "touch", "keyboard", "lightgun"],
    )?;
    let mut out = Map::new();
    out.insert(
        "controller".to_owned(),
        check_enum("controls.controller", o.get("controller"), CONTROLLER)?,
    );
    out.insert("vr".to_owned(), check_enum("controls.vr", o.get("vr"), VR)?);
    // Touch screen / full mouse and keyboard / light gun support: stored only when true.
    for name in ["touch", "keyboard", "lightgun"] {
        if let Some(flag) = o.get(name) {
            if check_boolean(&format!("controls.{name}"), flag)? {
                out.insert(name.to_owned(), Value::Bool(true));
            }
        }
    }
    Ok(Value::Object(out))
}

fn hltb_field(v: &Value) -> Result<Value, String> {
    let o = check_object("hltb", v, &HLTB_KEYS)?;
    let mut out = Map::new();
    for k in HLTB_KEYS {
        if let Some(hours) = o.get(k) {
            out.insert(
                k.to_owned(),
                check_number(&format!("hltb.{k}"), Some(hours), 0.0, 10_000.0, false)?,
            );
        }
    }
    Ok(Value::Object(out))
}

fn review_score_field(v: &Value) -> Result<Value, String> {
    let o = check_object("reviewScore", v, &["score", "source"])?;
    let mut out = Map::new();
    if let Some(score) = o.get("score") {
        out.insert(
            "score".to_owned(),
            check_number("reviewScore.score", Some(score), 0.0, 100.0, false)?,
        );
    }
    if let Some(source) = o.get("source") {
        out.insert(
            "source".to_owned(),
            check_enum("reviewScore.source", Some(source), REVIEW_SOURCES)?,
        );
    }
    Ok(Value::Object(out))
}

/// One entry per editable field (the app's METADATA_EDIT_FIELDS). Extend both together.
const FIELD_VALIDATORS: [(&str, FieldValidator); 13] = [
    ("title", title_field),
    ("description", description_field),
    ("shortDescription", short_description_field),
    ("releaseDate", release_date_field),
    ("developers", |v| check_list("developers", v, 20, 100)),
    ("publishers", |v| check_list("publishers", v, 20, 100)),
    ("genres", |v| check_list("genres", v, 20, 60)),
    ("tags", |v| check_list("tags", v, 30, 60)),
    ("localPlayers", |v| {
        check_number("localPlayers", Some(v), 0.0, 64.0, true)
    }),
    ("controls", controls_field),
    ("hltb", hltb_field),
    ("reviewScore", review_score_field),
    ("difficulty", |v| {
        check_enum("difficulty", Some(v), DIFFICULTIES)
    }),
];

pub const EDITABLE_FIELDS: [&str; 13] = [
    "title",
    "description",
    "shortDescription",
    "releaseDate",
    "developers",
    "publishers",
    "genres",
    "tags",
    "localPlayers",
    "controls",
    "hltb",
    "reviewScore",
    "difficulty",
];

pub fn validate_fields(input: &Value) -> Validated<MetadataFields> {
    let Value::Object(input) = input else {
        return Err("fields must be an object".to_owned());
    };
    if input.is_empty() {
        return Err("fields must not be empty".to_owned());
    }
    let mut out = Map::new();
    for (k, v) in input {
        let Some((_, validator)) = FIELD_VALIDATORS.iter().find(|(name, _)| name == k) else {
            return Err(format!("{k} is not an editable field"));
        };
        out.insert(
            k.clone(),
            if v.is_null() {
                Value::Null
            } else {
                validator(v)?
            },
        );
    }
    Ok(out)
}

/// The body of a request as its JSON object, or why it is refused: too large, not JSON, not an object, or a
/// property that is not one of `properties`.
fn request_object(body_text: &str, properties: &[&str]) -> Validated<Map<String, Value>> {
    if body_text.len() > MAX_BODY_BYTES {
        return Err("request is larger than 64 KB".to_owned());
    }
    let Some(body) = js::json_parse(body_text) else {
        return Err("request is not valid JSON".to_owned());
    };
    let Value::Object(body) = body else {
        return Err("request must be a JSON object".to_owned());
    };
    for k in body.keys() {
        if !properties.contains(&k.as_str()) {
            return Err(format!("unknown property {k}"));
        }
    }
    Ok(body)
}

/// A request's `appVersion` and `clientId`, or why one is refused.
fn sender_of(body: &Map<String, Value>) -> Validated<(String, String)> {
    let app_version = match body.get("appVersion") {
        Some(Value::String(v)) if APP_VERSION_RE.is_match(v) => v.clone(),
        _ => return Err("appVersion is not a version number".to_owned()),
    };
    let client_id = match body.get("clientId") {
        Some(Value::String(v)) if CLIENT_ID_RE.is_match(v) => v.clone(),
        _ => return Err("clientId is not valid".to_owned()),
    };
    Ok((app_version, client_id))
}

/// Validates the raw body text of POST /suggest.
pub fn validate_suggestion(body_text: &str) -> Validated<Suggestion> {
    let body = request_object(
        body_text,
        &["key", "title", "fields", "appVersion", "clientId"],
    )?;
    let key = match body.get("key") {
        Some(Value::String(key)) if is_valid_key(key) => key.clone(),
        _ => return Err("key is not a valid game key".to_owned()),
    };
    let title = check_text("title", body.get("title"), 200, TextOptions::default())?;
    let (app_version, client_id) = sender_of(&body)?;
    // `fields` missing reads as undefined: not an object.
    let fields = validate_fields(body.get("fields").unwrap_or(&Value::Null))?;
    Ok(Suggestion {
        key,
        title,
        fields,
        app_version,
        client_id,
    })
}

/// The suggestion laid over the current cloud fields: a value replaces the whole field (as in the app, an hltb or
/// reviewScore value is complete: a time left out has none), null removes it.
pub fn merge_fields(current: &StoredFields, suggestion: &MetadataFields) -> StoredFields {
    let mut out = current.clone();
    for (k, v) in suggestion {
        if v.is_null() {
            out.shift_remove(k);
        } else {
            out.insert(k.clone(), v.clone());
        }
    }
    js::normalize_key_order(&mut out);
    out
}

/// The `fields` of a cloud record read from the repo (anything unusable counts as empty).
pub fn stored_fields_of(record: Option<&Map<String, Value>>) -> StoredFields {
    match record.and_then(|r| r.get("fields")) {
        Some(Value::Object(fields)) => fields.clone(),
        _ => Map::new(),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// POST /contribute: games for the PlayOut database

/// One row as PlayOut sends it: its GameDbRow (src/shared/game-database.ts gameDbRowOf), as JSON.
const ROW_PROPERTIES: [&str; 10] = [
    "key",
    "title",
    "platform",
    "releaseDate",
    "genres",
    "tags",
    "developers",
    "publishers",
    "localPlayers",
    "steamAppId",
];

/// Key prefixes of a store's games: their platform is 'pc' (gameDbPlatformOf).
const PC_KEY_PREFIXES: [&str; 7] = ["steam", "gog", "epic", "ea", "ubisoft", "battlenet", "xbox"];

/// The key prefix of programs the user added by hand. Their keys are made from the folder names around the
/// program on the user's own disk (gameMetadataKey's manualKeyText), so they are never taken: the database is
/// public and append only, and such a key rarely names the same game on another PC anyway.
const MANUAL_KEY_PREFIX: &str = "manual";

/// A row the relay refused, with why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusedRow {
    pub key: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Contribution {
    pub client_id: String,
    pub app_version: String,
    /// The rows that may go in the database, each key once, in the order sent.
    pub rows: Vec<GameDbRow>,
    /// The rows refused, with why.
    pub refused: Vec<RefusedRow>,
}

/// A row as sent, before its lists are known to hold text only.
struct SentRow {
    key: String,
    title: String,
    platform: String,
    release_date: String,
    genres: Vec<Value>,
    tags: Vec<Value>,
    developers: Vec<Value>,
    publishers: Vec<Value>,
    local_players: Option<f64>,
    steam_app_id: Option<f64>,
}

/// A row sent as JSON; a missing list reads as empty, a missing number or date as none.
fn row_of(input: &Value) -> Result<SentRow, String> {
    let Value::Object(input) = input else {
        return Err("row must be an object".to_owned());
    };
    for k in input.keys() {
        if !ROW_PROPERTIES.contains(&k.as_str()) {
            return Err(format!("row has unknown property {k}"));
        }
    }
    let text = |name: &str, optional: bool| -> Result<String, String> {
        match input.get(name) {
            None if optional => Ok(String::new()),
            Some(Value::String(v)) => Ok(v.clone()),
            _ => Err(format!("{name} must be a string")),
        }
    };
    let list = |name: &str| -> Result<Vec<Value>, String> {
        match input.get(name) {
            None => Ok(Vec::new()),
            Some(Value::Array(v)) => Ok(v.clone()),
            _ => Err(format!("{name} must be a list")),
        }
    };
    let num = |name: &str| -> Result<Option<f64>, String> {
        match input.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Number(n)) => Ok(Some(js::number_of(n))),
            _ => Err(format!("{name} must be a number or null")),
        }
    };
    // Every part is read before the first error is answered, in this order (the TypeScript builds the whole row,
    // then reports the first part that is wrong).
    let key = text("key", false);
    let title = text("title", false);
    let platform = text("platform", false);
    let release_date = text("releaseDate", true);
    let genres = list("genres");
    let tags = list("tags");
    let developers = list("developers");
    let publishers = list("publishers");
    let local_players = num("localPlayers");
    let steam_app_id = num("steamAppId");
    Ok(SentRow {
        key: key?,
        title: title?,
        platform: platform?,
        release_date: release_date?,
        genres: genres?,
        tags: tags?,
        developers: developers?,
        publishers: publishers?,
        local_players: local_players?,
        steam_app_id: steam_app_id?,
    })
}

/// Why a row is refused beyond the format's own checks (`game_db_row_problem`): its key must be one
/// gameMetadataKey makes and that the database can store, not an added program's, and fit its platform ('pc' for
/// a store's game, a known ES-DE system for a ROM) and its Steam app.
fn contributed_row_problem(row: &SentRow) -> Option<String> {
    let problem = row_parts_problem(&RowParts {
        key: &row.key,
        title: &row.title,
        platform: &row.platform,
        release_date: &row.release_date,
        genres: &row.genres,
        tags: &row.tags,
        developers: &row.developers,
        publishers: &row.publishers,
        local_players: row.local_players,
        steam_app_id: row.steam_app_id,
    });
    if problem.is_some() {
        return problem;
    }
    if !is_valid_key(&row.key) {
        return Some("key is not a valid game key".to_owned());
    }
    if !is_shard_path(&game_db_shard_path(&row.key)) {
        return Some("key cannot be stored in the database".to_owned());
    }
    let prefix = row.key.split('-').next().unwrap_or("");
    if prefix == MANUAL_KEY_PREFIX {
        return Some("added programs are not taken".to_owned());
    }
    if !DB_PLATFORMS.contains(row.platform.as_str()) {
        return Some("platform is not one PlayOut knows".to_owned());
    }
    if PC_KEY_PREFIXES.contains(&prefix) {
        if row.platform != "pc" {
            return Some(format!("platform of a {prefix} game must be pc"));
        }
    } else if !row.key.starts_with(&format!("{}-", row.platform))
        && !row.key.starts_with(&format!("rom-{}-", row.platform))
    {
        return Some("key does not belong to the platform".to_owned());
    }
    if prefix == "steam" {
        if let Some(app) = row.steam_app_id {
            if format!("steam-{}", js::number_to_string(app)) != row.key {
                return Some("Steam app id does not match the key".to_owned());
            }
        }
    }
    None
}

/// A checked row as the database's own type (its lists hold text only by now).
fn checked_row(row: SentRow) -> GameDbRow {
    let texts = |list: Vec<Value>| -> Vec<String> {
        list.into_iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s),
                _ => None,
            })
            .collect()
    };
    GameDbRow {
        key: row.key,
        title: row.title,
        platform: row.platform,
        release_date: row.release_date,
        genres: texts(row.genres),
        tags: texts(row.tags),
        developers: texts(row.developers),
        publishers: texts(row.publishers),
        local_players: row.local_players,
        steam_app_id: row.steam_app_id,
    }
}

/// Validates the raw body text of POST /contribute: the request as a whole, then each row on its own.
pub fn validate_contribution(body_text: &str) -> Validated<Contribution> {
    let body = request_object(body_text, &["clientId", "appVersion", "rows"])?;
    let (app_version, client_id) = sender_of(&body)?;
    let sent = match body.get("rows") {
        Some(Value::Array(rows)) if !rows.is_empty() => rows,
        _ => return Err("rows must be a list of at least one game".to_owned()),
    };
    if sent.len() > GAME_DB_MAX_ROWS_PER_REQUEST {
        return Err(format!(
            "rows has more than {GAME_DB_MAX_ROWS_PER_REQUEST} games"
        ));
    }
    let mut rows: Vec<GameDbRow> = Vec::new();
    let mut refused: Vec<RefusedRow> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for input in sent {
        let raw_key = input.get("key").and_then(Value::as_str).unwrap_or("");
        // Echoed back as sent, but never more of it than a key can be.
        let key = js::utf16_prefix(raw_key, MAX_KEY).to_owned();
        let row = match row_of(input) {
            Ok(row) => row,
            Err(error) => {
                refused.push(RefusedRow { key, error });
                continue;
            }
        };
        let error = contributed_row_problem(&row)
            .or_else(|| seen.contains(&row.key).then(|| "is sent twice".to_owned()));
        if let Some(error) = error {
            refused.push(RefusedRow { key, error });
            continue;
        }
        seen.insert(row.key.clone());
        rows.push(checked_row(row));
    }
    Ok(Contribution {
        client_id,
        app_version,
        rows,
        refused,
    })
}

// ---------------------------------------------------------------------------------------------------------------
// POST /suggest-recomp: a recompilation added in PlayOut's Recompilations browser

/// A GitHub account name: letters, digits and single dashes inside, at most 39 (PlayOut's own check is the same).
static GH_OWNER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9](?:[A-Za-z0-9-]{0,38})$").expect("regex"));
/// A GitHub repository name.
static GH_REPO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._-]{1,100}$").expect("regex"));
const RECOMP_GAME_MAX: usize = 200;
const RECOMP_BLURB_MAX: usize = 500;

static RECOMP_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    let ws = js::WS;
    Regex::new(&format!(
        r"^https://github\.com/([^/?#{ws}]+)/([^/?#{ws}]+)/?$"
    ))
    .expect("regex")
});
static DOT_GIT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i-u:\.git)$").expect("regex"));
static CONTROL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\x00-\x1f\x7f]").expect("regex"));

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecompSuggestion {
    pub owner: String,
    pub repo: String,
    pub game: String,
    pub system_id: String,
    /// '' when none was sent.
    pub blurb: String,
    pub app_version: String,
    pub client_id: String,
}

/// The repository a recompilation's URL names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecompRepo {
    pub owner: String,
    pub repo: String,
}

/// owner and repo of `https://github.com/<owner>/<repo>` (an optional trailing '/', nothing else); None
/// otherwise.
pub fn parse_recomp_url(url: &str) -> Option<RecompRepo> {
    if js::utf16_len(url) > 200 {
        return None;
    }
    let m = RECOMP_URL_RE.captures(url)?;
    let (owner, repo) = (m.get(1)?.as_str(), m.get(2)?.as_str());
    if !GH_OWNER_RE.is_match(owner) || !GH_REPO_RE.is_match(repo) {
        return None;
    }
    if repo == "." || repo == ".." || DOT_GIT_RE.is_match(repo) {
        return None;
    }
    Some(RecompRepo {
        owner: owner.to_owned(),
        repo: repo.to_owned(),
    })
}

/// Validates the raw body text of POST /suggest-recomp.
pub fn validate_recomp_suggestion(body_text: &str) -> Validated<RecompSuggestion> {
    let body = request_object(
        body_text,
        &["url", "game", "systemId", "blurb", "appVersion", "clientId"],
    )?;
    let (app_version, client_id) = sender_of(&body)?;
    let Some(repo) = body
        .get("url")
        .and_then(Value::as_str)
        .and_then(parse_recomp_url)
    else {
        return Err("url is not https://github.com/<owner>/<repo>".to_owned());
    };
    // Only the consoles PlayOut keeps a recompilation for (its all.json parser drops any other).
    let system_id = match body.get("systemId") {
        Some(Value::String(id)) if RECOMP_CONSOLES.contains(id.as_str()) => id.clone(),
        _ => return Err("systemId is not a system PlayOut knows".to_owned()),
    };
    let game = check_text(
        "game",
        body.get("game"),
        RECOMP_GAME_MAX,
        TextOptions::default(),
    )?;
    let blurb = match body.get("blurb") {
        None => String::new(),
        Some(blurb) => check_text(
            "blurb",
            Some(blurb),
            RECOMP_BLURB_MAX,
            TextOptions {
                multiline: false,
                allow_empty: true,
            },
        )?,
    };
    // No control character at all, tabs included: PlayOut drops a record that holds one.
    if CONTROL_RE.is_match(&game) || CONTROL_RE.is_match(&blurb) {
        return Err("game and blurb must not contain tabs or control characters".to_owned());
    }
    Ok(RecompSuggestion {
        owner: repo.owner,
        repo: repo.repo,
        game,
        system_id,
        blurb,
        app_version,
        client_id,
    })
}
