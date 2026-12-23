//! Reads an existing ES-DE installation: its gamelists for metadata and play state, its downloaded media for art
//! (port of `src/main/emulation/esde-import.ts`).

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime};
use indexmap::IndexMap;
use playout_shared::types::{Game, GameMetadata, MediaKind, SourceId, SystemDefinition};
use quick_xml::events::Event;
use quick_xml::Reader;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::find_rules::join;
use super::types::EsdeImportUpdate;
use crate::logger::Logger;
use crate::util::fs::{is_directory, list_dir, read_text_if_exists, stat_safe};
use crate::util::paths::{known_folders, lexical_normalize};

pub struct EsdeImportOptions {
    /// ROM games of the library (source 'rom').
    pub games: Vec<Game>,
    /// System definitions, used to map <altemulator> labels to EmulatorCommand ids.
    pub systems: Option<Vec<SystemDefinition>>,
    /// settings.library.esdeHome; None = auto-detect %USERPROFILE%\ES-DE.
    pub esde_home: Option<String>,
    pub roms_root: Option<String>,
    pub log: Logger,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct EsdeImportResult {
    pub updates: Vec<EsdeImportUpdate>,
    /// The ES-DE home that was read, or None when none was found.
    pub esde_home: Option<String>,
    /// System id -> EmulatorCommand id for every gamelist whose system-wide <alternativeEmulator> label matches one
    /// of the system's commands (the usual way an ES-DE user changes emulator; per-game <altemulator> is the
    /// exception). Labels ES-DE marked `<INVALID>` and labels matching no command are left out.
    pub preferred_emulators: IndexMap<String, String>,
}

/// One <game> (or <folder>) element of an ES-DE gamelist.xml, with ES-DE's own value formats.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EsdeGamelistEntry {
    /// `./relative/path.ext` (forward slashes, relative to the system folder) or an absolute path.
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sortname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    /// 0..1
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<f64>,
    /// YYYYMMDDTHHMMSS
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub releasedate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub players: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kidgame: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broken: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playcount: Option<i64>,
    /// Seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playtime: Option<i64>,
    /// YYYYMMDDTHHMMSS
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lastplayed: Option<String>,
    /// ES-DE command label of the per-game alternative emulator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub altemulator: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EsdeGamelist {
    pub games: Vec<EsdeGamelistEntry>,
    pub folders: Vec<EsdeGamelistEntry>,
    /// System-wide alternative emulator label, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alternative_emulator: Option<String>,
}

/// ES-DE media folders, in lookup order, for each PlayOut media kind.
pub const ESDE_MEDIA_TYPES: &[(MediaKind, &[&str])] = &[
    (MediaKind::Cover, &["covers", "3dboxes"]),
    (MediaKind::Logo, &["marquees"]),
    (MediaKind::Hero, &["fanart", "screenshots", "titlescreens"]),
    (MediaKind::Video, &["videos"]),
];
const IMAGE_EXTENSIONS: &[&str] = &[".png", ".jpg", ".webp"];
const VIDEO_EXTENSIONS: &[&str] = &[".mp4", ".mkv", ".avi", ".wmv", ".mov", ".webm", ".m4v"];

// ---------------------------------------------------------------------------
// The XML reader (fast-xml-parser with ignoreAttributes, parseTagValue: false, trimValues: true)
// ---------------------------------------------------------------------------

/// What fast-xml-parser made of an element: its trimmed text when it holds no element, else its child elements.
#[derive(Debug, Clone, PartialEq)]
enum XmlValue {
    Text(String),
    Object(XmlObject),
}

/// Child elements by tag name, in document order; a name used more than once holds every one (an array in TS).
type XmlObject = IndexMap<String, Vec<XmlValue>>;

/// JS `String.prototype.trim` (WhiteSpace and LineTerminator: Rust's `trim` plus U+FEFF, minus U+0085).
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c == '\u{FEFF}' || (c.is_whitespace() && c != '\u{0085}'))
}

