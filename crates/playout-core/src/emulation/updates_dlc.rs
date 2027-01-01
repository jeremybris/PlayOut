//! A game's updates and DLC in Emulation\Updates and DLC (ps3_hdd.rs), for "Delete from this PC" to offer along with
//! the game (port of `src/main/emulation/updates-dlc.ts`):
//! - PS3: the folders in the PS3 HDD's dev_hdd0\game named after the game's serial (its update, DLC, a PSN install,
//!   its data folders). The licenses in exdata are kept (the user's choice), and so are the saves (in saves\rpcs3).
//! - Switch and Xbox 360: the files and folders in Updates and DLC\Switch / \Xbox360 that belong to the game: by title
//!   id when both names carry one (Switch 0100XXXXXXXXX..., an Xbox 360 title id), else by a similar name ("Zelda BOTW
//!   [Update v1.6.0].nsp" for "Zelda BOTW.xci"). An entry several library games match goes to the closest name only,
//!   and never to two games (copies of one game, the same title id, share it: sent with each, deleted with none).
//!   Plain organizing subfolders (Switch\Updates, Switch\DLC\Part 1) are looked into, a few levels deep.
//! - "Delete from this PC" takes only the exact matches (the same title id, the same name); the looser ones (a
//!   subtitle, a DLC named after the game with its own name after it) only ever go with a host's download, never
//!   deleted.
//!
//! A host's ROM download sends the same Switch / Xbox 360 entries along with the game (`updates_dlc_entries_for`,
//! used by streaming_service.rs), so the client gets them in its own Updates and DLC\Switch / \Xbox360.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

use futures::future::BoxFuture;
use regex::Regex;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use super::ps3_hdd::{active_ps3_hdd_dir, is_ps3_game_folder_of, ps3_title_ids, updates_dlc_dir};
use crate::util::fs::{is_file, list_dir, Dirent, StatsExt};
use crate::util::paths::resolve;

/// A game as this needs it: its system and its ROM's path (file or folder).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UpdatesDlcGame {
    pub id: String,
    pub system_id: String,
    pub rom_path: PathBuf,
    /// Other names of the game (its card title, the title the user gave it): an entry may match any of them as well
    /// as the ROM's file name ("The Legend of Zelda: Tears of the Kingdom" for "TotK [0100F2C0115B6000].xci").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub titles: Option<Vec<String>>,
    /// Title ids already known for the game (read from its image, its folder): matched like the ids in its names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ids: Option<Vec<String>>,
}

/// One entry of Updates and DLC\<Console> that belongs to a game.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UpdatesDlcEntry {
    /// Its absolute path.
    pub path: PathBuf,
    /// Its path in the console folder, '/'-separated ('Game [Update].nsp', 'Updates/Game [Update].nsp').
    pub name: String,
    pub is_file: bool,
}

/// One update or DLC of a game: what goes to the Recycle Bin, and its size when known.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UpdatesDlcItem {
    pub path: PathBuf,
    pub bytes: Option<u64>,
}

/// Systems with an Updates and DLC folder: its name there.
fn console_folder(system_id: &str) -> Option<&'static str> {
    // PORT-NOTE: the TS looked the id up in a plain object (`systemId in CONSOLE_FOLDER`), which is also true for
    // Object.prototype names ("constructor", "toString"); no system has such an id, so only the three own keys count.
    match system_id {
        "switch" => Some("Switch"),
        "ps3" => Some("PS3"),
        "xbox360" => Some("Xbox360"),
        _ => None,
    }
}

pub fn has_updates_dlc(system_id: &str) -> bool {
    console_folder(system_id).is_some()
}

/// The hex digits runs of a name, each as (start, length) in chars: `(?:^|[^0-9a-f])(...)(?![0-9a-f])` only ever
/// matches a whole run.
fn hex_runs(chars: &[char]) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_hexdigit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_hexdigit() {
                i += 1;
            }
            runs.push((start, i - start));
        } else {
            i += 1;
        }
    }
    runs
}

/// A Switch title id (16 hex digits, 0100...) in a name, upper case.
fn switch_title_id(name: &str) -> Option<String> {
    // JS: /(?:^|[^0-9a-f])(01[0-9a-f]{14})(?![0-9a-f])/i
    let chars: Vec<char> = name.chars().collect();
    hex_runs(&chars)
        .into_iter()
        .find(|&(start, len)| len == 16 && chars[start] == '0' && chars[start + 1] == '1')
        .map(|(start, len)| {
            chars[start..start + len]
                .iter()
                .collect::<String>()
                .to_ascii_uppercase()
        })
}

