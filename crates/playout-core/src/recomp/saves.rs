// Where a recompilation keeps its saves: documented save folders (the developer's recomplauncher.json, the catalog)
// written as portable templates ({local}/Zelda64Recompiled/saves), expanded on this PC, and — when nobody documents
// them — searched for in the usual save places (find_save_folders), or found by watching which files a play session
// changes (RecompLauncher's watch_start / watch_end, reimplemented).
// The resolved folders are what cloud.rs copies to and from the Emulation folder, so everything here errs on the side
// of a narrower folder: a save root is never a drive, the user's profile, a known folder itself, or the install
// folder.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashSet};
use std::io;
use std::path::{Path, PathBuf, MAIN_SEPARATOR_STR};
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::{Captures, Regex};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use playout_shared::recomp::{InstalledRecomp, RecompEntry, RecompSaveSource};
use playout_shared::translate_vars;

use crate::i18n::t_main;
use crate::util::fs::{error_code, StatsExt};
use crate::util::paths::{is_inside, normalize_path, resolve, KnownFolders};

/// What a template is expanded against on this PC.
#[derive(Debug, Clone, PartialEq)]
pub struct SaveContext {
    /// The recompilation's install folder ({install}, relative paths, "<game folder>").
    pub install: PathBuf,
    pub folders: KnownFolders,
    /// The user's Documents folder when known (it may be redirected to OneDrive); else <profile>\Documents.
    pub documents: Option<PathBuf>,
}

/// A file bigger than this is not a save (RecompLauncher's MAX_FILE).
pub const MAX_SAVE_FILE: u64 = 64 * 1024 * 1024;
/// A .bin bigger than this is a disc image track, not a save (Xbox and many ports keep saves in small .bin files).
pub const MAX_BIN_SAVE: u64 = 16 * 1024 * 1024;
/// Snapshot limits around a play session.
pub const SNAPSHOT_MAX_FILES: usize = 20_000;
pub const SNAPSHOT_MAX_DEPTH: usize = 6;
/// hash_saves refuses save folders with more files than this (the folder is surely not just saves).
pub const MAX_SAVE_FILES: usize = 20_000;

// The `i` patterns ignore case for ASCII only (`(?i-u:...)`), as a JS `/i` without `u` does: Unicode folding would also
// take "ſ" (U+017F) for an "s" and the Kelvin sign for a "k".
fn re(pattern: &str) -> Regex {
    // Only ever called with the constant patterns of this file.
    Regex::new(pattern).expect("constant pattern")
}

// ---------------------------------------------------------------------------------------------------------------
// Text helpers (the TypeScript works on path strings)

fn text(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// JS `string.length`: UTF-16 code units.
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JS `string.slice(n)`: from the n-th UTF-16 code unit on.
fn slice_utf16_from(s: &str, n: usize) -> String {
    if s.is_ascii() {
        return s.get(n..).unwrap_or("").to_string();
    }
    let units: Vec<u16> = s.encode_utf16().skip(n).collect();
    String::from_utf16_lossy(&units)
}

/// JS string order (`<`, `sort()` compare UTF-16 code units).
fn js_compare(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// JS `String.prototype.trim`: white space, line ends and the byte order mark (not U+0085, which Rust counts too).
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}')
}

static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| re(r"[\\/]+"));

/// Node's `path.basename` (Windows rules: both separators).
fn basename(p: &str) -> &str {
    let p = p.trim_end_matches(['\\', '/']);
    match p.rfind(['\\', '/']) {
        Some(at) => &p[at + 1..],
        None => p,
    }
}

/// Node's `path.extname`: from the last dot of the name on ('' when it has none, or only a leading one).
fn extname(p: &str) -> &str {
    let name = basename(p);
    if name == ".." {
        return "";
    }
    match name.rfind('.') {
        Some(at) if at > 0 => &name[at..],
        _ => "",
    }
}

/// Node's `path.isAbsolute`: on Windows a path that starts with a separator or a drive and a separator (`C:x` is
/// relative to drive C's current folder).
fn is_absolute(p: &str) -> bool {
    if cfg!(windows) {
        let b = p.as_bytes();
        match b.first() {
            Some(b'\\' | b'/') => true,
            Some(c) if c.is_ascii_alphabetic() => {
                b.len() > 2 && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
            }
            _ => false,
        }
    } else {
        p.starts_with('/')
    }
}

fn documents_of(folders: &KnownFolders, documents: Option<&PathBuf>) -> PathBuf {
    match documents {
        Some(documents) => documents.clone(),
        None => folders.user_profile.join("Documents"),
    }
}

fn ctx_documents(ctx: &SaveContext) -> PathBuf {
    documents_of(&ctx.folders, ctx.documents.as_ref())
}

/// {placeholder} → folder. Order matters only for to_save_template ties, which pick the longest base anyway.
fn placeholders(ctx: &SaveContext) -> Vec<(&'static str, PathBuf)> {
    let f = &ctx.folders;
    vec![
        ("{install}", ctx.install.clone()),
        ("{local}", f.local_app_data.clone()),
        ("{config}", f.app_data.clone()),
        ("{roaming}", f.app_data.clone()),
        (
            "{locallow}",
            f.user_profile.join("AppData").join("LocalLow"),
        ),
        ("{documents}", ctx_documents(ctx)),
        ("{savedgames}", f.user_profile.join("Saved Games")),
        ("{home}", f.user_profile.clone()),
    ]
}

/// %VAR% → folder (only the folders a save can sensibly live under; anything else makes the template unusable).
fn env_var(ctx: &SaveContext, name: &str) -> Option<String> {
    let f = &ctx.folders;
    Some(match name {
        "APPDATA" => text(&f.app_data),
        "LOCALAPPDATA" => text(&f.local_app_data),
        "USERPROFILE" | "HOME" | "HOMEPATH" => text(&f.user_profile),
        "DOCUMENTS" | "MYDOCUMENTS" => text(&ctx_documents(ctx)),
        "PROGRAMDATA" => text(&f.program_data),
        "PUBLIC" => text(&f.public_dir),
        "USERNAME" => basename(&text(&f.user_profile)).to_string(),
        _ => return None,
    })
}

/// Stands for {install} while a template is expanded.
const INSTALL: &str = "\u{0}install\u{0}";
static WINDOWS_ABSOLUTE: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-zA-Z]:[\\/]"));
static UNC: LazyLock<Regex> = LazyLock::new(|| re(r"^\\\\[^\\]+\\[^\\]+"));