/// The entities fast-xml-parser replaces by default, in its order (`&amp;` last); anything else stays as written.
fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    text.replace("&apos;", "'")
        .replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

/// fast-xml-parser's `maxNestedTags`: a deeper document is refused (it would also overflow the stack when dropped).
const MAX_NESTED_TAGS: usize = 100;

struct OpenElement {
    name: String,
    text: String,
    children: XmlObject,
}

impl OpenElement {
    fn close(self) -> (String, XmlValue) {
        let value = if self.children.is_empty() {
            XmlValue::Text(js_trim(&self.text).to_string())
        } else {
            XmlValue::Object(self.children)
        };
        (self.name, value)
    }
}

/// Parse a document into its top-level elements. As lenient as fast-xml-parser was: any number of root elements,
/// closing tags are not matched by name, elements still open at the end are closed there and one closing tag too many
/// does no harm at the end of the document. A tag that is cut off is an error, and so is an element after that extra
/// closing tag.
fn parse_xml(xml: &str) -> anyhow::Result<XmlObject> {
    // fast-xml-parser reads every line end (CRLF, a lone CR) as "\n".
    let xml = if xml.contains('\r') {
        Cow::Owned(xml.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(xml)
    };
    let mut reader = Reader::from_str(&xml);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;
    let mut root = XmlObject::new();
    let mut stack: Vec<OpenElement> = Vec::new();
    // The document itself was closed by a closing tag that had no opening tag.
    let mut closed = false;
    let add =
        |stack: &mut Vec<OpenElement>, root: &mut XmlObject, name: String, value: XmlValue| {
            let children = match stack.last_mut() {
                Some(parent) => &mut parent.children,
                None => root,
            };
            children.entry(name).or_default().push(value);
        };
    loop {
        match reader.read_event()? {
            Event::Start(_) | Event::Empty(_) if closed => {
                anyhow::bail!("An element after a closing tag that has no opening tag.")
            }
            Event::Start(start) => {
                if stack.len() > MAX_NESTED_TAGS {
                    anyhow::bail!("Maximum nested tags exceeded");
                }
                stack.push(OpenElement {
                    name: String::from_utf8_lossy(start.name().as_ref()).into_owned(),
                    text: String::new(),
                    children: XmlObject::new(),
                });
            }
            Event::Empty(empty) => {
                let name = String::from_utf8_lossy(empty.name().as_ref()).into_owned();
                add(&mut stack, &mut root, name, XmlValue::Text(String::new()));
            }
            Event::End(_) => {
                let Some(open) = stack.pop() else {
                    closed = true;
                    continue;
                };
                let (name, value) = open.close();
                add(&mut stack, &mut root, name, value);
            }
            Event::Text(text) => {
                // Each piece of text (a comment, CDATA or child element ends one) is trimmed by itself, then its
                // entities are replaced.
                if let Some(open) = stack.last_mut() {
                    open.text
                        .push_str(&decode_entities(js_trim(&String::from_utf8_lossy(&text))));
                }
            }
            Event::CData(data) => {
                if let Some(open) = stack.last_mut() {
                    open.text.push_str(&String::from_utf8_lossy(&data));
                }
            }
            Event::Eof => break,
            // The declaration, comments, processing instructions and a DOCTYPE carry nothing a gamelist needs.
            _ => {}
        }
    }
    while let Some(open) = stack.pop() {
        let (name, value) = open.close();
        add(&mut stack, &mut root, name, value);
    }
    Ok(root)
}

/// `object[key]` when it is one value; a name used more than once is an array in TS, which none of the readers
/// below take.
fn single<'a>(object: &'a XmlObject, key: &str) -> Option<&'a XmlValue> {
    match object.get(key)?.as_slice() {
        [value] => Some(value),
        _ => None,
    }
}

fn text(value: Option<&XmlValue>) -> Option<String> {
    match value? {
        XmlValue::Object(_) => None,
        XmlValue::Text(s) => {
            let s = js_trim(s);
            (!s.is_empty()).then(|| s.to_string())
        }
    }
}