/// The base game a Switch title id belongs to: the id with its low 13 bits cleared (an update is the base id + 0x800,
/// a DLC base + 0x1000 + n with n up to 0xFFF; the bits above stay the game's own, so 0100ABCD12342000 is another game
/// than 0100ABCD12340000).
pub fn switch_game_key(tid: &str) -> String {
    // JS strings index by UTF-16 unit: `tid[12]`, `tid.slice(0, 12)`.
    let units: Vec<u16> = tid.encode_utf16().collect();
    // parseInt of anything but a hex digit is NaN, and NaN & 0xe is 0.
    let digit = units
        .get(12)
        .and_then(|&u| char::from_u32(u32::from(u)))
        .and_then(|c| c.to_digit(16))
        .unwrap_or(0);
    let last = digit & 0xe;
    let head = String::from_utf16_lossy(&units[..units.len().min(12)]);
    format!("{head}{last:X}000")
}

/// An Xbox 360 title id (8 hex digits with a letter, e.g. 4D5307E6) in a name, upper case. A collection's CRC tag
/// ("[AB12CD34]") looks the same: match_score lets the names decide when two such ids differ.
fn xbox_title_id(name: &str) -> Option<String> {
    // JS: every match of /(?:^|[^0-9a-f])([0-9a-f]{8})(?![0-9a-f])/gi
    let chars: Vec<char> = name.chars().collect();
    for (start, len) in hex_runs(&chars) {
        if len != 8 {
            continue;
        }
        let id = chars[start..start + len]
            .iter()
            .collect::<String>()
            .to_ascii_uppercase();
        // A bare number (a date, a size) is not a title id: those have letters.
        if id.chars().any(|c| ('A'..='F').contains(&c)) {
            return Some(id);
        }
    }
    None
}

type IdReader = fn(&str) -> Option<String>;

/// The title id reader of a system (Switch, Xbox 360), or None.
fn id_reader_of(system_id: &str) -> Option<IdReader> {
    match system_id {
        "switch" => Some(switch_title_id),
        "xbox360" => Some(xbox_title_id),
        _ => None,
    }
}

const NOISE_WORDS: &[&str] = &[
    "update", "updates", "upd", "dlc", "patch", "tu", "title", "the", "base",
];

// --- Node's `path.basename` / `path.extname` on a name (path.win32 on Windows, path.posix elsewhere): names that
// are not paths go through them too (a card title "Fate/stay night" keeps "stay night"), so they are reproduced. ---

fn is_path_separator(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

/// `basename(path)`: the last segment (trailing separators and a drive prefix "C:" left out).
fn node_basename(path: &str) -> &str {
    let mut rest = path;
    if cfg!(windows) {
        let mut chars = path.chars();
        if let (Some(first), Some(':')) = (chars.next(), chars.next()) {
            if first.is_ascii_alphabetic() {
                rest = &path[2..];
            }
        }
    }
    let trimmed = rest.trim_end_matches(is_path_separator);
    match trimmed.rfind(is_path_separator) {
        // A separator is one byte ('/' or '\').
        Some(at) => &trimmed[at + 1..],
        None => trimmed,
    }
}

/// `extname(path)`, given its basename: from the last dot on, "" without one, for a name starting with its only
/// dot (".nsp") and for "..".
fn node_extname(base: &str) -> &str {
    match base.rfind('.') {
        None | Some(0) => "",
        Some(_) if base == ".." => "",
        Some(at) => &base[at..],
    }
}

/// `isFile ? basename(name, extname(name)) : basename(name)`.
fn base_name_of(name: &str, is_file: bool) -> &str {
    let base = node_basename(name);
    if is_file {
        let ext = node_extname(base);
        &base[..base.len() - ext.len()]
    } else {
        base
    }
}

/// JS `\s` inside a character class (`\s` of the regex crate is Unicode White_Space, which differs by U+0085 and
/// U+FEFF).
const JS_WS: &str = r"\t\n\x0B\x0C\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}";

static TAGS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[[^\]]*\]|\([^)]*\)|\{[^}]*\}").expect("tags regex"));

/// `(?:tu|title[\s_.-]*update|update|upd|patch|dlc)[\s_.-]*\d+` at the start of the text (case-insensitive, ASCII);
/// its look-behind and look-ahead are checked by `replace_numbered_updates`.
static NUMBERED_UPDATE_AT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^(?:(?i-u:tu)|(?i-u:title)[{JS_WS}_.\-]*(?i-u:update)|(?i-u:update|upd|patch|dlc))[{JS_WS}_.\-]*[0-9]+"
    ))
    .expect("numbered update regex")
});

