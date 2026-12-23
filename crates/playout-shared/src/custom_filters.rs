//! The user's own filters (settings.library.customFilters): a game's options menu > Create a filter names one and
//! picks its icon, and puts the game in it; Filters > Custom lists them. Pure helpers shared by main's settings schema
//! and the UI.

use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};

use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::types::CustomFilter;

/// Most filters a user keeps.
pub const MAX_CUSTOM_FILTERS: usize = 100;
/// Most games one filter holds.
pub const MAX_CUSTOM_FILTER_GAMES: usize = 10_000;
/// Longest name.
pub const MAX_CUSTOM_FILTER_NAME: usize = 40;
/// Longest game id kept (a manual game's id holds its exe path).
pub const MAX_CUSTOM_FILTER_GAME_ID: usize = 1000;
/// Longest key a game is found again by (CustomFilter.gameKeys).
pub const MAX_CUSTOM_FILTER_GAME_KEY: usize = 2000;

/// The icons a filter can have, in the picker's order (the UI's lib/custom_filter_icons draws each with its lucide
/// icon in its own colour).
pub const CUSTOM_FILTER_ICONS: [&str; 40] = [
    "star",
    "heart",
    "bookmark",
    "flame",
    "trophy",
    "crown",
    "gem",
    "rocket",
    "sword",
    "shield",
    "skull",
    "ghost",
    "puzzle",
    "gamepad",
    "joystick",
    "car",
    "plane",
    "music",
    "book",
    "coffee",
    "moon",
    "sun",
    "leaf",
    "zap",
    "target",
    "flag",
    "map",
    "globe",
    "users",
    "baby",
    "clock",
    "calendar",
    "tag",
    "sparkles",
    "snowflake",
    "mountain",
    "dices",
    "brain",
    "bomb",
    "cat",
];

/// One of CUSTOM_FILTER_ICONS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CustomFilterIcon {
    Star,
    Heart,
    Bookmark,
    Flame,
    Trophy,
    Crown,
    Gem,
    Rocket,
    Sword,
    Shield,
    Skull,
    Ghost,
    Puzzle,
    Gamepad,
    Joystick,
    Car,
    Plane,
    Music,
    Book,
    Coffee,
    Moon,
    Sun,
    Leaf,
    Zap,
    Target,
    Flag,
    Map,
    Globe,
    Users,
    Baby,
    Clock,
    Calendar,
    Tag,
    Sparkles,
    Snowflake,
    Mountain,
    Dices,
    Brain,
    Bomb,
    Cat,
}

impl CustomFilterIcon {
    /// Every icon, in CUSTOM_FILTER_ICONS order.
    pub const ALL: [CustomFilterIcon; 40] = [
        CustomFilterIcon::Star,
        CustomFilterIcon::Heart,
        CustomFilterIcon::Bookmark,
        CustomFilterIcon::Flame,
        CustomFilterIcon::Trophy,
        CustomFilterIcon::Crown,
        CustomFilterIcon::Gem,
        CustomFilterIcon::Rocket,
        CustomFilterIcon::Sword,
        CustomFilterIcon::Shield,
        CustomFilterIcon::Skull,
        CustomFilterIcon::Ghost,
        CustomFilterIcon::Puzzle,
        CustomFilterIcon::Gamepad,
        CustomFilterIcon::Joystick,
        CustomFilterIcon::Car,
        CustomFilterIcon::Plane,
        CustomFilterIcon::Music,
        CustomFilterIcon::Book,
        CustomFilterIcon::Coffee,
        CustomFilterIcon::Moon,
        CustomFilterIcon::Sun,
        CustomFilterIcon::Leaf,
        CustomFilterIcon::Zap,
        CustomFilterIcon::Target,
        CustomFilterIcon::Flag,
        CustomFilterIcon::Map,
        CustomFilterIcon::Globe,
        CustomFilterIcon::Users,
        CustomFilterIcon::Baby,
        CustomFilterIcon::Clock,
        CustomFilterIcon::Calendar,
        CustomFilterIcon::Tag,
        CustomFilterIcon::Sparkles,
        CustomFilterIcon::Snowflake,
        CustomFilterIcon::Mountain,
        CustomFilterIcon::Dices,
        CustomFilterIcon::Brain,
        CustomFilterIcon::Bomb,
        CustomFilterIcon::Cat,
    ];

    /// The icon's name, as saved.
    pub fn as_str(&self) -> &'static str {
        CUSTOM_FILTER_ICONS[*self as usize]
    }
}

impl fmt::Display for CustomFilterIcon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CustomFilterIcon {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        CUSTOM_FILTER_ICONS
            .iter()
            .position(|name| *name == value)
            .map(|index| CustomFilterIcon::ALL[index])
            .ok_or_else(|| anyhow::anyhow!("unknown CustomFilterIcon: {value}"))
    }
}