fn flag(value: Option<&XmlValue>) -> Option<bool> {
    let s = text(value)?.to_lowercase();
    Some(s == "true" || s == "1" || s == "yes")
}

/// JS `Number.parseInt(s, 10)`: the digits the text starts with (after white space and a sign); None for NaN.
fn parse_int(s: &str) -> Option<i64> {
    let s = js_trim(s);
    let (negative, digits) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    if end == 0 {
        return None;
    }
    // More digits than an i64 holds: the nearest whole number a JS number would give, saturated.
    let value = digits[..end]
        .parse::<i64>()
        .unwrap_or_else(|_| digits[..end].parse::<f64>().map_or(i64::MAX, |n| n as i64));
    Some(if negative { -value } else { value })
}

/// JS `Number.parseFloat(s)`: the decimal number the text starts with; None for NaN and the infinities.
fn parse_float(s: &str) -> Option<f64> {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[+-]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?").expect("static regex")
    });
    let found = NUMBER.find(js_trim(s))?;
    found.as_str().parse::<f64>().ok().filter(|n| n.is_finite())
}

fn int(value: Option<&XmlValue>) -> Option<i64> {
    parse_int(&text(value)?)
}

fn float(value: Option<&XmlValue>) -> Option<f64> {
    parse_float(&text(value)?)
}

fn entry_from(raw: &XmlObject) -> Option<EsdeGamelistEntry> {
    let path = text(single(raw, "path"))?;
    Some(EsdeGamelistEntry {
        path,
        name: text(single(raw, "name")),
        sortname: text(single(raw, "sortname")),
        desc: text(single(raw, "desc")),
        rating: float(single(raw, "rating")),
        releasedate: text(single(raw, "releasedate")),
        developer: text(single(raw, "developer")),
        publisher: text(single(raw, "publisher")),
        genre: text(single(raw, "genre")),
        players: text(single(raw, "players")),
        favorite: flag(single(raw, "favorite")),
        hidden: flag(single(raw, "hidden")),
        completed: flag(single(raw, "completed")),
        kidgame: flag(single(raw, "kidgame")),
        broken: flag(single(raw, "broken")),
        playcount: int(single(raw, "playcount")),
        playtime: int(single(raw, "playtime")),
        lastplayed: text(single(raw, "lastplayed")),
        altemulator: text(single(raw, "altemulator")),
    })
}

/// Parse an ES-DE gamelist.xml. Tolerates the non-standard second root element <alternativeEmulator> that ES-DE
/// writes before <gameList>.
pub fn parse_gamelist(xml: &str) -> anyhow::Result<EsdeGamelist> {
    let doc = parse_xml(xml.strip_prefix('\u{FEFF}').unwrap_or(xml))?;
    let empty = XmlObject::new();
    let list: &XmlObject = match single(&doc, "gameList") {
        Some(XmlValue::Object(list)) => list,
        _ => &empty,
    };
    let items = |key: &str| -> Vec<EsdeGamelistEntry> {
        list.get(key)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .filter_map(|raw| match raw {
                XmlValue::Object(raw) => entry_from(raw),
                XmlValue::Text(_) => None,
            })
            .collect()
    };
    // `doc.alternativeEmulator ?? list.alternativeEmulator`: the document's own when it has one at all.
    let alt = if doc.contains_key("alternativeEmulator") {
        single(&doc, "alternativeEmulator")
    } else {
        single(list, "alternativeEmulator")
    };
    let label = match alt {
        Some(XmlValue::Object(alt)) => text(single(alt, "label")),
        _ => None,
    };
    Ok(EsdeGamelist {
        games: items("game"),
        folders: items("folder"),
        alternative_emulator: label,
    })
}

// ---------------------------------------------------------------------------
// Value conversions
// ---------------------------------------------------------------------------