/// JS: /\bv?\d+(?:\.\d+)+\b|\bv\d+\b/gi (`\b` and `\d` are ASCII in JS).
static VERSIONS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)[vV]?[0-9]+(?:\.[0-9]+)+(?-u:\b)|(?-u:\b)[vV][0-9]+(?-u:\b)")
        .expect("versions regex")
});

/// `(?:dlc|add[\s_-]?ons?)` at the start of the text; its look-behind and look-ahead are checked by
/// `has_dlc_marker`.
static DLC_MARKER_AT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^(?:(?i-u:dlc)|(?i-u:add)[{JS_WS}_\-]?(?i-u:on)[sS]?)"
    ))
    .expect("dlc marker regex")
});

/// JS: /:\s|\s[-–—]\s/
static SUBTITLE_AT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r":[{JS_WS}]|[{JS_WS}][\-\u{{2013}}\u{{2014}}][{JS_WS}]"
    ))
    .expect("subtitle regex")
});

/// The char before byte `at` of `text`.
fn char_before(text: &str, at: usize) -> Option<char> {
    text[..at].chars().next_back()
}

/// JS: `.replace(/(?<![a-z0-9])(?:tu|title[\s_.-]*update|update|upd|patch|dlc)[\s_.-]*\d+(?![a-z0-9.])/gi, ' ')`.
///
/// PORT-NOTE: the regex crate has no look-around, so both assertions are checked by hand around a match anchored at
/// each position. That is the same as the backtracking match: at one position only one alternative can match, and
/// giving back digits or separators never makes the look-ahead pass (the next char would be a digit).
fn replace_numbered_updates(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        let Some(c) = rest.chars().next() else { break };
        // Every alternative starts with t, u, p or d.
        let candidate = matches!(c.to_ascii_lowercase(), 't' | 'u' | 'p' | 'd')
            && !char_before(text, at).is_some_and(|p| p.is_ascii_alphanumeric());
        if candidate {
            if let Some(m) = NUMBERED_UPDATE_AT.find(rest) {
                let after = rest[m.end()..].chars().next();
                if !after.is_some_and(|n| n.is_ascii_alphanumeric() || n == '.') {
                    out.push(' ');
                    at += m.end();
                    continue;
                }
            }
        }
        out.push(c);
        at += c.len_utf8();
    }
    out
}

/// A name reduced to the words that name the game: no extension, no [..] / (..) / {..} tags, no version numbers
/// ("v1.6.0", "v65536"), no numbered update ("TU2", "Title Update 2"), no "Update" / "DLC" words, lower case, accents
/// and punctuation gone.
pub fn game_words(name: &str, is_file: bool) -> Vec<String> {
    let n = base_name_of(name, is_file);
    let n = TAGS.replace_all(n, " ");
    // A numbered update or DLC ("TU2", "TU 2", "Title Update 2", "Update 3", "Patch 1", "DLC 2"): the number is the
    // update's, not the game's.
    let n = replace_numbered_updates(&n);
    // Versions ("v1.6.0", "1.0.2", "v65536"): not part of the game's name; a lone number ("Halo 3") is.
    let n = VERSIONS.replace_all(&n, " ");
    // normalize('NFKD'), the combining marks (U+0300..U+036F) dropped, then runs of '_' and '.' as a space (a run
    // or each of its chars: the words come out the same).
    let n: String = n
        .nfkd()
        .filter(|c| !('\u{0300}'..='\u{036F}').contains(c))
        .map(|c| if c == '_' || c == '.' { ' ' } else { c })
        .collect();
    n.to_lowercase()
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .filter(|w| !w.is_empty() && !NOISE_WORDS.contains(w))
        .map(str::to_string)
        .collect()
}

/// Words that may stand next to a game's name in an update's or DLC's file name without making it another game's: the
/// region, the language, the format, where it came from ("Tears of the Kingdom US NSP nsw2u com"). Left out of both
/// names for the "similar" comparisons below; never for the exact one.
const EXTRA_WORDS: &[&str] = &[
    "us", "usa", "na", "eu", "eur", "europe", "uk", "jp", "jpn", "japan", "asia", "world", "en",
    "eng", "english", "multi", "nsw", "switch", "nsp", "nsz", "xci", "xcz", "xbox", "xbox360",
    "version", "ver", "rev", "latest", "nsw2u", "www", "com", "net", "org",
];

/// A name's words for the similar comparisons: game_words without the EXTRA_WORDS.
fn loose_words(words: &[String]) -> Vec<String> {
    words
        .iter()
        .filter(|w| !EXTRA_WORDS.contains(&w.as_str()))
        .cloned()
        .collect()
}