static ANGLE_BRACKETS: LazyLock<Regex> = LazyLock::new(|| re(r"<([^<>]+)>"));
static INSTALL_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^(game|install|installation|exe|executable|program|app|application|recomp)[ _-]?(folder|dir|directory|path|location)?$",
    )
});
static USER_WORDS: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(user ?name|user|your user ?name|windows user ?name)$"));
static BRACE_PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| re(r"\{([A-Za-z]+)\}"));
static PERCENT_VAR: LazyLock<Regex> = LazyLock::new(|| re(r"%([^%\\/]+)%"));
static DOLLAR_VAR: LazyLock<Regex> = LazyLock::new(|| re(r"\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?"));
static WILDCARD: LazyLock<Regex> = LazyLock::new(|| re(r"[*?]"));

/// A save-path template (or a path copied out of a README) as a real folder on this PC, or None when it is prose,
/// uses a variable PlayOut does not know, points outside the install through "..", or is a Linux/macOS path.
/// Understands %APPDATA% %LOCALAPPDATA% %USERPROFILE% %HOME% %DOCUMENTS%, $HOME, ~, {install} {local} {config}
/// {documents} {home} {savedgames} {locallow}, "<game folder>" (and similar) = the install, "<username>", leading
/// "Documents/" or "AppData/" (the user's), and relative paths (inside the install). A trailing wildcard part
/// ("{install}/save/*.sav") is dropped: the folder is what is synced.
pub fn expand_save_template(t: &str, ctx: &SaveContext) -> Option<PathBuf> {
    let mut s: String = js_trim(t).trim_matches(['"', '\'', '`']).to_string();
    if s.is_empty() || utf16_len(&s) > 400 || s.contains(['\r', '\n']) {
        return None;
    }
    let user_name = basename(&text(&ctx.folders.user_profile)).to_string();
    let profile = text(&ctx.folders.user_profile);

    // <game folder>, <install dir>, <exe folder>... = the install; <username> = the user's name; anything else in
    // angle brackets is a placeholder PlayOut cannot fill.
    s = ANGLE_BRACKETS
        .replace_all(&s, |m: &Captures<'_>| -> String {
            let k = js_trim(&m[1]).to_lowercase();
            if INSTALL_WORDS.is_match(&k) {
                return INSTALL.to_string();
            }
            if USER_WORDS.is_match(&k) {
                return user_name.clone();
            }
            m[0].to_string()
        })
        .into_owned();
    if s.contains(['<', '>']) {
        return None;
    }

    // PORT-NOTE: on Windows nothing changes. Elsewhere the known folders are native paths ("/home/ann/.local/share"),
    // which the Windows-only original would refuse below as "a Unix path": a template that starts with a placeholder,
    // a variable or "~" is let through there, so the documented templates work on a native Linux build too.
    let rooted_by_known = s.starts_with(['{', '%', '$', '~']);

    // Template placeholders (case-insensitive).
    let mut unknown = false;
    let known = placeholders(ctx);
    s = BRACE_PLACEHOLDER
        .replace_all(&s, |m: &Captures<'_>| -> String {
            let wanted = format!("{{{}}}", m[1].to_lowercase());
            match known.iter().find(|(p, _)| *p == wanted) {
                None => {
                    unknown = true;
                    m[0].to_string()
                }
                Some((p, _)) if *p == "{install}" => INSTALL.to_string(),
                Some((_, folder)) => text(folder),
            }
        })
        .into_owned();
    if unknown {
        return None;
    }

    // %VAR% and $HOME / ${HOME}; any other variable is unresolvable.
    s = PERCENT_VAR
        .replace_all(&s, |m: &Captures<'_>| -> String {
            match env_var(ctx, &m[1].to_uppercase()) {
                Some(v) => v,
                None => {
                    unknown = true;
                    m[0].to_string()
                }
            }
        })
        .into_owned();
    s = DOLLAR_VAR
        .replace_all(&s, |m: &Captures<'_>| -> String {
            let name = m[1].to_uppercase();
            if name == "HOME" || name == "USERPROFILE" {
                return profile.clone();
            }
            unknown = true;
            m[0].to_string()
        })
        .into_owned();
    if unknown || s.contains('%') {
        return None;
    }

    if s.starts_with('~') {
        // /^~([\\/]|$)/
        if !matches!(s[1..].chars().next(), None | Some('\\' | '/')) {
            return None;
        }
        s = format!("{profile}{}", &s[1..]);
    }

    // Wildcards: keep the folder before the first wildcard part.
    {
        let parts: Vec<&str> = SEPARATORS.split(&s).collect();
        match parts.iter().position(|p| WILDCARD.is_match(p)) {
            Some(0) => return None,
            // PORT-NOTE: joined with the platform's separator ('\\' in the Windows-only original).
            Some(wild) => s = parts[..wild].join(MAIN_SEPARATOR_STR),
            None => {}
        }
    }

    if s.contains(['"', '|']) {
        return None;
    }
    // Prose ("in the same folder as the game", "Saves are kept next to the exe"): a part of 4+ words.
    if SEPARATORS
        .split(&s)
        .any(|p| p.split_whitespace().count() >= 4)
    {
        return None;
    }

    let out: PathBuf;
    if let Some(at) = s.find(INSTALL) {
        // The install placeholder only makes sense at the start, once.
        if at != 0 || s[1..].contains(INSTALL) {
            return None;
        }
        let rest = s[INSTALL.len()..].trim_start_matches(['\\', '/']);
        out = if rest.is_empty() {
            resolve(&ctx.install)
        } else {
            resolve(ctx.install.join(rest))
        };
        if !is_inside(&ctx.install, &out) {
            return None;
        }
    } else if WINDOWS_ABSOLUTE.is_match(&s) || UNC.is_match(&s) {
        out = resolve(&s);
    } else if s.starts_with('/') || s.starts_with('\\') {
        if cfg!(windows) || !rooted_by_known || !is_absolute(&s) {
            // A Unix path (or a rooted path with no drive): not a Windows save folder.
            return None;
        }
        out = resolve(&s);
    } else {
        let mut parts = SEPARATORS.split(&s);
        let first = parts.next().unwrap_or("");
        let head = first.to_lowercase();
        if head == "documents" || head == "my documents" {
            let mut path = ctx_documents(ctx);
            for part in parts {
                path.push(part);
            }
            out = resolve(path);
        } else if head == "appdata" || head == "saved games" {
            out = resolve(ctx.folders.user_profile.join(&s));
        } else {
            out = resolve(ctx.install.join(&s));
            if !is_inside(&ctx.install, &out) {
                return None;
            }
        }
    }
    let as_text = text(&out);
    let trimmed = as_text.trim_end_matches(['\\', '/']);
    Some(if trimmed.is_empty() {
        out
    } else {
        PathBuf::from(trimmed)
    })
}