impl Serialize for CustomFilterIcon {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CustomFilterIcon {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

/// The icon of a filter saved with one this version does not know.
pub const DEFAULT_CUSTOM_FILTER_ICON: CustomFilterIcon = CustomFilterIcon::Star;

/// A value that may name an icon: the original's `unknown` (a saved setting, a JSON value, a plain string).
pub trait IconName {
    /// The value as a string, when it is one.
    fn icon_name(&self) -> Option<&str>;
}

impl IconName for str {
    fn icon_name(&self) -> Option<&str> {
        Some(self)
    }
}

impl IconName for String {
    fn icon_name(&self) -> Option<&str> {
        Some(self.as_str())
    }
}

impl IconName for Value {
    fn icon_name(&self) -> Option<&str> {
        self.as_str()
    }
}

impl IconName for CustomFilterIcon {
    fn icon_name(&self) -> Option<&str> {
        Some(self.as_str())
    }
}

impl<T: IconName + ?Sized> IconName for &T {
    fn icon_name(&self) -> Option<&str> {
        (**self).icon_name()
    }
}

impl<T: IconName> IconName for Option<T> {
    fn icon_name(&self) -> Option<&str> {
        self.as_ref().and_then(|value| value.icon_name())
    }
}

pub fn is_custom_filter_icon<T: IconName + ?Sized>(icon: &T) -> bool {
    icon.icon_name()
        .is_some_and(|name| CUSTOM_FILTER_ICONS.contains(&name))
}

/// A known icon as it is, anything else the default.
pub fn custom_filter_icon<T: IconName + ?Sized>(icon: &T) -> CustomFilterIcon {
    icon.icon_name()
        .and_then(|name| name.parse().ok())
        .unwrap_or(DEFAULT_CUSTOM_FILTER_ICON)
}

/// JS white space (`\s`, and what `trim` strips): WhiteSpace + LineTerminator.
fn is_js_whitespace(c: char) -> bool {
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
}

fn js_trim(value: &str) -> &str {
    value.trim_matches(is_js_whitespace)
}

fn js_trim_end(value: &str) -> &str {
    value.trim_end_matches(is_js_whitespace)
}

/// JS `string.length`: UTF-16 code units.
fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// JS `string.slice(0, max)`: the first `max` UTF-16 code units. A character cut in half by the limit is left out
/// (JS would keep a lone surrogate, which no Rust string can hold).
fn utf16_prefix(value: &str, max: usize) -> &str {
    let mut units = 0;
    for (index, c) in value.char_indices() {
        units += c.len_utf16();
        if units > max {
            return &value[..index];
        }
    }
    value
}

/// A name as it is kept: trimmed, inner runs of spaces made one.
pub fn clean_filter_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut in_space = false;
    for c in name.chars() {
        if is_js_whitespace(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    js_trim(&out).to_string()
}

/// Why a name cannot be used: empty, too long, or another filter has it (case-insensitive).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FilterNameProblem {
    #[serde(rename = "empty")]
    Empty,
    #[serde(rename = "tooLong")]
    TooLong,
    #[serde(rename = "taken")]
    Taken,
}

impl FilterNameProblem {
    pub fn as_str(&self) -> &'static str {
        match self {
            FilterNameProblem::Empty => "empty",
            FilterNameProblem::TooLong => "tooLong",
            FilterNameProblem::Taken => "taken",
        }
    }
}

impl fmt::Display for FilterNameProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FilterNameProblem {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "empty" => Ok(FilterNameProblem::Empty),
            "tooLong" => Ok(FilterNameProblem::TooLong),
            "taken" => Ok(FilterNameProblem::Taken),
            other => Err(anyhow::anyhow!("unknown FilterNameProblem: {other}")),
        }
    }
}

/// What is wrong with `name` for a filter (`except_id`: the filter being renamed), or None when it can be used.
pub fn filter_name_problem(
    name: &str,
    filters: &[CustomFilter],
    except_id: Option<&str>,
) -> Option<FilterNameProblem> {
    let clean = clean_filter_name(name);
    if clean.is_empty() {
        return Some(FilterNameProblem::Empty);
    }
    if utf16_len(&clean) > MAX_CUSTOM_FILTER_NAME {
        return Some(FilterNameProblem::TooLong);
    }
    let lower = clean.to_lowercase();
    if filters.iter().any(|f| {
        Some(f.id.as_str()) != except_id && clean_filter_name(&f.name).to_lowercase() == lower
    }) {
        return Some(FilterNameProblem::Taken);
    }
    None
}

/// JS `Number.prototype.toString(36)` for a whole number.
fn to_base36(value: i64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_string();
    }
    let mut rest = value.unsigned_abs();
    let mut digits = Vec::new();
    while rest > 0 {
        digits.push(DIGITS[(rest % 36) as usize]);
        rest /= 36;
    }
    if value < 0 {
        digits.push(b'-');
    }
    digits.reverse();
    // Only ASCII digits, letters and '-' were pushed.
    String::from_utf8(digits).unwrap_or_default()
}

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// The session's counter, one further: 1 ..= 999_999, then 0 and round again.
fn next_counter() -> u32 {
    let mut current = COUNTER.load(Ordering::Relaxed);
    loop {
        let next = (current + 1) % 1_000_000;
        match COUNTER.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(seen) => current = seen,
        }
    }
}