/// Whether `run` is the first words of `words` (and shorter).
fn starts_with(words: &[String], run: &[String]) -> bool {
    run.len() < words.len() && run.iter().enumerate().all(|(i, w)| &words[i] == w)
}

/// The length of the words put together (`words.join('').length`; the words are ASCII).
fn joined_len(words: &[String]) -> usize {
    words.iter().map(String::len).sum()
}

/// A run of words long enough to name one game on its own ("tears of kingdom"; never "mario party").
fn distinctive(run: &[String]) -> bool {
    run.len() >= 3 && joined_len(run) >= 10
}

/// A DLC's own marker in a name: the word "DLC" or "Add-on" ("Xenoblade Chronicles 3 Future Redeemed DLC").
fn has_dlc_marker(name: &str) -> bool {
    // JS: /(?<![a-z0-9])(?:dlc|add[\s_-]?ons?)(?![a-z])/i, the assertions by hand (see replace_numbered_updates:
    // giving back the optional "s" never helps, an "s" is a letter).
    let mut at = 0;
    while at < name.len() {
        let rest = &name[at..];
        let Some(c) = rest.chars().next() else { break };
        if matches!(c.to_ascii_lowercase(), 'd' | 'a')
            && !char_before(name, at).is_some_and(|p| p.is_ascii_alphanumeric())
        {
            if let Some(m) = DLC_MARKER_AT.find(rest) {
                let after = rest[m.end()..].chars().next();
                if !after.is_some_and(|n| n.is_ascii_alphabetic()) {
                    return true;
                }
            }
        }
        at += c.len_utf8();
    }
    false
}

/// The words of a name's subtitle: what follows its first ": " / " - " ("Tears of the Kingdom" in "The Legend of
/// Zelda: Tears of the Kingdom"); None without one.
fn subtitle_words(name: &str, is_file: bool) -> Option<Vec<String>> {
    let base = base_name_of(name, is_file);
    let at = SUBTITLE_AT.find(base)?;
    let words = loose_words(&game_words(&base[at.end()..], false));
    if words.is_empty() {
        None
    } else {
        Some(words)
    }
}

/// An exact match (the same id, the same name): below it, a looser one a download sends but a delete never takes.
pub const EXACT_MATCH: u32 = 90;
const ID_MATCH: u32 = 1000;

/// A name and whether it is a file's (with an extension).
#[derive(Debug, Clone, Copy)]
struct Named<'a> {
    name: &'a str,
    is_file: bool,
}

/// How closely an entry's name matches one of a game's names (0 = not at all), from the closest down:
/// - 100+: the same words once tags, versions and "Update" / "DLC" are left out ("Metroid Dread [Update v2.1.0].nsp").
/// - 90+: the same once the region, language and format words are left out too ("Metroid Dread US NSP Update.nsp").
/// - 60+ (sent only): a DLC named after the game with its own name after it, carrying "DLC" ("Xenoblade Chronicles 3
///   Future Redeemed DLC.nsp" for "Xenoblade Chronicles 3"), when the game's name is three words or more.
/// - 50+ (sent only): the game's name without its series in front, when the game's name has a subtitle and what is
///   left is at least that subtitle ("Tears of the Kingdom Update.nsp", "Zelda - Tears of the Kingdom DLC.nsp" for
///   "The Legend of Zelda: Tears of the Kingdom").
///
/// Never with other words in front: "Street Fighter IV" never claims "Super Street Fighter IV [TU1]", nor "Doom"
/// "DOOM Eternal [Update]" (a game that may not be in the library to stand up for its own files); nor with other
/// words after it without "DLC": "Halo 3" never claims "Halo 3 ODST [TU2]", nor "Mario Kart 8" "Mario Kart 8 Deluxe".
fn name_score(game: Named<'_>, entry: Named<'_>) -> u32 {
    let g = game_words(game.name, game.is_file);
    let e = game_words(entry.name, entry.is_file);
    // A name too short to tell games apart ("DLC.nsp", one letter) matches nothing.
    if joined_len(&g) < 3 || joined_len(&e) < 3 {
        return 0;
    }
    if e == g {
        return 100 + g.len() as u32 * 10;
    }
    let gl = loose_words(&g);
    let el = loose_words(&e);
    if joined_len(&gl) < 3 || joined_len(&el) < 3 {
        return 0;
    }
    if el == gl {
        return EXACT_MATCH + gl.len() as u32;
    }
    if distinctive(&gl) && starts_with(&el, &gl) && has_dlc_marker(entry.name) {
        return 60 + gl.len() as u32;
    }
    if let Some(sub) = subtitle_words(game.name, game.is_file) {
        if distinctive(&sub)
            && el.len() >= sub.len()
            && el.len() < gl.len()
            && el
                .iter()
                .enumerate()
                .all(|(i, w)| &gl[gl.len() - el.len() + i] == w)
        {
            return 50 + el.len() as u32;
        }
    }
    0
}

