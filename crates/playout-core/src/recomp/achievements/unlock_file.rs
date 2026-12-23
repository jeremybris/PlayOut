//! The unlock file a ReXGlue-built Xbox 360 recompilation keeps itself, read the way the runtime writes and reads it
//! (ReXGlue, BSD-3-Clause: achievement_manager.cpp): <user_root>\achievements\<TITLE ID>.toml, one
//! [unlocked.<decimal id>] table per unlocked achievement holding the Windows FILETIME it was unlocked at, or (older
//! files, which the runtime migrates) one `unlocked = [ids]` list without times. PlayOut only reads it.
//! user_root is each recompilation's own setting, so the file is looked for: under the folder the catalog names as
//! the game's user data, under the recompilation's save folders, then as any achievements\<TITLE ID>.toml below its
//! install folder or the user's usual data folders.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{DateTime, SecondsFormat};
use indexmap::IndexMap;
use regex::Regex;

use super::fsx;
use crate::util::fs::Dirent;
use crate::util::text::js_trim;

/// Unlocked achievement id -> when (ISO time), or `None` when the file does not say. In the file's order.
pub type Unlocks = IndexMap<i64, Option<String>>;

/// An unlock file bigger than this is not read (a real one is a few kilobytes).
pub const MAX_UNLOCK_FILE: u64 = 1024 * 1024;

/// 100 ns intervals between 1601-01-01 (FILETIME's start) and 1970-01-01, in milliseconds.
const FILETIME_EPOCH_MS: i128 = 11_644_473_600_000;
/// Times after this are not real (a corrupt value): 3000-01-01T00:00:00Z.
const LATEST_MS: i128 = 32_503_680_000_000;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

static DECIMAL: LazyLock<Regex> = LazyLock::new(|| re(r"^\+?[0-9]+$"));
static HEX: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^0x[0-9a-f]+$"));
static KEY_ID: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9]+$"));
static LINE_BREAK: LazyLock<Regex> = LazyLock::new(|| re(r"\r?\n"));
// JS `\s` also takes the BOM; JS `.` is any character but a line terminator.
static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^\[[\s\x{FEFF}]*unlocked[\s\x{FEFF}]*\.[\s\x{FEFF}]*([^\]]+?)[\s\x{FEFF}]*\]$")
});
static KEY_VALUE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([^=]+?)[\s\x{FEFF}]*=[\s\x{FEFF}]*([^\n\r\x{2028}\x{2029}]*)$"));
static HEX_TOML: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^[0-9a-f]{8}\.toml$"));

/// A Windows FILETIME (100 ns intervals since 1601) as an ISO time; `None` for 0 or an impossible value.
pub fn filetime_to_iso(filetime: i128) -> Option<String> {
    if filetime <= 0 {
        return None;
    }
    let ms = filetime / 10_000 - FILETIME_EPOCH_MS;
    if ms <= 0 || ms > LATEST_MS {
        return None;
    }
    DateTime::from_timestamp_millis(ms as i64)
        .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// A TOML integer value (decimal or 0x hex, underscores allowed), else `None`. (The TypeScript's bigint: a value
/// past what fits here is the largest that does, which is past every limit it is compared with.)
fn toml_int(text: &str) -> Option<i128> {
    let s = js_trim(text).replace('_', "");
    if DECIMAL.is_match(&s) {
        return Some(s.replacen('+', "", 1).parse::<i128>().unwrap_or(i128::MAX));
    }
    if HEX.is_match(&s) {
        return Some(i128::from_str_radix(&s[2..], 16).unwrap_or(i128::MAX));
    }
    None
}

/// A usable achievement id (1 to 2^32 - 1); `None` otherwise.
fn id_from(n: Option<i128>) -> Option<i64> {
    n.filter(|n| *n > 0 && *n <= 0xffff_ffff).map(|n| n as i64)
}

/// An [unlocked.<id>] key: a decimal id, as the runtime writes and reads it; `None` otherwise.
fn key_id(key: &str) -> Option<i64> {
    let k = js_trim(key);
    if KEY_ID.is_match(k) {
        id_from(Some(k.parse::<i128>().unwrap_or(i128::MAX)))
    } else {
        None
    }
}

/// A line without its comment (a # outside quotes).
fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    for (i, c) in line.char_indices() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
        } else if c == '#' {
            return &line[..i];
        }
    }
    line
}

fn add(out: &mut Unlocks, id: Option<i64>, filetime: Option<i128>) {
    let Some(id) = id else {
        return;
    };
    let iso = filetime.and_then(filetime_to_iso);
    let known = out.get(&id);
    if known.is_none() || (iso.is_some() && known.is_some_and(|at| at.is_none())) {
        out.insert(id, iso);
    }
}

fn read_list(out: &mut Unlocks, value: &str) {
    let open = value.find('[').map_or(0, |at| at + 1);
    let close = value.find(']').unwrap_or(0);
    // JS `slice(start, end)`: empty when the end is not after the start.
    let inner = if close > open {
        &value[open..close]
    } else {
        ""
    };
    for item in inner.split(',') {
        if js_trim(item).is_empty() {
            continue;
        }
        add(out, id_from(toml_int(item)), None);
    }
}