/// ES-DE datetime (YYYYMMDDTHHMMSS) -> 'YYYY-MM-DD'; the epoch default and malformed values give None.
pub fn esde_date(value: Option<&str>) -> Option<String> {
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([0-9]{4})([0-9]{2})([0-9]{2})(?:T[0-9]{6})?$").expect("static regex")
    });
    let value = value.filter(|v| !v.is_empty())?;
    let found = DATE.captures(js_trim(value))?;
    let (year, month, day) = (&found[1], &found[2], &found[3]);
    if year == "1970" && month == "01" && day == "01" {
        return None;
    }
    let number = |s: &str| s.parse::<u32>().unwrap_or(0);
    if number(year) < 1950
        || number(month) < 1
        || number(month) > 12
        || number(day) < 1
        || number(day) > 31
    {
        return None;
    }
    Some(format!("{year}-{month}-{day}"))
}

/// JS `new Date(year, month - 1, day, hours, minutes, seconds)` as a local wall-clock time: parts out of their
/// range carry over (month 13 is January of the next year, day 0 the last day of the month before).
fn js_local_date_time(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<NaiveDateTime> {
    // A year of 0..99 is 1900 + year.
    let y = if (0..=99).contains(&y) { y + 1900 } else { y };
    let month_index = mo - 1;
    let year = y + month_index.div_euclid(12);
    let month = month_index.rem_euclid(12) + 1;
    let first = NaiveDate::from_ymd_opt(i32::try_from(year).ok()?, u32::try_from(month).ok()?, 1)?;
    let date = first.checked_add_signed(Duration::days(d - 1))?;
    date.and_hms_opt(0, 0, 0)?
        .checked_add_signed(Duration::seconds(h * 3600 + mi * 60 + s))
}

/// ES-DE datetime -> ISO 8601 timestamp (local time), or None for the '0' / epoch defaults.
pub fn esde_timestamp(value: Option<&str>) -> Option<String> {
    static TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([0-9]{4})([0-9]{2})([0-9]{2})T([0-9]{2})([0-9]{2})([0-9]{2})$")
            .expect("static regex")
    });
    let value = value.filter(|v| !v.is_empty())?;
    let found = TIMESTAMP.captures(js_trim(value))?;
    let part = |i: usize| found[i].parse::<i64>().unwrap_or(0);
    let local = js_local_date_time(part(1), part(2), part(3), part(4), part(5), part(6))?;
    if local.year() < 1980 {
        return None;
    }
    // A time the clocks skipped is read with the offset before the change (an hour later on the clock), and one
    // that came twice is the first of the two, as JS does.
    let date = playout_shared::js_date::local_instant(&local)?;
    Some(date.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

fn split_list(value: Option<&str>) -> Option<Vec<String>> {
    static SEPARATOR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\s*[,/]\s*|\s+/\s+").expect("static regex"));
    let value = value.filter(|v| !v.is_empty())?;
    if value.to_lowercase() == "unknown" {
        return None;
    }
    let parts: Vec<String> = SEPARATOR
        .split(value)
        .map(|s| js_trim(s).to_string())
        .filter(|s| !s.is_empty())
        .collect();
    (!parts.is_empty()).then_some(parts)
}

/// Play state of a gamelist entry: favorite/hidden flags, play count, play time (ES-DE stores seconds), last played
/// and the per-game alternative emulator, matched to one of the system's commands by its ES-DE label.
pub fn apply_play_state(
    update: &mut EsdeImportUpdate,
    entry: &EsdeGamelistEntry,
    system: Option<&SystemDefinition>,
) {
    if entry.favorite == Some(true) {
        update.favorite = Some(true);
    }
    if entry.hidden == Some(true) {
        update.hidden = Some(true);
    }
    if let Some(playcount) = entry.playcount.filter(|n| *n > 0) {
        update.play_count = Some(playcount);
    }
    if let Some(playtime) = entry.playtime.filter(|n| *n > 0) {
        // Math.round(playtime / 60)
        update.playtime_minutes = Some((playtime as f64 / 60.0 + 0.5).floor() as i64);
    }
    if let Some(last_played) = esde_timestamp(entry.lastplayed.as_deref()) {
        update.last_played = Some(last_played);
    }
    if let (Some(label), Some(system)) = (
        entry.altemulator.as_deref().filter(|l| !l.is_empty()),
        system,
    ) {
        if let Some(emulator_id) = emulator_id_for_label(system, label) {
            update.emulator_id = Some(emulator_id);
        }
    }
}

/// ES-DE labels its commands like PlayOut does ("Snes9x - Current"); compare case-insensitively ignoring spacing. A
/// label of a command PlayOut merged into another (aliases: "RPCS3 Game Serial (Standalone)") gives the merged one.
pub fn emulator_id_for_label(system: &SystemDefinition, label: &str) -> Option<String> {
    let key = |s: &str| -> String {
        s.to_lowercase()
            .chars()
            .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            .collect()
    };
    let wanted = key(label);
    if wanted.is_empty() {
        return None;
    }
    // ES-DE's own label first: PlayOut shows "Dolphin" for ES-DE's "Dolphin (Standalone)", and ES-DE's "Dolphin" is
    // the RetroArch core (shown "Dolphin (RetroArch)").
    system
        .emulators
        .iter()
        .find(|e| {
            e.esde_label
                .as_deref()
                .is_some_and(|esde| key(esde) == wanted)
        })
        .or_else(|| {
            system.emulators.iter().find(|e| {
                (e.esde_label.is_none() && key(&e.label) == wanted) || key(&e.id) == wanted
            })
        })
        .or_else(|| {
            system.emulators.iter().find(|e| {
                e.aliases
                    .as_ref()
                    .is_some_and(|aliases| aliases.iter().any(|alias| key(alias) == wanted))
            })
        })
        .map(|e| e.id.clone())
}

/// Metadata fields of a gamelist entry mapped to PlayOut's GameMetadata.
pub fn metadata_from_entry(entry: &EsdeGamelistEntry, system_id: &str) -> GameMetadata {
    let mut metadata = GameMetadata::default();
    if let Some(desc) = entry.desc.as_deref().filter(|d| !d.is_empty()) {
        metadata.description = Some(desc.to_string());
    }
    if let Some(release_date) = esde_date(entry.releasedate.as_deref()) {
        metadata.release_date = Some(release_date);
    }
    if let Some(developers) = split_list(entry.developer.as_deref()) {
        metadata.developers = Some(developers);
    }
    if let Some(publishers) = split_list(entry.publisher.as_deref()) {
        metadata.publishers = Some(publishers);
    }
    if let Some(genres) = split_list(entry.genre.as_deref()) {
        metadata.genres = Some(genres);
    }
    if let Some(players) = entry
        .players
        .as_deref()
        .filter(|p| !p.is_empty() && p.to_lowercase() != "unknown")
    {
        metadata.players = Some(players.to_string());
    }
    if let Some(rating) = entry.rating.filter(|r| *r > 0.0) {
        // Math.max(0, Math.min(100, Math.round(rating * 100)))
        metadata.rating = Some((rating * 100.0 + 0.5).floor().clamp(0.0, 100.0));
    }
    if metadata != GameMetadata::default() {
        let mut sources = IndexMap::new();
        sources.insert("esde".to_string(), format!("{system_id}:{}", entry.path));
        metadata.sources = Some(sources);
    }
    metadata
}

/// Node's `path.normalize` on path text.
fn normalize(path: &str) -> String {
    lexical_normalize(Path::new(path))
        .to_string_lossy()
        .into_owned()
}

fn relative_key(path: &str) -> String {
    let path = path.replace('\\', "/");
    let path = path.strip_prefix("./").unwrap_or(&path);
    path.trim_start_matches('/').to_lowercase()
}

fn absolute_key(path: &str) -> String {
    normalize(path)
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

/// Relative path of a ROM below its system folder, from the externalId (`<system folder>/<relative path>`).
pub fn relative_rom_path(game: &Game) -> String {
    let external_id = game.external_id.replace('\\', "/");
    let parts: Vec<&str> = external_id.split('/').collect();
    if parts.len() > 1 {
        parts[1..].join("/")
    } else {
        parts[0].to_string()
    }
}

async fn detect_esde_home(configured: Option<&str>, log: &Logger) -> Option<String> {
    let configured = configured.filter(|c| !c.is_empty());
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(configured) = configured {
        candidates.push(PathBuf::from(configured));
        candidates.push(join(Path::new(configured), "ES-DE"));
    }
    let folders = known_folders();
    candidates.push(folders.user_profile.join("ES-DE"));
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    if let (Some(drive), Some(path)) = (env("HOMEDRIVE"), env("HOMEPATH")) {
        // Node's join('C:', '\\Users\\me'): the drive, then the rooted path.
        candidates.push(
            PathBuf::from(format!("{drive}{}{path}", std::path::MAIN_SEPARATOR)).join("ES-DE"),
        );
    }
    let mut seen: Vec<PathBuf> = Vec::new();
    for dir in candidates.iter().map(lexical_normalize) {
        if seen.contains(&dir) {
            continue;
        }
        seen.push(dir.clone());
        if is_directory(dir.join("gamelists")).await
            || is_directory(dir.join("downloaded_media")).await
        {
            return Some(dir.to_string_lossy().into_owned());
        }
    }
    if let Some(configured) = configured {
        log.warn(format!(
            "no gamelists or downloaded_media folder under the configured ES-DE home {configured}"
        ));
    }
    None
}

/// The entries of es_settings.xml that matter for the import.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EsdeSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_directory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rom_directory: Option<String>,
}

/// `<string name="X" value="Y" />` entries of es_settings.xml that matter for the import.
pub fn parse_esde_settings(xml: &str) -> EsdeSettings {
    let read = |name: &str| -> Option<String> {
        let pattern = RegexBuilder::new(&format!(
            r#"<string\s+name="{}"\s+value="([^"]*)""#,
            regex::escape(name)
        ))
        .case_insensitive(true)
        .build()
        .ok()?;
        let found = pattern.captures(xml)?;
        let value = js_trim(&found[1]);
        (!value.is_empty()).then(|| value.replace("&amp;", "&").replace("&quot;", "\""))
    };
    EsdeSettings {
        media_directory: read("MediaDirectory"),
        rom_directory: read("ROMDirectory"),
    }
}

/// Node's `path.dirname` of path text.
fn dirname(path: &str) -> String {
    match Path::new(path).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_string_lossy().into_owned(),
        Some(_) => ".".to_string(),
        // A root (or nothing at all) is its own dirname.
        None if path.is_empty() => ".".to_string(),
        None => path.to_string(),
    }
}