/// A game as it is matched: its names (the ROM's file or folder name first) and the title ids known for it.
#[derive(Debug, Clone)]
struct Matchable {
    names: Vec<String>,
    is_file: bool,
    ids: Vec<String>,
}

/// How closely an entry matches a game (0 = not at all): title ids first, else the closest of its names.
fn match_score(system_id: &str, game: &Matchable, entry: Named<'_>) -> u32 {
    let mut ids_differ = false;
    if let Some(id_of) = id_reader_of(system_id) {
        if let Some(b) = id_of(entry.name) {
            if !game.ids.is_empty() {
                let key = |id: &str| -> String {
                    if system_id == "switch" {
                        switch_game_key(id)
                    } else {
                        id.to_string()
                    }
                };
                let wanted = key(&b);
                if game.ids.iter().any(|a| key(a) == wanted) {
                    return ID_MATCH;
                }
                ids_differ = true;
            }
        }
    }
    let mut best = 0;
    for (i, name) in game.names.iter().enumerate() {
        // Only the ROM's own name (the first) is a file name with an extension.
        let score = name_score(
            Named {
                name,
                is_file: i == 0 && game.is_file,
            },
            entry,
        );
        if score > best {
            best = score;
        }
    }
    // Two different title ids: a Switch id decides alone (the same name with another id is another region's, or
    // another game's). An Xbox 360 "id" may be a collection's CRC tag on the ROM: only the very same name still
    // matches then.
    if ids_differ {
        return if system_id == "xbox360" && best >= 100 {
            best
        } else {
            0
        };
    }
    best
}

async fn entries_of(dir: &Path) -> Vec<Dirent> {
    let mut entries = list_dir(dir).await;
    // Off Windows, libuv sorts a listing by the names' bytes (strcmp); the system's own order is arbitrary there.
    if !cfg!(windows) {
        entries.sort_by(|a, b| a.name.cmp(&b.name));
    }
    entries
}

/// `Math.floor(st.mtimeMs)`, added up as Node does it (`sec * 1000 + nsec / 1e6`): going through seconds as a float
/// rounds differently, and the client compares this number.
fn mtime_ms_floor(st: &std::fs::Metadata) -> i64 {
    let Ok(modified) = st.modified() else {
        return 0;
    };
    let ms =
        |d: std::time::Duration| d.as_secs() as f64 * 1000.0 + f64::from(d.subsec_nanos()) / 1e6;
    let ms = match modified.duration_since(UNIX_EPOCH) {
        Ok(after) => ms(after),
        // Before 1970.
        Err(before) => -ms(before.duration()),
    };
    ms.floor() as i64
}

/// Bytes under a path (links not followed); None when unreadable.
fn size_of(path: PathBuf) -> BoxFuture<'static, Option<u64>> {
    Box::pin(async move {
        let st = tokio::fs::symlink_metadata(&path).await.ok()?;
        if st.is_symbolic_link() {
            return Some(0);
        }
        if !st.is_directory() {
            return Some(st.len());
        }
        let mut total: u64 = 0;
        for e in entries_of(&path).await {
            total += size_of(path.join(&e.name)).await?;
        }
        Some(total)
    })
}

/// Comparable form of a path (Windows paths compare without case).
fn path_key(path: &Path) -> String {
    let full = resolve(path).to_string_lossy().into_owned();
    if cfg!(windows) {
        full.to_lowercase()
    } else {
        full
    }
}