/// The unlocks in an unlock file's text. Anything it does not understand is skipped (a broken line, a zero or
/// non-decimal id, a missing or impossible time), so a damaged file still gives what it can.
pub fn parse_unlock_file(text: &str) -> Unlocks {
    let mut out: Unlocks = IndexMap::new();
    // The [unlocked.<id>] table the lines belong to, or None for any other.
    let mut current: Option<i64> = None;
    // An `unlocked = [` list still open across lines.
    let mut list: Option<String> = None;
    // Whether a table header has been seen (the older list is a top-level key).
    let mut in_table = false;
    for raw in LINE_BREAK.split(text) {
        let line = js_trim(strip_comment(raw));
        if let Some(open) = list.as_mut() {
            open.push(' ');
            open.push_str(line);
            if line.contains(']') {
                let whole = list.take().unwrap_or_default();
                read_list(&mut out, &whole);
            }
            continue;
        }
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            in_table = true;
            current = HEADER.captures(line).and_then(|header| key_id(&header[1]));
            if current.is_some() {
                add(&mut out, current, None);
            }
            continue;
        }
        let Some(kv) = KEY_VALUE.captures(line) else {
            continue;
        };
        let key = js_trim(&kv[1]);
        let value = js_trim(&kv[2]);
        if current.is_some() {
            if key == "filetime" {
                add(&mut out, current, toml_int(value));
            }
        } else if !in_table && key == "unlocked" && value.starts_with('[') {
            if value.contains(']') {
                read_list(&mut out, value);
            } else {
                list = Some(value.to_string());
            }
        }
    }
    out
}

/// Where to look for a recompilation's unlock file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnlockLookup {
    /// The game's title id (8 hex digits, upper case): the file is named after it.
    pub title_id: Option<String>,
    /// The game's user data folder the catalog names (expanded, already checked as a safe place to look).
    pub catalog_folder: Option<PathBuf>,
    /// The recompilation's save folders (expanded).
    pub save_folders: Vec<PathBuf>,
    pub install: PathBuf,
    /// User folders searched two levels down (AppData, Saved Games, Documents...).
    pub roots: Vec<PathBuf>,
}

/// The install folder is searched this deep, the user folders `ROOT_DEPTH` deep, at most `MAX_DIRS` folders each.
const INSTALL_DEPTH: usize = 3;
const ROOT_DEPTH: usize = 2;
const MAX_DIRS: usize = 4000;

async fn is_file(path: &Path) -> bool {
    fsx::stat(path).await.is_some_and(|info| info.is_file())
}

async fn dirents(dir: &Path) -> Vec<Dirent> {
    fsx::read_dir(dir).await
}

/// The one unlock file in `<user_root>\achievements` when there is exactly one; else `None`.
async fn lone_file(user_root: &Path) -> Option<PathBuf> {
    let dir = user_root.join("achievements");
    let files: Vec<Dirent> = dirents(&dir)
        .await
        .into_iter()
        .filter(|e| e.is_file() && HEX_TOML.is_match(&e.name))
        .collect();
    match files.as_slice() {
        [only] => Some(dir.join(&only.name)),
        _ => None,
    }
}

/// An `achievements\<file>` under `root`, at most `depth` folders down (breadth first).
async fn search_down(root: &Path, file: &str, depth: usize) -> Option<PathBuf> {
    let mut level: Vec<PathBuf> = vec![root.to_path_buf()];
    let mut visited = 0usize;
    let mut d = 0usize;
    while d <= depth && !level.is_empty() {
        let mut next: Vec<PathBuf> = Vec::new();
        for dir in &level {
            visited += 1;
            if visited > MAX_DIRS {
                return None;
            }
            for e in dirents(dir).await {
                if !e.is_directory() {
                    continue;
                }
                let sub = dir.join(&e.name);
                if e.name.to_lowercase() == "achievements" && is_file(&sub.join(file)).await {
                    return Some(sub.join(file));
                }
                next.push(sub);
            }
        }
        level = next;
        d += 1;
    }
    None
}

/// Find a recompilation's unlock file, <user_root>\achievements\<TITLE ID>.toml: with the catalog's folder or a save
/// folder as user_root, else the first one below its install folder, then below the user folders. Without a title
/// id, only a lone unlock file under the catalog's folder. `None` when there is none (yet: it appears after the
/// first unlock).
pub async fn locate_unlock_file(l: &UnlockLookup) -> Option<PathBuf> {
    let Some(title_id) = l.title_id.as_deref().filter(|id| !id.is_empty()) else {
        return match &l.catalog_folder {
            Some(folder) => lone_file(folder).await,
            None => None,
        };
    };
    let file = format!("{title_id}.toml");
    for user_root in l.catalog_folder.iter().chain(l.save_folders.iter()) {
        let path = user_root.join("achievements").join(&file);
        if is_file(&path).await {
            return Some(path);
        }
    }
    if let Some(in_install) = search_down(&l.install, &file, INSTALL_DEPTH).await {
        return Some(in_install);
    }
    for root in &l.roots {
        if let Some(hit) = search_down(root, &file, ROOT_DEPTH).await {
            return Some(hit);
        }
    }
    None
}

/// Read and parse an unlock file; `None` when it cannot be read or is too big to be one.
pub async fn read_unlock_file(path: impl AsRef<Path>) -> Option<Unlocks> {
    let path = path.as_ref();
    let info = fsx::stat(path).await?;
    if !info.is_file() || info.len() > MAX_UNLOCK_FILE {
        return None;
    }
    let text = fsx::read_text(path).await?;
    Some(parse_unlock_file(&text))
}