/// A real path as a portable template (the inverse of expand_save_template): the longest known base it is inside
/// wins, so an install under AppData becomes {install}/..., not {config}/PlayOut/....
pub fn to_save_template(real_path: impl AsRef<Path>, ctx: &SaveContext) -> String {
    let p = resolve(real_path.as_ref());
    let p_text = text(&p);
    let mut best: Option<(&'static str, PathBuf)> = None;
    for (name, base) in placeholders(ctx) {
        if name == "{roaming}" {
            continue;
        }
        if base.as_os_str().is_empty() || !is_inside(&base, &p) {
            continue;
        }
        let longer = match &best {
            None => true,
            Some((_, best_base)) => {
                utf16_len(&normalize_path(&base)) > utf16_len(&normalize_path(best_base))
            }
        };
        if longer {
            best = Some((name, base));
        }
    }
    let Some((name, base)) = best else {
        return p_text.replace('\\', "/");
    };
    let rest = slice_utf16_from(&p_text, utf16_len(&text(&resolve(&base))));
    let rest = rest.trim_start_matches(['\\', '/']).replace('\\', "/");
    if rest.is_empty() {
        name.to_string()
    } else {
        format!("{name}/{rest}")
    }
}

/// Whether a folder may be used as a save root (synced, and on restore cleaned of files the copy does not have).
/// Refuses drive roots, the install folder itself and anything above it, the known folders themselves (AppData,
/// Documents, the profile, Program Files...) and anything above them.
pub fn is_safe_save_root(path: impl AsRef<Path>, ctx: &SaveContext) -> bool {
    let path = path.as_ref();
    if !is_absolute(&text(path)) {
        return false;
    }
    let p = resolve(path);
    // `dirname(p) === p`: a root.
    if p.parent().is_none() {
        return false;
    }
    let f = &ctx.folders;
    let docs = ctx_documents(ctx);
    let guarded: [PathBuf; 13] = [
        ctx.install.clone(),
        f.user_profile.clone(),
        f.app_data.clone(),
        f.local_app_data.clone(),
        f.user_profile.join("AppData"),
        f.user_profile.join("AppData").join("LocalLow"),
        f.user_profile.join("Saved Games"),
        docs.join("My Games"),
        docs,
        f.program_data.clone(),
        f.program_files.clone(),
        f.program_files_x86.clone(),
        f.public_dir.clone(),
    ];
    !guarded
        .iter()
        .any(|g| !g.as_os_str().is_empty() && is_inside(&p, g))
}

/// First folder names under AppData / Documents that hold other programs' data (browsers, Windows, PlayOut's own
/// settings and secrets), never a game's saves a catalog or developer file may point at.
const UNTRUSTED_DENY_FIRST: &[&str] = &[
    "microsoft",
    "packages",
    "programs",
    "temp",
    "windowspowershell",
    "powershell",
    "google",
    "mozilla",
    "bravesoftware",
    "opera software",
    "vivaldi",
    "nvidia",
    "playout",
    "discord",
    "steam",
];

static START_MENU: LazyLock<Regex> = LazyLock::new(|| re(r"^(?i-u:start menu|startup)$"));

/// Whether a save folder named by someone other than the user (the catalog, the developer's recomplauncher.json) is
/// plausible: inside the install, or a named folder below the usual save places — AppData\Roaming, AppData\Local,
/// AppData\LocalLow, Documents (and its My Games), Saved Games — that is not a dot-folder (.ssh, .aws), the Start
/// Menu or another program's data. Anything else (the profile's other folders, C:\Windows, another drive, a UNC
/// path) is refused: the save copy would put it in the Emulation folder and, on another PC, overwrite and clean it.
pub fn is_plausible_save_folder(path: impl AsRef<Path>, ctx: &SaveContext) -> bool {
    let path = path.as_ref();
    if !is_safe_save_root(path, ctx) {
        return false;
    }
    let p = resolve(path);
    if is_inside(&ctx.install, &p) {
        return true;
    }
    let f = &ctx.folders;
    let docs = ctx_documents(ctx);
    let bases: [PathBuf; 6] = [
        f.app_data.clone(),
        f.local_app_data.clone(),
        f.user_profile.join("AppData").join("LocalLow"),
        docs.join("My Games"),
        f.user_profile.join("Saved Games"),
        docs,
    ];
    // The longest base the folder is below (the first of equals, as a stable sort leaves it).
    let mut base: Option<&PathBuf> = None;
    for b in &bases {
        if b.as_os_str().is_empty() || !is_inside(b, &p) || normalize_path(b) == normalize_path(&p)
        {
            continue;
        }
        let longer = match base {
            None => true,
            Some(best) => utf16_len(&normalize_path(b)) > utf16_len(&normalize_path(best)),
        };
        if longer {
            base = Some(b);
        }
    }
    let Some(base) = base else {
        return false;
    };
    let parts = rel_parts(base, &p);
    let Some(first) = parts.first() else {
        return false;
    };
    if UNTRUSTED_DENY_FIRST.contains(&first.to_lowercase().as_str()) {
        return false;
    }
    !parts
        .iter()
        .any(|x| x.starts_with('.') || START_MENU.is_match(x))
}

/// Whether `path` (inside the install) is, or holds, a file the release ships.
fn holds_release_files<I>(path: &Path, install: &Path, release_files: I) -> bool
where
    I: IntoIterator,
    I::Item: AsRef<str>,
{
    let p = resolve(path);
    if !is_inside(install, &p) {
        return false;
    }
    let rel = rel_parts(install, &p).join("/").to_lowercase();
    if rel.is_empty() {
        return true;
    }
    let below = format!("{rel}/");
    for k in release_files {
        let key = k.as_ref().replace('\\', "/").to_lowercase();
        if key == rel || key.starts_with(&below) {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------------------------------------------
// Detection around a play session

/// Words too generic to tell a game's folder from another (RecompLauncher's NOT_NAMES, plus a few more).
const NOT_NAMES: &[&str] = &[
    "recomp",
    "recompiled",
    "recompilation",
    "decomp",
    "decompilation",
    "edition",
    "game",
    "games",
    "the",
    "port",
    "version",
    "windows",
    "release",
    "remastered",
    "launcher",
    "native",
    "project",
    "engine",
    "source",
    "plus",
    "deluxe",
    "collection",
    "classic",
    "definitive",
    "complete",
    "super",
    "legend",
    "world",
    "tools",
    "data",
    "save",
    "saves",
    "config",
    "settings",
    "program",
    "files",
    "microsoft",
    "google",
    "nvidia",
    "playout",
];

/// Folder names never treated as a game's own folder (another program's data).
const NOT_ROOTS: &[&str] = &[
    "recomplauncher",
    "playout",
    "microsoft",
    "packages",
    "temp",
    "google",
    "nvidia",
];

/// Lowercase letters and digits only.
fn squash(lower: &str) -> String {
    lower
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .collect()
}

/// Name tokens of a game: the whole name squashed (≥4 chars) and each word of ≥4 chars not on the stop-list.
pub fn name_tokens<S: AsRef<str>>(names: &[S]) -> Vec<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    for n in names {
        let n = n.as_ref();
        if n.is_empty() {
            continue;
        }
        // Apostrophes join ("Majora's" is one word).
        let lower = n.to_lowercase().replace(['\'', '’'], "");
        let squashed = squash(&lower);
        if squashed.len() >= 4 {
            out.insert(squashed);
        }
        for w in lower.split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit())) {
            if w.len() >= 4 && !NOT_NAMES.contains(&w) {
                out.insert(w.to_string());
            }
        }
    }
    // Sorted: the tokens are ASCII, where byte order is JS's string order.
    out.into_iter().collect()
}

fn name_matches(dir_name: &str, tokens: &[String]) -> bool {
    let n = squash(&dir_name.to_lowercase());
    if n.len() < 4 || NOT_ROOTS.contains(&n.as_str()) {
        return false;
    }
    tokens
        .iter()
        .any(|t| n.contains(t.as_str()) || (n.len() >= 6 && t.contains(n.as_str())))
}

/// Folders not worth walking (big, never saves).
const SKIP_WALK: &[&str] = &[
    "shadercache",
    "shader cache",
    "cache",
    "logs",
    "crashdumps",
    ".git",
    "node_modules",
];

/// One file of a [`SaveSnapshot`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SnapshotFile {
    pub size: u64,
    pub mtime_ms: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SaveSnapshot {
    /// Every file seen (absolute path) with its size and modification time.
    pub files: IndexMap<PathBuf, SnapshotFile>,
    /// The folders walked: the install first, then folders named like the game.
    pub roots: Vec<PathBuf>,
}

#[cfg(test)]
thread_local! {
    /// Test seam (the TS tests mock `fs.readdir`): entries with these names are listed as links, the way Windows
    /// lists OneDrive placeholders.
    pub(super) static LISTED_AS_LINKS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };

    /// Test seam (the TS tests mock `fs.readdir` / `fs.lstat` to fail): listing the folder at one of these paths, or
    /// asking lstat about an entry there that is listed as a link, fails with this error code.
    pub(super) static UNREADABLE: std::cell::RefCell<Vec<(PathBuf, &'static str)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The error the test seam [`UNREADABLE`] gives for `path`.
#[cfg(test)]
fn made_unreadable(path: &Path) -> io::Result<()> {
    let code = UNREADABLE.with(|paths| {
        paths
            .borrow()
            .iter()
            .find(|(unreadable, _)| unreadable == path)
            .map(|(_, code)| *code)
    });
    match code {
        Some(code) => Err(crate::util::fs::io_error_from_code(code)),
        None => Ok(()),
    }
}

/// One entry of a folder listing (`fs.Dirent`): its name, path, and the type the listing gave.
#[derive(Debug, Clone)]
struct Listed {
    name: String,
    path: PathBuf,
    file_type: Option<std::fs::FileType>,
    /// Listed as a link whatever it is (tests).
    as_link: bool,
}

impl Listed {
    /// A link to the listing; an entry whose type the listing could not tell is asked again through lstat as well.
    fn is_symbolic_link(&self) -> bool {
        self.as_link || self.file_type.is_none_or(|t| t.is_symlink())
    }

    fn is_directory(&self) -> bool {
        !self.as_link && self.file_type.is_some_and(|t| t.is_dir())
    }

    fn is_file(&self) -> bool {
        !self.as_link && self.file_type.is_some_and(|t| t.is_file())
    }
}

/// `fs.readdir(dir, { withFileTypes: true })`.
async fn read_dir(dir: &Path) -> io::Result<Vec<Listed>> {
    #[cfg(test)]
    made_unreadable(dir)?;
    let mut entries = tokio::fs::read_dir(dir).await?;
    let mut out: Vec<Listed> = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        out.push(Listed {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: entry.path(),
            file_type: entry.file_type().await.ok(),
            as_link: false,
        });
    }
    #[cfg(test)]
    LISTED_AS_LINKS.with(|names| {
        let names = names.borrow();
        for entry in out.iter_mut() {
            entry.as_link = names.contains(&entry.name);
        }
    });
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Dir,
    File,
}

fn kind_of(is_dir: bool, is_file: bool) -> Option<EntryKind> {
    if is_dir {
        Some(EntryKind::Dir)
    } else if is_file {
        Some(EntryKind::File)
    } else {
        None
    }
}

/// What a listed entry really is. Windows lists every reparse point as a link, OneDrive placeholders (cloud files,
/// downloaded or not) too: lstat tells the real links and junctions (None: never followed) apart, as in
/// streaming/emulation_sync/scan.rs. `Err` is an entry whose lstat fails (the TS `unreadable` callback, whose
/// default answers null: `.unwrap_or(None)`).
async fn entry_kind(e: &Listed) -> io::Result<Option<EntryKind>> {
    if !e.is_symbolic_link() {
        return Ok(kind_of(e.is_directory(), e.is_file()));
    }
    #[cfg(test)]
    made_unreadable(&e.path)?;
    let st = tokio::fs::symlink_metadata(&e.path).await?;
    if st.is_symbolic_link() {
        return Ok(None);
    }
    Ok(kind_of(st.is_directory(), st.is_file()))
}

async fn walk_into(root: &Path, into: &mut IndexMap<PathBuf, SnapshotFile>, budget: &mut usize) {
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while *budget > 0 {
        let Some((dir, depth)) = stack.pop() else {
            break;
        };
        let Ok(entries) = read_dir(&dir).await else {
            continue;
        };
        for e in entries {
            if *budget == 0 {
                return;
            }
            // Links and junctions are not followed: they lead out of the folder (often into a big shared one).
            match entry_kind(&e).await.unwrap_or(None) {
                Some(EntryKind::Dir) => {
                    if depth < SNAPSHOT_MAX_DEPTH
                        && !SKIP_WALK.contains(&e.name.to_lowercase().as_str())
                    {
                        stack.push((e.path, depth + 1));
                    }
                }
                Some(EntryKind::File) => {
                    // Gone meanwhile: skipped.
                    if let Ok(st) = tokio::fs::symlink_metadata(&e.path).await {
                        *budget -= 1;
                        into.insert(
                            e.path,
                            SnapshotFile {
                                size: st.len(),
                                mtime_ms: st.mtime_ms(),
                            },
                        );
                    }
                }
                None => {}
            }
        }
    }
}

/// `entry.repo.split('/').pop()`.
fn repo_name(repo: &str) -> &str {
    repo.rsplit('/').next().unwrap_or("")
}

/// The places a recompilation may save in, before it starts: its install, and folders named like it.
pub async fn snapshot_save_candidates(
    entry: &RecompEntry,
    installed: &InstalledRecomp,
    folders: &KnownFolders,
    documents: Option<&Path>,
) -> SaveSnapshot {
    let tokens = name_tokens(&[
        entry.game.as_str(),
        entry.name.as_str(),
        repo_name(&entry.repo),
    ]);
    let docs = match documents {
        Some(documents) => documents.to_path_buf(),
        None => folders.user_profile.join("Documents"),
    };
    let mut bases: Vec<PathBuf> = Vec::new();
    for b in [
        docs.clone(),
        docs.join("My Games"),
        folders.user_profile.join("Saved Games"),
        folders.app_data.clone(),
        folders.local_app_data.clone(),
        folders.user_profile.join("AppData").join("LocalLow"),
    ] {
        if !bases
            .iter()
            .any(|x| normalize_path(x) == normalize_path(&b))
        {
            bases.push(b);
        }
    }
    let install = resolve(&installed.dir);
    let mut roots: Vec<PathBuf> = vec![install];
    for base in &bases {
        let Ok(entries) = read_dir(base).await else {
            continue;
        };
        for e in entries {
            if !name_matches(&e.name, &tokens)
                || entry_kind(&e).await.unwrap_or(None) != Some(EntryKind::Dir)
            {
                continue;
            }
            let p = base.join(&e.name);
            // Already walked (inside the install), or holding the install (PlayOut's own data folder): skip.
            if roots.iter().any(|r| is_inside(r, &p) || is_inside(&p, r)) {
                continue;
            }
            roots.push(p);
        }
    }
    let mut files: IndexMap<PathBuf, SnapshotFile> = IndexMap::new();
    let mut budget = SNAPSHOT_MAX_FILES;
    for r in &roots {
        walk_into(r, &mut files, &mut budget).await;
    }
    SaveSnapshot { files, roots }
}

/// Never saves: programs, archives, disc images, logs, configuration, crash dumps.
const NOT_SAVE_EXT: &[&str] = &[
    ".exe", ".dll", ".so", ".dylib", ".jar", ".pyd", ".pdb", ".msi", ".zip", ".7z", ".rar", ".iso",
    ".cue", ".chd", ".rvz", ".wbfs", ".cso", ".xex", ".nsp", ".xci", ".z64", ".n64", ".v64",
    ".log", ".txt", ".ini", ".cfg", ".toml", ".yaml", ".yml", ".dmp", ".tmp", ".lock", ".part",
    ".png", ".jpg", ".jpeg", ".bmp", ".mp4", ".wav", ".ogg", ".ttf", ".otf",
];
/// Folders whose files are never saves.
const NOT_SAVE_DIRS: &[&str] = &[
    "mods",
    "mod",
    "cache",
    "shadercache",
    "shader cache",
    "logs",
    "log",
    "screenshots",
    "crashdumps",
    "texturepacks",
    "textures",
];
const PROGRAM_EXT: &[&str] = &[".exe", ".dll", ".so", ".dylib", ".jar", ".jmod", ".pyd"];

/// Whether a file that changed during play looks like a save.
pub fn looks_like_save(name: &str, size: u64) -> bool {
    let lower = name.to_lowercase();
    if lower.contains("crash") {
        return false;
    }
    let ext = extname(&lower);
    if NOT_SAVE_EXT.contains(&ext) {
        return false;
    }
    if size > MAX_SAVE_FILE {
        return false;
    }
    if ext == ".bin" && size > MAX_BIN_SAVE {
        return false;
    }
    true
}

/// The names of the folders (and the file) from `root` down to `p`.
fn rel_parts(root: &Path, p: &Path) -> Vec<String> {
    let rest = slice_utf16_from(&text(p), utf16_len(&text(&resolve(root))));
    SEPARATORS
        .split(&rest)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether a folder (from the snapshot) holds programs: a runtime the game fetched, its tools. Never a save place.
fn holds_programs(dir: &Path, snap: &SaveSnapshot) -> bool {
    snap.files.keys().any(|p| {
        is_inside(dir, p) && PROGRAM_EXT.contains(&extname(&text(p)).to_lowercase().as_str())
    })
}

/// After the session: the folders where the game wrote something that looks like a save, as templates. A hit in the
/// install becomes {install}/<first folder> (or the file itself when at the top); a hit elsewhere becomes the
/// matched folder. Release files, programs folders, mods/cache/logs/screenshots are ignored.
pub fn detect_save_folders(
    before: &SaveSnapshot,
    after: &SaveSnapshot,
    installed: &InstalledRecomp,
    ctx: &SaveContext,
) -> Vec<String> {
    let install = resolve(&installed.dir);
    let release: HashSet<String> = installed
        .release_files
        .iter()
        .map(|f| f.replace('\\', "/").to_lowercase())
        .collect();
    let roots = if after.roots.is_empty() {
        &before.roots
    } else {
        &after.roots
    };
    let mut out: Vec<String> = Vec::new();
    for (p, st) in &after.files {
        if let Some(was) = before.files.get(p) {
            if was.size == st.size && was.mtime_ms == st.mtime_ms {
                continue;
            }
        }
        let p_text = text(p);
        if !looks_like_save(basename(&p_text), st.size) {
            continue;
        }
        // The longest root the file is inside (the first of equals, as a stable sort leaves it).
        let mut root: Option<&PathBuf> = None;
        for r in roots.iter().filter(|r| is_inside(r, p)) {
            if root.is_none_or(|best| utf16_len(&text(r)) > utf16_len(&text(best))) {
                root = Some(r);
            }
        }
        let Some(root) = root else {
            continue;
        };
        let parts = rel_parts(root, p);
        let (folders, _file) = parts.split_at(parts.len().saturating_sub(1));
        if folders
            .iter()
            .any(|d| NOT_SAVE_DIRS.contains(&d.to_lowercase().as_str()))
        {
            continue;
        }
        let template: String;
        if normalize_path(root) == normalize_path(&install) {
            let rel = parts.join("/").to_lowercase();
            if release.contains(&rel) {
                continue;
            }
            if parts.len() == 1 {
                template = to_save_template(p, ctx);
            } else {
                let Some(first_name) = parts.first() else {
                    continue;
                };
                let first = install.join(first_name);
                if holds_programs(&first, after) {
                    continue;
                }
                // A folder that also holds release files would sync (and on restore overwrite or delete) game data:
                // the widest folder down to the save that holds none, else the save file itself.
                let mut folder: Option<PathBuf> = None;
                for k in 1..parts.len() {
                    let mut candidate = install.clone();
                    for part in &parts[..k] {
                        candidate.push(part);
                    }
                    if !holds_release_files(&candidate, &install, release.iter()) {
                        folder = Some(candidate);
                        break;
                    }
                }
                template = to_save_template(folder.as_deref().unwrap_or(p), ctx);
            }
        } else {
            if holds_programs(root, after) {
                continue;
            }
            if !is_safe_save_root(root, ctx) {
                continue;
            }
            template = to_save_template(root, ctx);
        }
        if !out.contains(&template) {
            out.push(template);
        }
    }
    out.sort_by(|a, b| js_compare(a, b));
    out
}

// ---------------------------------------------------------------------------------------------------------------
// Searching the usual places (after install, and "Find automatically")

/// Folder names inside an install that hold saves (a top-level folder of the install).
static INSTALL_SAVE_DIRS: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^(?i-u:saves?|savedata|save[ _-]data|savegames?|saved[ _-]?games|userdata|profiles?)$")
});
/// Whether a file of an install (its key: '/' separators) is in a folder that holds saves, at any depth.
pub(crate) fn in_save_folder(key: &str) -> bool {
    key.rsplit_once('/').is_some_and(|(folders, _)| {
        folders
            .split('/')
            .any(|folder| INSTALL_SAVE_DIRS.is_match(folder))
    })
}