/// The updates and DLC of `game` in `emulation_dir`\Updates and DLC (see the top of this file), for "Delete from
/// this PC": exact matches only. `others`: the other library games, so an entry two games could claim goes to the
/// closest one only, and an entry or a PS3 serial another game shares (a copy of this one) is left alone. Never
/// fails: an unreadable folder lists nothing.
pub async fn updates_dlc_of(
    game: &UpdatesDlcGame,
    emulation_dir: &Path,
    others: &[UpdatesDlcGame],
) -> Vec<UpdatesDlcItem> {
    if console_folder(&game.system_id).is_none() {
        return Vec::new();
    }
    let mut out: Vec<UpdatesDlcItem> = Vec::new();
    if game.system_id == "ps3" {
        let ids: Vec<String> = ps3_title_ids(&game.rom_path, None)
            .await
            .iter()
            .map(|id| id.to_uppercase())
            .collect();
        if ids.is_empty() {
            return Vec::new();
        }
        // A serial another PS3 game of the library has too (two copies of one game) keeps its folders.
        let mut shared: Vec<String> = Vec::new();
        for o in others {
            if o.system_id == "ps3" && o.id != game.id {
                for id in ps3_title_ids(&o.rom_path, None).await {
                    let id = id.to_uppercase();
                    if ids.contains(&id) && !shared.contains(&id) {
                        shared.push(id);
                    }
                }
            }
        }
        let own: Vec<String> = ids.into_iter().filter(|id| !shared.contains(id)).collect();
        if own.is_empty() {
            return Vec::new();
        }
        let game_dir = active_ps3_hdd_dir(emulation_dir)
            .await
            .join("dev_hdd0")
            .join("game");
        let ps3_games: Vec<String> = others
            .iter()
            .chain([game])
            .filter(|g| g.system_id == "ps3")
            .map(|g| path_key(&g.rom_path))
            .collect();
        for e in entries_of(&game_dir).await {
            if !e.is_directory() || e.is_symbolic_link() || !is_ps3_game_folder_of(&e.name, &own) {
                continue;
            }
            let path = game_dir.join(&e.name);
            // A game installed there is a game itself, not an update of one.
            if ps3_games.contains(&path_key(&path)) {
                continue;
            }
            let bytes = size_of(path.clone()).await;
            out.push(UpdatesDlcItem { path, bytes });
        }
        return out;
    }
    let entries = updates_dlc_entries_for(
        game,
        emulation_dir,
        others,
        UpdatesDlcEntriesForOptions {
            purpose: Some(UpdatesDlcPurpose::Delete),
        },
    )
    .await;
    for e in entries {
        let bytes = size_of(e.path.clone()).await;
        out.push(UpdatesDlcItem {
            path: e.path,
            bytes,
        });
    }
    out
}

/// The names a game is matched by (its ROM's file or folder name first, then its titles), and its title ids.
async fn names_of(game: &UpdatesDlcGame) -> Matchable {
    let rom_path = game.rom_path.to_string_lossy();
    let mut names = vec![node_basename(&rom_path).to_string()];
    for t in game.titles.as_deref().unwrap_or(&[]) {
        if !t.is_empty() && !names.contains(t) {
            names.push(t.clone());
        }
    }
    let mut ids: Vec<String> = Vec::new();
    let mut add = |id: String| {
        if !ids.contains(&id) {
            ids.push(id);
        }
    };
    for id in game.ids.as_deref().unwrap_or(&[]) {
        add(id.to_uppercase());
    }
    if let Some(id_of) = id_reader_of(&game.system_id) {
        if let Some(own) = id_of(&names[0]) {
            add(own);
        }
        // Its folder's name ("Zelda TotK [0100F2C0115B6000]\game.xci"): a Switch id anywhere in it, an Xbox 360 id
        // only as the whole name (a folder's other 8-digit tags are not ids).
        let parent = game
            .rom_path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let folder = node_basename(&parent);
        if let Some(in_folder) = id_of(folder) {
            if game.system_id == "switch" || in_folder == folder.to_uppercase() {
                add(in_folder);
            }
        }
    }
    Matchable {
        names,
        is_file: is_file(&game.rom_path).await,
        ids,
    }
}

/// How deep plain organizing subfolders (Switch\Updates\Part 1) are looked into.
const MAX_FOLDER_DEPTH: usize = 3;
/// At most this many names are looked at in one console folder (a stray huge tree is not walked whole).
const MAX_LISTED: usize = 20_000;

/// PlayOut's own copies in progress or set aside, and half-downloaded files: never matched or sent.
/// JS: /\.(playout-(new|old(-\d+)?|part)|part)$/i
static IN_PROGRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\.(?:(?i-u:playout)-(?:(?i-u:new)|(?i-u:old)(?:-[0-9]+)?|(?i-u:part))|(?i-u:part))$",
    )
    .expect("in progress regex")
});

/// What the entries are listed for (`updates_dlc_entries_for`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UpdatesDlcPurpose {
    /// A host's download: every match, and each copy of one game gets the entries of its title id.
    #[serde(rename = "send")]
    Send,
    /// "Delete from this PC": exact matches only, and none another copy of the game shares.
    #[serde(rename = "delete")]
    Delete,
}

impl UpdatesDlcPurpose {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::Delete => "delete",
        }
    }
}

impl FromStr for UpdatesDlcPurpose {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "send" => Ok(Self::Send),
            "delete" => Ok(Self::Delete),
            other => Err(anyhow::anyhow!("unknown updates and DLC purpose: {other}")),
        }
    }
}