fn expand_esde_path(value: &str, esde_home: &str) -> String {
    static ESPATH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)%ESPATH%").expect("static regex"));
    let home = dirname(esde_home);
    // /^~(?=[\\/]|$)/
    let out = match value.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['\\', '/']) => format!("{home}{rest}"),
        _ => value.to_string(),
    };
    let out = ESPATH.replace_all(&out, regex::NoExpand(&home));
    normalize(&out)
}

/// Caches one directory listing per media folder so that lookups cost one readdir per folder, not one stat per
/// game.
struct MediaIndex {
    media_dir: PathBuf,
    /// Lower-cased file name -> file name, per folder.
    listings: HashMap<PathBuf, HashMap<String, String>>,
}

impl MediaIndex {
    fn new(media_dir: PathBuf) -> Self {
        MediaIndex {
            media_dir,
            listings: HashMap::new(),
        }
    }

    async fn listing(&mut self, dir: &Path) -> &HashMap<String, String> {
        if !self.listings.contains_key(dir) {
            let mut map = HashMap::new();
            for e in list_dir(dir).await {
                if e.is_file() {
                    map.insert(e.name.to_lowercase(), e.name);
                }
            }
            self.listings.insert(dir.to_path_buf(), map);
        }
        &self.listings[dir]
    }