/// Files walked per candidate folder; a folder with more is not just saves.
pub const FIND_MAX_FILES: usize = 2000;
const FIND_MAX_DEPTH: usize = 4;
/// Company folders looked into under AppData\LocalLow (Unity games save in LocalLow\<company>\<game>).
const FIND_MAX_COMPANIES: usize = 300;

/// The program's name without its folder and ending (`basename(exe, extname(exe))`), '' when there is none.
fn exe_name(exe: Option<&str>) -> &str {
    match exe {
        Some(exe) if !exe.is_empty() => {
            let name = basename(exe);
            let ext = extname(exe);
            // Node keeps a name that is nothing but the ending.
            if !ext.is_empty() && name.len() > ext.len() {
                &name[..name.len() - ext.len()]
            } else {
                name
            }
        }
        _ => "",
    }
}

/// The name tokens of a recompilation: its game, project and repository names, and its program's name.
pub fn recomp_name_tokens(entry: &RecompEntry, installed: &InstalledRecomp) -> Vec<String> {
    name_tokens(&[
        entry.game.as_str(),
        entry.name.as_str(),
        repo_name(&entry.repo),
        exe_name(installed.exe.as_deref()),
    ])
}

/// A recompilation's whole names squashed (game, project, repository, program): a folder named exactly like one, or
/// starting with one of 6 characters or more ("Zelda64Recompiled" for "Zelda64Recomp"), is a strong match.
pub fn recomp_whole_names(entry: &RecompEntry, installed: &InstalledRecomp) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for n in [
        entry.game.as_str(),
        entry.name.as_str(),
        repo_name(&entry.repo),
        exe_name(installed.exe.as_deref()),
    ] {
        let s = squash(&n.to_lowercase().replace(['\'', '’'], ""));
        if s.len() >= 4 && !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// Whether a folder name is a strong match for the whole names (see recomp_whole_names).
fn strong_name_match(dir_name: &str, whole: &[String]) -> bool {
    let n = squash(&dir_name.to_lowercase());
    if n.len() < 4 || NOT_ROOTS.contains(&n.as_str()) {
        return false;
    }
    whole
        .iter()
        .any(|w| n == *w || (w.len() >= 6 && n.starts_with(w.as_str())))
}

/// A folder found by find_save_folders: how many save-like files it holds, and when the newest changed. `strong`:
/// named like the whole game, project, repository or program (or a save folder of the install); a folder that only
/// shares a word with them ("DarkSoulsIII" for Perfect Dark, "StardewValley" for Star Fox) is not, and is never used
/// on its own: only offered.
#[derive(Debug, Clone, PartialEq)]
pub struct FoundSaveFolder {
    pub path: PathBuf,
    pub saves: usize,
    pub newest: f64,
    pub strong: bool,
}

/// Count a candidate's save-like files; None when it is no save folder (programs, too many files, no saves).
async fn judge_candidate(dir: &Path, strong: bool) -> Option<FoundSaveFolder> {
    let mut stack: Vec<(PathBuf, usize)> = vec![(dir.to_path_buf(), 0)];
    let mut files = 0usize;
    let mut saves = 0usize;
    let mut newest = 0f64;
    while let Some((d, depth)) = stack.pop() {
        let Ok(entries) = read_dir(&d).await else {
            continue;
        };
        for e in entries {
            let kind = entry_kind(&e).await.unwrap_or(None);
            let p = d.join(&e.name);
            if kind == Some(EntryKind::Dir) {
                if depth < FIND_MAX_DEPTH && !SKIP_WALK.contains(&e.name.to_lowercase().as_str()) {
                    stack.push((p, depth + 1));
                }
                continue;
            }
            if kind != Some(EntryKind::File) {
                continue;
            }
            files += 1;
            if files > FIND_MAX_FILES {
                return None;
            }
            if PROGRAM_EXT.contains(&extname(&e.name).to_lowercase().as_str()) {
                return None;
            }
            let parts = rel_parts(dir, &p);
            let (folders, _file) = parts.split_at(parts.len().saturating_sub(1));
            if folders
                .iter()
                .any(|x| NOT_SAVE_DIRS.contains(&x.to_lowercase().as_str()))
            {
                continue;
            }
            let Ok(st) = tokio::fs::symlink_metadata(&p).await else {
                continue;
            };
            if !looks_like_save(&e.name, st.len()) {
                continue;
            }
            saves += 1;
            newest = newest.max(st.mtime_ms());
        }
    }
    (saves > 0).then(|| FoundSaveFolder {
        path: dir.to_path_buf(),
        saves,
        newest,
        strong,
    })
}

/// The options of [`find_save_folders`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FindSaveFoldersOptions {
    pub exclude: Option<Vec<PathBuf>>,
}