/// The options of `updates_dlc_entries_for` (`purpose`: 'send' when left out).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UpdatesDlcEntriesForOptions {
    pub purpose: Option<UpdatesDlcPurpose>,
}

/// The walk of one console folder for one game.
struct EntryWalk<'a> {
    system_id: &'a str,
    this: &'a Matchable,
    rivals: &'a [Matchable],
    id_of: Option<IdReader>,
    purpose: UpdatesDlcPurpose,
    listed: usize,
    out: Vec<UpdatesDlcEntry>,
}

impl EntryWalk<'_> {
    fn walk<'s>(
        &'s mut self,
        dir: PathBuf,
        rel: String,
        list: Vec<Dirent>,
        depth: usize,
    ) -> BoxFuture<'s, ()> {
        Box::pin(async move {
            for e in &list {
                self.listed += 1;
                if self.listed > MAX_LISTED {
                    return;
                }
                if e.is_symbolic_link() || IN_PROGRESS.is_match(&e.name) {
                    continue;
                }
                if !e.is_file() && !e.is_directory() {
                    continue;
                }
                let entry = Named {
                    name: &e.name,
                    is_file: e.is_file(),
                };
                let name = if rel.is_empty() {
                    e.name.clone()
                } else {
                    format!("{rel}/{}", e.name)
                };
                let mine = match_score(self.system_id, self.this, entry);
                let theirs: Vec<u32> = self
                    .rivals
                    .iter()
                    .map(|r| match_score(self.system_id, r, entry))
                    .collect();
                if mine == 0 {
                    // A folder that names no game and carries no title id: an organizing folder, looked into.
                    if e.is_directory()
                        && depth < MAX_FOLDER_DEPTH
                        && !self.id_of.is_some_and(|id_of| id_of(&e.name).is_some())
                        && theirs.iter().all(|&s| s == 0)
                    {
                        let path = dir.join(&e.name);
                        let inner = entries_of(&path).await;
                        self.walk(path, name, inner, depth + 1).await;
                    }
                    continue;
                }
                if self.purpose == UpdatesDlcPurpose::Delete && mine < EXACT_MATCH {
                    continue;
                }
                // Another game that matches as well or better keeps it out (never deleted or sent with the wrong
                // game), except another copy of this game (the same title id) when sending: each copy gets it.
                let purpose = self.purpose;
                let same_game = |s: u32| -> bool {
                    purpose == UpdatesDlcPurpose::Send && mine == ID_MATCH && s == ID_MATCH
                };
                if theirs.iter().any(|&s| s >= mine && !same_game(s)) {
                    continue;
                }
                self.out.push(UpdatesDlcEntry {
                    path: dir.join(&e.name),
                    name,
                    is_file: entry.is_file,
                });
            }
        })
    }
}

/// The entries of Updates and DLC\Switch or \Xbox360 (files or folders) that belong to a Switch or Xbox 360 `game`
/// (see the top of this file); empty for other systems. A subfolder that names no game and has no title id (an
/// organizing folder: "Updates", "DLC", "Part 1") is looked into, MAX_FOLDER_DEPTH levels deep. `others`: the other
/// library games of the system, so an entry two games could claim goes to the closest one only, and to none on a tie,
/// except copies of one game (the same title id): `purpose` 'send' gives it to each, 'delete' to none (the other copy
/// still needs it). 'delete' also takes only exact matches (EXACT_MATCH). Never fails: an unreadable folder lists
/// nothing.
pub async fn updates_dlc_entries_for(
    game: &UpdatesDlcGame,
    emulation_dir: &Path,
    others: &[UpdatesDlcGame],
    options: UpdatesDlcEntriesForOptions,
) -> Vec<UpdatesDlcEntry> {
    let Some(folder) = console_folder(&game.system_id) else {
        return Vec::new();
    };
    if game.system_id == "ps3" {
        return Vec::new();
    }
    let purpose = options.purpose.unwrap_or(UpdatesDlcPurpose::Send);
    let root = updates_dlc_dir(emulation_dir).join(folder);
    let top = entries_of(&root).await;
    if top.is_empty() {
        return Vec::new();
    }
    let this = names_of(game).await;
    let mut rivals: Vec<Matchable> = Vec::new();
    for o in others {
        if o.system_id == game.system_id && o.id != game.id {
            rivals.push(names_of(o).await);
        }
    }
    let mut walk = EntryWalk {
        system_id: &game.system_id,
        this: &this,
        rivals: &rivals,
        id_of: id_reader_of(&game.system_id),
        purpose,
        listed: 0,
        out: Vec::new(),
    };
    walk.walk(root, String::new(), top, 0).await;
    walk.out
}