/// A fresh filter id, unique within a session and across sessions (and not one of `taken`). `now`: epoch
/// milliseconds (None = the clock's).
pub fn new_custom_filter_id(taken: &[CustomFilter], now: Option<i64>) -> String {
    let now = now.unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    loop {
        let counter = next_counter();
        let id = format!("cf{}{}", to_base36(now), to_base36(i64::from(counter)));
        if !taken.iter().any(|f| f.id == id) {
            return id;
        }
    }
}

/// The filters as they are kept: each with a usable id (each once), a cleaned name (cut to the longest; a second
/// filter of the same name gets a number), a known icon and its game ids each once; at most MAX_CUSTOM_FILTERS, each
/// with at most MAX_CUSTOM_FILTER_GAMES games. A malformed entry is dropped, the others kept.
pub fn normalize_custom_filters(raw: &Value) -> Vec<CustomFilter> {
    let Some(entries) = raw.as_array() else {
        return Vec::new();
    };
    let mut out: Vec<CustomFilter> = Vec::new();
    for entry in entries {
        if out.len() >= MAX_CUSTOM_FILTERS {
            break;
        }
        let Some(e) = entry.as_object() else {
            continue;
        };
        let id = e
            .get("id")
            .and_then(Value::as_str)
            .map(js_trim)
            .unwrap_or("");
        if id.is_empty() || utf16_len(id) > 100 || out.iter().any(|f| f.id == id) {
            continue;
        }
        let mut name = match e.get("name").and_then(Value::as_str) {
            Some(name) => {
                utf16_prefix(&clean_filter_name(name), MAX_CUSTOM_FILTER_NAME).to_string()
            }
            None => String::new(),
        };
        if name.is_empty() {
            continue;
        }
        let base = name.clone();
        let mut n = 2u32;
        while filter_name_problem(&name, &out, None) == Some(FilterNameProblem::Taken) {
            let suffix = format!(" {n}");
            let room = MAX_CUSTOM_FILTER_NAME.saturating_sub(utf16_len(&suffix));
            name = format!("{}{}", js_trim_end(utf16_prefix(&base, room)), suffix);
            n += 1;
        }
        let game_ids: Vec<String> = e
            .get("gameIds")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .filter(|g| !g.is_empty() && utf16_len(g) <= MAX_CUSTOM_FILTER_GAME_ID)
                    .map(str::to_string)
                    .collect::<IndexSet<String>>()
                    .into_iter()
                    .take(MAX_CUSTOM_FILTER_GAMES)
                    .collect()
            })
            .unwrap_or_default();
        let game_keys = kept_game_keys(e.get("gameKeys").unwrap_or(&Value::Null), &game_ids);
        out.push(CustomFilter {
            id: id.to_string(),
            name,
            icon: custom_filter_icon(e.get("icon").unwrap_or(&Value::Null))
                .as_str()
                .to_string(),
            game_ids,
            game_keys,
        });
    }
    out
}

/// A key JS treats as an array index (a canonical whole number under 2^32 - 1): `Object.entries` lists those first,
/// in ascending order, before the other keys in insertion order.
fn array_index(key: &str) -> Option<u32> {
    if key.is_empty() || (key.len() > 1 && key.starts_with('0')) {
        return None;
    }
    if !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    key.parse::<u32>().ok().filter(|index| *index != u32::MAX)
}

/// A filter's gameKeys as kept: string keys of ids in `game_ids` only, within MAX_CUSTOM_FILTER_GAME_KEY; None when
/// none.
pub fn kept_game_keys(raw: &Value, game_ids: &[String]) -> Option<IndexMap<String, String>> {
    let entries = raw.as_object()?;
    let ids: std::collections::HashSet<&str> = game_ids.iter().map(String::as_str).collect();
    // Object.entries order: index-like keys first (ascending), then the rest as inserted.
    let mut indexed: Vec<(u32, &String, &Value)> = Vec::new();
    let mut named: Vec<(&String, &Value)> = Vec::new();
    for (id, key) in entries {
        match array_index(id) {
            Some(index) => indexed.push((index, id, key)),
            None => named.push((id, key)),
        }
    }
    indexed.sort_by_key(|(index, _, _)| *index);
    let mut out: IndexMap<String, String> = IndexMap::new();
    for (id, key) in indexed
        .into_iter()
        .map(|(_, id, key)| (id, key))
        .chain(named)
    {
        let Some(key) = key.as_str() else {
            continue;
        };
        if !ids.contains(id.as_str())
            || key.is_empty()
            || utf16_len(key) > MAX_CUSTOM_FILTER_GAME_KEY
        {
            continue;
        }
        out.insert(id.clone(), key.to_string());
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}