/// The folders listed in `dir` (placeholders included, links not), none when it cannot be listed.
async fn dirs_of(dir: &Path) -> Vec<Listed> {
    let Ok(entries) = read_dir(dir).await else {
        return Vec::new();
    };
    let mut out: Vec<Listed> = Vec::new();
    for e in entries {
        if entry_kind(&e).await.unwrap_or(None) == Some(EntryKind::Dir) {
            out.push(e);
        }
    }
    out
}

/// Look for a recompilation's save folders before anyone knows them: folders named like the game, the project, the
/// repository or the program under Documents, Documents\My Games, Saved Games, AppData\Roaming, AppData\Local and
/// AppData\LocalLow (and LocalLow\<company>\), and save-named folders at the top of the install ("saves",
/// "savedata", "userdata"...) that hold no release files. Only folders holding save-like files and no programs
/// count, and only plausible save folders (is_plausible_save_folder: never AppData, Documents, the profile, another
/// program's data...). `exclude` folders (and folders inside or holding them) are skipped: PlayOut's own folders,
/// other recompilations' save folders. Best first (most save-like files, then newest).
pub async fn find_save_folders(
    entry: &RecompEntry,
    installed: &InstalledRecomp,
    ctx: &SaveContext,
    opts: FindSaveFoldersOptions,
) -> Vec<FoundSaveFolder> {
    let tokens = recomp_name_tokens(entry, installed);
    let whole = recomp_whole_names(entry, installed);
    let f = &ctx.folders;
    let docs = ctx_documents(ctx);
    let local_low = f.user_profile.join("AppData").join("LocalLow");
    let all: [PathBuf; 6] = [
        docs.clone(),
        docs.join("My Games"),
        f.user_profile.join("Saved Games"),
        f.app_data.clone(),
        f.local_app_data.clone(),
        local_low.clone(),
    ];
    let bases: Vec<&PathBuf> = all
        .iter()
        .enumerate()
        .filter(|(i, b)| {
            !b.as_os_str().is_empty()
                && all
                    .iter()
                    .position(|x| normalize_path(x) == normalize_path(b))
                    == Some(*i)
        })
        .map(|(_, b)| b)
        .collect();
    let install = resolve(&installed.dir);
    let exclude: Vec<PathBuf> = opts
        .exclude
        .unwrap_or_default()
        .into_iter()
        .filter(|x| !x.as_os_str().is_empty())
        .collect();
    let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
    let add = |candidates: &mut Vec<(PathBuf, bool)>, p: PathBuf| {
        if candidates
            .iter()
            .any(|(c, _)| normalize_path(c) == normalize_path(&p))
        {
            return;
        }
        if exclude.iter().any(|x| is_inside(x, &p) || is_inside(&p, x)) {
            return;
        }
        // An install inside a save place (PlayOut's own data folder): only the install's save folders below count.
        if is_inside(&p, &install) {
            return;
        }
        if !is_plausible_save_folder(&p, ctx) {
            return;
        }
        let strong = strong_name_match(basename(&text(&p)), &whole);
        candidates.push((p, strong));
    };
    if !tokens.is_empty() {
        for base in bases {
            let dirs = dirs_of(base).await;
            for e in &dirs {
                if name_matches(&e.name, &tokens) {
                    add(&mut candidates, base.join(&e.name));
                }
            }
            if normalize_path(base) != normalize_path(&local_low) {
                continue;
            }
            for company in dirs.iter().take(FIND_MAX_COMPANIES) {
                if name_matches(&company.name, &tokens) {
                    continue;
                }
                for e in dirs_of(&base.join(&company.name)).await {
                    if name_matches(&e.name, &tokens) {
                        add(&mut candidates, base.join(&company.name).join(&e.name));
                    }
                }
            }
        }
    }
    let release = &installed.release_files;
    for e in dirs_of(&install).await {
        if !INSTALL_SAVE_DIRS.is_match(&e.name) {
            continue;
        }
        let p = install.join(&e.name);
        if holds_release_files(&p, &install, release.iter()) {
            continue;
        }
        // The install itself sits inside excluded folders (the Recompilations folder): only a folder holding an
        // excluded one (another recompilation's save folder) is skipped here.
        if !is_safe_save_root(&p, ctx) || exclude.iter().any(|x| is_inside(&p, x)) {
            continue;
        }
        if !candidates
            .iter()
            .any(|(c, _)| normalize_path(c) == normalize_path(&p))
        {
            candidates.push((p, true));
        }
    }
    let mut found: Vec<FoundSaveFolder> = Vec::new();
    for (path, strong) in &candidates {
        if let Some(judged) = judge_candidate(path, *strong).await {
            found.push(judged);
        }
    }
    // `b.saves - a.saves || b.newest - a.newest` (a stable sort, as Array.sort is).
    found.sort_by(|a, b| {
        b.saves
            .cmp(&a.saves)
            .then_with(|| b.newest.partial_cmp(&a.newest).unwrap_or(Ordering::Equal))
    });
    found
}