/// The name a game's Switch / Xbox 360 updates and DLC carry in a host's download list ('Updates and DLC/Switch/...'):
/// the client puts them in its own Emulation\Updates and DLC. (A PS3 game's go as 'PS3 HDD/...', ps3_hdd.rs.)
pub const UPDATES_DLC_AREA: &str = "Updates and DLC";

/// The console folders whose entries travel with a game (PS3's dev_hdd0 has its own area).
const TRANSFER_FOLDERS: &[&str] = &["switch", "xbox360"];

/// The paths a download may carry in Updates and DLC, as segments below it: Switch/<entry>[/...] or
/// Xbox360/<entry>[/...]. Anything else (the PS3 HDD, a file at the top) is refused on both PCs.
pub fn is_updates_dlc_transfer_path<S: AsRef<str>>(segments: &[S]) -> bool {
    segments.len() >= 2
        && TRANSFER_FOLDERS.contains(&segments[0].as_ref().to_lowercase().as_str())
        && segments.iter().all(|s| !s.as_ref().is_empty())
}

/// One file of a game's Switch / Xbox 360 updates and DLC to send with it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UpdatesDlcFile {
    /// Below Updates and DLC, '/'-separated ('Switch/Game [Update].nsp', 'Xbox360/4D5307E6/000B0000/TU.bin').
    pub path: String,
    pub size: u64,
    /// Last modified (ms): a newer copy already on the client is kept.
    pub mtime_ms: i64,
}

/// More than any game's updates and DLC hold: an entry that would go past it is left out whole, with a warning.
const MAX_TRANSFER_FILES: usize = 50_000;

/// The files of one entry as they are gathered (`add` in the TS).
struct EntryFiles {
    own: Vec<UpdatesDlcFile>,
    over: bool,
    /// The files of the entries before this one.
    before: usize,
    max_files: usize,
}

impl EntryFiles {
    fn add<'s>(&'s mut self, abs: PathBuf, rel: String) -> BoxFuture<'s, ()> {
        Box::pin(async move {
            if self.over {
                return;
            }
            let Ok(st) = tokio::fs::symlink_metadata(&abs).await else {
                return;
            };
            if st.is_symbolic_link() {
                return;
            }
            if st.is_file() {
                if self.before + self.own.len() >= self.max_files {
                    self.over = true;
                } else {
                    self.own.push(UpdatesDlcFile {
                        path: rel,
                        size: st.len(),
                        mtime_ms: mtime_ms_floor(&st),
                    });
                }
                return;
            }
            if !st.is_directory() {
                return;
            }
            for c in entries_of(&abs).await {
                // A half-downloaded file (<name>.part, <name>.t<time>.part: rom_transfer.rs) is not one to send.
                if IN_PROGRESS.is_match(&c.name) {
                    continue;
                }
                self.add(abs.join(&c.name), format!("{rel}/{}", c.name))
                    .await;
            }
        })
    }
}

/// The files of a Switch or Xbox 360 game's updates and DLC (`updates_dlc_entries_for`), whole folders included, for
/// a host to send with the game. Links are never followed; PlayOut's own copies in progress are left out. An entry
/// whose files would go past `max_files` (MAX_TRANSFER_FILES when None) is left out whole (never half a folder), and
/// `warn` says so.
pub async fn updates_dlc_files(
    game: &UpdatesDlcGame,
    emulation_dir: &Path,
    others: &[UpdatesDlcGame],
    warn: Option<&(dyn Fn(&str) + Send + Sync)>,
    max_files: Option<usize>,
) -> Vec<UpdatesDlcFile> {
    let max_files = max_files.unwrap_or(MAX_TRANSFER_FILES);
    let mut files: Vec<UpdatesDlcFile> = Vec::new();
    let Some(folder) = console_folder(&game.system_id) else {
        return files;
    };
    let entries = updates_dlc_entries_for(
        game,
        emulation_dir,
        others,
        UpdatesDlcEntriesForOptions::default(),
    )
    .await;
    for e in entries {
        let mut gathered = EntryFiles {
            own: Vec::new(),
            over: false,
            before: files.len(),
            max_files,
        };
        gathered
            .add(e.path.clone(), format!("{folder}/{}", e.name))
            .await;
        if gathered.over {
            if let Some(warn) = warn {
                warn(&format!(
                    "{folder}/{} has too many files (over {max_files} in all): left out",
                    e.name
                ));
            }
            continue;
        }
        files.extend(gathered.own);
    }
    files
}