    /// `<mediaDir>/<system>/<type>/<relDir>/<stem>.<ext>` for the first extension that exists.
    async fn find(
        &mut self,
        system_id: &str,
        media_type: &str,
        rel_dir: &str,
        stem: &str,
        extensions: &[&str],
    ) -> Option<String> {
        // Node's join: a `rel_dir` that starts with a slash stays below the media folder.
        let dir = [system_id, media_type, rel_dir]
            .iter()
            .fold(self.media_dir.clone(), |dir, part| join(&dir, part));
        let names = self.listing(&dir).await;
        for ext in extensions {
            if let Some(name) = names.get(&format!("{stem}{ext}").to_lowercase()) {
                return Some(dir.join(name).to_string_lossy().into_owned());
            }
        }
        None
    }
}

/// Read an existing ES-DE installation: gamelists/<system>/gamelist.xml for metadata and downloaded_media for art,
/// matched to the given ROM games by their path relative to the system folder.
pub async fn import_from_esde(options: EsdeImportOptions) -> EsdeImportResult {
    let log = &options.log;
    let Some(esde_home) = detect_esde_home(options.esde_home.as_deref(), log).await else {
        return EsdeImportResult::default();
    };
    let home = Path::new(&esde_home);

    let settings = parse_esde_settings(
        &read_text_if_exists(home.join("settings").join("es_settings.xml"))
            .await
            .unwrap_or_default(),
    );
    let media_dir = match settings.media_directory.as_deref() {
        Some(dir) => PathBuf::from(expand_esde_path(dir, &esde_home)),
        None => home.join("downloaded_media"),
    };
    let esde_rom_dir = match settings.rom_directory.as_deref() {
        Some(dir) => PathBuf::from(expand_esde_path(dir, &esde_home)),
        None => Path::new(&dirname(&esde_home)).join("ROMs"),
    };
    log.info(format!(
        "importing from {esde_home} (media: {})",
        media_dir.display()
    ));
    let mut media = MediaIndex::new(media_dir);

    let mut by_system: IndexMap<&str, Vec<&Game>> = IndexMap::new();
    for game in &options.games {
        if game.source != SourceId::Rom {
            continue;
        }
        by_system
            .entry(game.platform_id.as_str())
            .or_default()
            .push(game);
    }

    let systems_by_id: HashMap<&str, &SystemDefinition> = options
        .systems
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();
    let mut updates: Vec<EsdeImportUpdate> = Vec::new();
    let mut preferred_emulators: IndexMap<String, String> = IndexMap::new();
    for (system_id, games) in by_system {
        let gamelist_file = home.join("gamelists").join(system_id).join("gamelist.xml");
        let mut entries: HashMap<String, EsdeGamelistEntry> = HashMap::new();
        if let Some(xml) = read_text_if_exists(&gamelist_file).await {
            match parse_gamelist(&xml) {
                Ok(gamelist) => {
                    entries = index_entries(&gamelist, system_id, &esde_rom_dir);
                    log.info(format!(
                        "{system_id}: {} gamelist entries",
                        gamelist.games.len()
                    ));
                    if let (Some(label), Some(system)) = (
                        gamelist
                            .alternative_emulator
                            .as_deref()
                            .filter(|l| !l.is_empty()),
                        systems_by_id.get(system_id),
                    ) {
                        let emulator_id = if label.starts_with("<INVALID>") {
                            None
                        } else {
                            emulator_id_for_label(system, label)
                        };
                        match emulator_id {
                            Some(emulator_id) => {
                                log.info(format!(
                                    "{system_id}: system-wide alternative emulator '{label}' -> {emulator_id}"
                                ));
                                preferred_emulators.insert(system_id.to_string(), emulator_id);
                            }
                            None => log.warn(format!(
                                "{system_id}: system-wide alternative emulator '{label}' matches no command; keeping the default"
                            )),
                        }
                    }
                }
                Err(err) => log.warn(format!(
                    "{system_id}: could not parse {}: {err}",
                    gamelist_file.display()
                )),
            }
        }

        for game in games {
            let rel = relative_rom_path(game);
            let entry = entries.get(&relative_key(&rel)).or_else(|| {
                game.rom_path
                    .as_deref()
                    .filter(|p| !p.is_empty())
                    .and_then(|rom_path| entries.get(&absolute_key(rom_path)))
            });
            let metadata = match entry {
                Some(entry) => metadata_from_entry(entry, system_id),
                None => GameMetadata::default(),
            };

            let marked_directory = game.extra.as_ref().and_then(|extra| extra.get("directory"))
                == Some(&Value::Bool(true));
            let is_dir = marked_directory
                || match game.rom_path.as_deref().filter(|p| !p.is_empty()) {
                    Some(rom_path) => stat_safe(rom_path).await.is_some_and(|s| s.is_dir()),
                    None => false,
                };
            let rel = rel.replace('\\', "/");
            // basename / dirname of the '/'-separated relative path.
            let trimmed = rel.trim_end_matches('/');
            let (rel_dir, file_name) = match trimmed.rfind('/') {
                Some(slash) => (&trimmed[..slash], &trimmed[slash + 1..]),
                None => ("", trimmed),
            };
            let stem = if is_dir {
                file_name
            } else {
                // fileName.replace(/\.[^.]*$/, '')
                match file_name.rfind('.') {
                    Some(dot) => &file_name[..dot],
                    None => file_name,
                }
            };
            let mut local_media: IndexMap<MediaKind, String> = IndexMap::new();
            for (kind, types) in ESDE_MEDIA_TYPES {
                for media_type in *types {
                    let extensions = if *kind == MediaKind::Video {
                        VIDEO_EXTENSIONS
                    } else {
                        IMAGE_EXTENSIONS
                    };
                    if let Some(found) = media
                        .find(system_id, media_type, rel_dir, stem, extensions)
                        .await
                    {
                        local_media.insert(*kind, found);
                        break;
                    }
                }
            }

            if metadata == GameMetadata::default() && local_media.is_empty() && entry.is_none() {
                continue;
            }
            let mut update = EsdeImportUpdate {
                game_id: game.id.clone(),
                metadata,
                local_media,
                ..EsdeImportUpdate::default()
            };
            if let Some(entry) = entry {
                if let Some(name) = entry.name.as_deref().filter(|n| !n.is_empty()) {
                    update.title = Some(name.to_string());
                }
                apply_play_state(&mut update, entry, systems_by_id.get(system_id).copied());
            }
            updates.push(update);
        }
    }
    log.info(format!(
        "ES-DE import: {} of {} games matched",
        updates.len(),
        options.games.len()
    ));
    EsdeImportResult {
        updates,
        esde_home: Some(esde_home),
        preferred_emulators,
    }
}

fn index_entries(
    gamelist: &EsdeGamelist,
    system_id: &str,
    esde_rom_dir: &Path,
) -> HashMap<String, EsdeGamelistEntry> {
    static DRIVE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-zA-Z]:[\\/]").expect("static regex"));
    let mut map = HashMap::new();
    for entry in &gamelist.games {
        let p = js_trim(&entry.path);
        if p.starts_with("./") || p.starts_with(".\\") {
            map.insert(relative_key(&p[2..]), entry.clone());
            continue;
        }
        if DRIVE.is_match(p) || p.starts_with("\\\\") {
            map.insert(absolute_key(p), entry.clone());
            // Absolute paths inside the ES-DE system folder also match by relative path.
            let system_dir = format!(
                "{}\\",
                absolute_key(&esde_rom_dir.join(system_id).to_string_lossy())
            );
            let abs = absolute_key(p);
            if let Some(below) = abs.strip_prefix(&system_dir) {
                map.insert(relative_key(below), entry.clone());
            }
            continue;
        }
        map.insert(relative_key(p), entry.clone());
    }
    map
}