// ---------------------------------------------------------------------------------------------------------------
// Resolution

static WINDOWS_PLATFORM: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(?i-u:any|all|windows|win|win64)$"));

/// The `saves` templates of the developer's recomplauncher.json next to the release (tolerant: [] when absent/odd).
pub async fn read_developer_saves(install_dir: impl AsRef<Path>) -> Vec<String> {
    let Ok(bytes) = tokio::fs::read(install_dir.as_ref().join("recomplauncher.json")).await else {
        return Vec::new();
    };
    // `readFile(path, 'utf8')`: bytes that are not UTF-8 become U+FFFD.
    let text = String::from_utf8_lossy(&bytes);
    let Ok(json) = serde_json::from_str::<Value>(text.strip_prefix('\u{FEFF}').unwrap_or(&text))
    else {
        return Vec::new();
    };
    let Some(Value::Array(saves)) = json.get("saves") else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for s in saves {
        match s {
            Value::String(s) => out.push(s.clone()),
            Value::Object(o) => {
                // { path, platform? } shapes: keep Windows / any.
                let plat = match (o.get("platform"), o.get("os")) {
                    (Some(Value::String(platform)), _) => platform.as_str(),
                    (_, Some(Value::String(os))) => os.as_str(),
                    _ => "any",
                };
                if let Some(Value::String(path)) = o.get("path") {
                    if WINDOWS_PLATFORM.is_match(plat) {
                        out.push(path.clone());
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Keep the templates that expand to a usable save root here, deduplicated (by real folder), in order.
pub fn usable_save_templates(templates: &[String], ctx: &SaveContext) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for t in templates {
        let Some(real) = expand_save_template(t, ctx) else {
            continue;
        };
        if real.as_os_str().is_empty() || !is_safe_save_root(&real, ctx) {
            continue;
        }
        if !seen.insert(normalize_path(&real)) {
            continue;
        }
        out.push(t.clone());
    }
    out
}

/// usable_save_templates for folders named by the catalog or the developer (or detected): only plausible save
/// folders (is_plausible_save_folder; `strict` false skips that for detected ones, which are found by name under the
/// save places already), and never an install folder that holds release files.
fn trusted_save_templates(
    templates: &[String],
    ctx: &SaveContext,
    installed: &InstalledRecomp,
    strict: bool,
) -> Vec<String> {
    usable_save_templates(templates, ctx)
        .into_iter()
        .filter(|t| {
            let Some(real) = expand_save_template(t, ctx) else {
                return false;
            };
            if strict && !is_plausible_save_folder(&real, ctx) {
                return false;
            }
            !holds_release_files(&real, &ctx.install, installed.release_files.iter())
        })
        .collect()
}

/// Templates → real folders, dropping the ones that cannot be used here (same filter as usable_save_templates).
pub fn expand_save_paths(templates: &[String], ctx: &SaveContext) -> Vec<PathBuf> {
    usable_save_templates(templates, ctx)
        .iter()
        .filter_map(|t| expand_save_template(t, ctx))
        .collect()
}

/// What [`resolve_save_paths`] answers: the save folders as templates, and where they came from.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResolvedSavePaths {
    pub paths: Vec<String>,
    pub source: Option<RecompSaveSource>,
}

/// The save folders to use, as templates (expand with expand_save_paths): the first layer that has any usable
/// folder — the user's own choice, the developer's recomplauncher.json, the catalog, what was detected earlier —
/// else [] with source None (detection runs around the next play).
pub async fn resolve_save_paths(
    entry: &RecompEntry,
    installed: &InstalledRecomp,
    ctx: &SaveContext,
) -> ResolvedSavePaths {
    if installed.save_source == Some(RecompSaveSource::User) {
        let user = usable_save_templates(&installed.save_paths, ctx);
        if !user.is_empty() {
            return ResolvedSavePaths {
                paths: user,
                source: Some(RecompSaveSource::User),
            };
        }
    }
    // Folders named by others are untrusted: only plausible save folders, never ones holding release files.
    let dev = trusted_save_templates(
        &read_developer_saves(&installed.dir).await,
        ctx,
        installed,
        true,
    );
    if !dev.is_empty() {
        return ResolvedSavePaths {
            paths: dev,
            source: Some(RecompSaveSource::Developer),
        };
    }
    let catalog = trusted_save_templates(&entry.save_paths, ctx, installed, true);
    if !catalog.is_empty() {
        return ResolvedSavePaths {
            paths: catalog,
            source: Some(RecompSaveSource::Catalog),
        };
    }
    if matches!(
        installed.save_source,
        Some(RecompSaveSource::Detected | RecompSaveSource::Install)
    ) {
        let detected = trusted_save_templates(&installed.save_paths, ctx, installed, false);
        if !detected.is_empty() {
            return ResolvedSavePaths {
                paths: detected,
                source: installed.save_source,
            };
        }
    }
    ResolvedSavePaths {
        paths: Vec::new(),
        source: None,
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Listing and hashing

#[derive(Debug, Clone, PartialEq)]
pub struct SaveFile {
    /// Index of the save root in the list given.
    pub root: usize,
    /// Path inside the root, '/'-separated (for a root that is a file: its name).
    pub rel: String,
    pub abs: PathBuf,
    pub size: u64,
    pub mtime_ms: f64,
}

/// A missing file or folder (gone, or a path through a file): nothing to list there.
fn is_gone(err: &io::Error) -> bool {
    matches!(error_code(err), "ENOENT" | "ENOTDIR")
}

fn unreadable_saves(path: &Path, err: &io::Error) -> anyhow::Error {
    anyhow::Error::msg(t_main(
        "mainRecomp.saves.unreadable",
        Some(&translate_vars! {
            "path" => text(path),
            "error" => err.to_string(),
        }),
    ))
}

/// Every file under the save roots (a root may be a single file). The roots themselves may be links (an
/// emulator-style junction to a shared folder); links inside them are not followed (OneDrive placeholders are
/// listed: they are the saves). Missing roots give nothing. Anything there that cannot be read (a locked folder, a
/// placeholder that fails to open) fails: saves that cannot be listed would read as no saves, and be restored over.
pub async fn list_save_files<P: AsRef<Path>>(paths: &[P]) -> anyhow::Result<Vec<SaveFile>> {
    let mut out: Vec<SaveFile> = Vec::new();
    for (i, path) in paths.iter().enumerate() {
        let root = resolve(path.as_ref());
        let st = match tokio::fs::metadata(&root).await {
            Ok(st) => st,
            Err(err) if is_gone(&err) => continue,
            Err(err) => return Err(unreadable_saves(&root, &err)),
        };
        if st.is_file() {
            out.push(SaveFile {
                root: i,
                rel: basename(&text(&root)).to_string(),
                abs: root,
                size: st.len(),
                mtime_ms: st.mtime_ms(),
            });
            continue;
        }
        if !st.is_directory() {
            continue;
        }
        let mut stack: Vec<PathBuf> = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            let entries = match read_dir(&dir).await {
                Ok(entries) => entries,
                Err(err) if is_gone(&err) => continue,
                Err(err) => return Err(unreadable_saves(&dir, &err)),
            };
            for e in entries {
                let p = dir.join(&e.name);
                let kind = match entry_kind(&e).await {
                    Ok(kind) => kind,
                    Err(err) if is_gone(&err) => None,
                    Err(err) => return Err(unreadable_saves(&p, &err)),
                };
                match kind {
                    Some(EntryKind::Dir) => stack.push(p),
                    Some(EntryKind::File) => {
                        let fst = match tokio::fs::symlink_metadata(&p).await {
                            Ok(fst) => fst,
                            Err(err) if is_gone(&err) => continue,
                            Err(err) => return Err(unreadable_saves(&p, &err)),
                        };
                        out.push(SaveFile {
                            root: i,
                            rel: rel_parts(&root, &p).join("/"),
                            abs: p,
                            size: fst.len(),
                            mtime_ms: fst.mtime_ms(),
                        });
                        if out.len() > MAX_SAVE_FILES {
                            return Err(anyhow::Error::msg(t_main(
                                "mainRecomp.saves.tooManyFiles",
                                Some(&translate_vars! {
                                    "folder" => text(path.as_ref()),
                                    "max" => MAX_SAVE_FILES,
                                }),
                            )));
                        }
                    }
                    None => {}
                }
            }
        }
    }
    out.sort_by(|a, b| a.root.cmp(&b.root).then_with(|| js_compare(&a.rel, &b.rel)));
    Ok(out)
}

pub async fn sha256_file(path: impl AsRef<Path>) -> io::Result<String> {
    let mut file = tokio::fs::File::open(path.as_ref()).await?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hex::encode(hash.finalize()))
}

/// One hashed file of a set of saves.
#[derive(Debug, Clone, PartialEq)]
pub struct HashedSaveFile {
    pub rel: String,
    pub size: u64,
    pub sha256: String,
    pub root: usize,
}

/// The hash of a set of saves: sha256 over the sorted "<root>/<rel>\t<sha256>" lines; None when there are no files.
pub fn saves_hash(files: &[HashedSaveFile]) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let mut lines: Vec<String> = files
        .iter()
        .map(|f| format!("{}/{}\t{}", f.root, f.rel, f.sha256))
        .collect();
    lines.sort_by(|a, b| js_compare(a, b));
    Some(hex::encode(Sha256::digest(lines.join("\n").as_bytes())))
}

/// What [`hash_saves`] answers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HashedSaves {
    pub hash: Option<String>,
    pub files: Vec<HashedSaveFile>,
}

/// The saves' content hash (identical saves give the same hash on any PC, whatever their times) and each file's
/// hash.
pub async fn hash_saves<P: AsRef<Path>>(paths: &[P]) -> anyhow::Result<HashedSaves> {
    let listed = list_save_files(paths).await?;
    let mut files: Vec<HashedSaveFile> = Vec::with_capacity(listed.len());
    for f in listed {
        files.push(HashedSaveFile {
            sha256: sha256_file(&f.abs).await?,
            rel: f.rel,
            size: f.size,
            root: f.root,
        });
    }
    Ok(HashedSaves {
        hash: saves_hash(&files),
        files,
    })
}
