//! Settings › Recompilations › Import: finding the recompilations another launcher installed in the folders the user
//! picked, and which catalog recompilation each one is (port of `src/main/recomp/import.ts`). Only the picked folders
//! and their own app folders are read (never the rest of the computer), and nothing here changes a file:
//! `import_run.rs` moves the folders.
//!
//! The three launchers, as they leave an app folder:
//!  - Quiver Launcher (portable; formerly GithubLauncher): `<root>\apps.json` lists every app ("folderName",
//!    "repository" owner/repo, "repositorySource" gitlab, "name"); `<root>\apps\<folderName>` holds version.txt (the
//!    release tag), installed-build.txt (line 1 the downloaded file, line 2 its sha256) and selected_executable.txt
//!    (the program the player chose, a full path). A folder with only "Place app files here.txt" is not installed.
//!  - RecompLauncher: `<library>\<app id>` (its pc-catalog id), beside .staging / .downloads / .backups. It writes
//!    nothing into the folder; the project's own recomplauncher.json (when it ships one) names the repository, and a
//!    VERSION / BUILDINFO.json / RELEASE.json file sometimes the version.
//!  - Decomp Buddy: `<install folder>\<game>` with decomp-buddy.json (repo, repoUrl, release.tag, release.files,
//!    plan).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use playout_shared::recomp::{RecompHost, RecompImportLauncher, RecompImportMatch};

use super::assets::is_installer_name;
use super::catalog::{parse_repo_ref, repo_key, RecompCatalog};
use super::install::{key_of, list_files, ListFilesOptions};
use super::titles::normalize_game_title;
// `a.localeCompare(b)` (re-exported: import_run.rs and the service sort with it).
pub(crate) use crate::convert::god::locale_compare;
use crate::util::fs::{list_dir, Dirent, Stats, StatsExt};
use crate::util::paths::{is_inside, normalize_path, resolve};
use crate::util::text::js_trim;

type Host = RecompHost;

/// The repository an app folder's launcher record names (`ImportCandidate.repo`).
// PORT-NOTE: the TypeScript spells this `{ host: Host; repo: string }` inline.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImportRepo {
    pub host: Host,
    pub repo: String,
}

/// Why a candidate cannot be imported (`ImportCandidate.refused`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImportRefused {
    /// A Decomp Buddy set-up for a console or a phone.
    #[serde(rename = "not-windows")]
    NotWindows,
}

impl ImportRefused {
    pub fn as_str(&self) -> &'static str {
        match self {
            ImportRefused::NotWindows => "not-windows",
        }
    }
}

impl std::str::FromStr for ImportRefused {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "not-windows" => Ok(ImportRefused::NotWindows),
            other => Err(anyhow::anyhow!("unknown ImportRefused: {other}")),
        }
    }
}

/// One app folder another launcher installed, as read from it (nothing matched yet).
// Written into the import journal as it is (`import_run.rs`): every field is always written, `null` included, in
// this order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ImportCandidate {
    pub folder: String,
    pub launcher: RecompImportLauncher,
    /// The launcher's name for it, else the folder's.
    pub name: String,
    /// Other names to match by title (the folder name, the project name).
    #[serde(default)]
    pub other_names: Vec<String>,
    #[serde(default)]
    pub repo: Option<ImportRepo>,
    /// RecompLauncher's app id (its folder name), lowercase.
    #[serde(default)]
    pub rl_id: Option<String>,
    /// The release tag the launcher recorded (None: unknown).
    #[serde(default)]
    pub tag: Option<String>,
    /// The file it downloaded and its sha256 (Quiver), when known.
    #[serde(default)]
    pub asset: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    /// The program to start, relative to the folder (Decomp Buddy's plan), when the launcher says.
    #[serde(default)]
    pub exe_hint: Option<String>,
    /// The program the player chose in the other launcher: a full path as it was then (Quiver).
    #[serde(default)]
    pub user_exe: Option<String>,
    /// Files the release shipped (lowercase '/' keys): only Decomp Buddy lists them.
    #[serde(default)]
    pub release_files: Vec<String>,
    /// When it was installed (ISO), when the folder says.
    #[serde(default)]
    pub installed_at: Option<String>,
    /// Only a setup program is in the folder (the game it installs lives elsewhere).
    #[serde(default)]
    pub installer_only: bool,
    /// The game reads the player's disc image or game folder from where it is (RecompLauncher's profile says so).
    #[serde(default)]
    pub reads_game_in_place: bool,
    /// RecompLauncher's own save backups of it (`<library>\.backups\<id>`), which stay where they are.
    #[serde(default)]
    pub launcher_backups: Option<String>,
    /// Why it cannot be imported ('not-windows': a Decomp Buddy set-up for a console or a phone).
    #[serde(default)]
    pub refused: Option<ImportRefused>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImportDetection {
    pub candidates: Vec<ImportCandidate>,
    /// Folders looked at that are not an installed app of a supported launcher.
    pub ignored: u32,
}

/// Text and JSON files read here are small; anything bigger is not the launcher's record.
const MAX_RECORD_BYTES: u64 = 4 * 1024 * 1024;
/// The files a launcher leaves beside an app (not the app's own).
const QUIVER_MARKERS: &[&str] = &[
    "version.txt",
    "installed-build.txt",
    "selected_executable.txt",
    "lastplayed.txt",
    "quiver-launch.log",
    "place app files here.txt",
];
const DB_MARKERS: &[&str] = &[
    "decomp-buddy.json",
    "about this game.txt",
    "install.html",
    "artwork.png",
    "artwork.jpg",
];
/// Files RecompLauncher-installed projects ship with their version in them.
const VERSION_FILES: &[&str] = &[
    "VERSION",
    "VERSION.txt",
    "version.txt",
    "BUILDINFO.json",
    "RELEASE.json",
    "manifest.json",
];
/// RecompLauncher's own folders beside its apps. Quiver Launcher's apps folder has .staging and .downloads too.
const RL_LIBRARY_MARKERS: &[&str] = &[".staging", ".downloads", ".backups"];
/// Quiver's placeholder in an app folder with no release installed (it makes it again for a folder that went).
const QUIVER_PLACEHOLDER: &str = "place app files here.txt";
const QUIVER_EXES: &[&str] = &["quiverlauncher.exe", "githublauncher.exe"];

type Json = serde_json::Map<String, Value>;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

fn as_object(v: Option<&Value>) -> Option<&Json> {
    v.and_then(Value::as_object)
}

/// A string that is not blank, trimmed.
fn str_of(v: Option<&Value>) -> Option<String> {
    let s = js_trim(v?.as_str()?);
    (!s.is_empty()).then(|| s.to_string())
}

/// JS `String(value ?? '')` of a JSON value.
fn js_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Array(list)) => list
            .iter()
            .map(|item| js_string(Some(item)))
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_string(),
    }
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Node's `path.basename`.
pub(crate) fn basename(path: impl AsRef<Path>) -> String {
    path.as_ref()
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Node's `path.dirname` (a root is its own parent).
fn dirname(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        Some(_) => PathBuf::from("."),
        None => path.to_path_buf(),
    }
}

/// Node's `path.isAbsolute` (the platform's).
fn is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    if cfg!(windows) {
        match bytes.first() {
            Some(b'\\' | b'/') => true,
            Some(c) if c.is_ascii_alphabetic() => {
                bytes.len() > 2 && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/')
            }
            _ => false,
        }
    } else {
        bytes.first() == Some(&b'/')
    }
}

/// JS `text.split(/\r?\n/)`.
fn split_lines(text: &str) -> Vec<&str> {
    let pieces: Vec<&str> = text.split('\n').collect();
    let last = pieces.len() - 1;
    pieces
        .into_iter()
        .enumerate()
        .map(|(i, piece)| {
            if i < last {
                piece.strip_suffix('\r').unwrap_or(piece)
            } else {
                piece
            }
        })
        .collect()
}

static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| re(r"[\\/]+"));
static SEPARATOR: LazyLock<Regex> = LazyLock::new(|| re(r"[\\/]"));

/// Whether a relative path has a ".." part (`p.split(/[\\/]/).includes('..')`).
fn has_parent_part(path: &str) -> bool {
    SEPARATOR.split(path).any(|part| part == "..")
}

async fn stat_or_null(path: impl AsRef<Path>) -> Option<Stats> {
    tokio::fs::symlink_metadata(path.as_ref()).await.ok()
}

async fn is_dir(path: impl AsRef<Path>) -> bool {
    stat_or_null(path)
        .await
        .is_some_and(|st| st.is_directory() && !st.is_symbolic_link())
}

async fn is_file(path: impl AsRef<Path>) -> bool {
    stat_or_null(path).await.is_some_and(|st| st.is_file())
}

/// A small text file's text (None: missing, too big or unreadable).
pub async fn read_small_text(path: impl AsRef<Path>) -> Option<String> {
    let path = path.as_ref();
    let st = stat_or_null(path).await?;
    if !st.is_file() || st.len() > MAX_RECORD_BYTES {
        return None;
    }
    let bytes = tokio::fs::read(path).await.ok()?;
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    };
    Some(match text.strip_prefix('\u{FEFF}') {
        Some(rest) => rest.to_string(),
        None => text,
    })
}

async fn read_json(path: impl AsRef<Path>) -> Option<Value> {
    let text = read_small_text(path).await?;
    serde_json::from_str(&text).ok()
}

/// The entries of a folder (none when it cannot be read).
async fn entries_of(dir: impl AsRef<Path>) -> Vec<Dirent> {
    list_dir(dir).await
}

/// A child of `dir` by name, ignoring case (Windows shows Quiver's "apps" as "Apps").
async fn child_named(dir: &Path, name: &str) -> Option<PathBuf> {
    let lower = name.to_lowercase();
    entries_of(dir)
        .await
        .into_iter()
        .find(|e| e.name.to_lowercase() == lower)
        .map(|hit| dir.join(hit.name))
}

/// The app folders below `dir`: folders (not links), not hidden (".staging", ".downloads").
async fn app_folders(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = entries_of(dir)
        .await
        .into_iter()
        .filter(|e| e.is_directory() && !e.is_symbolic_link() && !e.name.starts_with('.'))
        .map(|e| dir.join(e.name))
        .collect();
    out.sort_by(|a, b| locale_compare(&a.to_string_lossy(), &b.to_string_lossy()));
    out
}

// --- Quiver Launcher ---------------------------------------------------------------------------------------------

struct QuiverRoot {
    #[allow(dead_code)]
    root: PathBuf,
    apps_dir: PathBuf,
    /// apps.json's apps by folder name (lowercase).
    apps: HashMap<String, Json>,
}

/// `dir` as a Quiver Launcher folder (apps.json beside QuiverLauncher.exe, .portable or settings.json), else None.
async fn quiver_root_at(dir: &Path) -> Option<QuiverRoot> {
    let names: HashSet<String> = entries_of(dir)
        .await
        .into_iter()
        .map(|e| e.name.to_lowercase())
        .collect();
    if !names.contains("apps.json") {
        return None;
    }
    if !QUIVER_EXES.iter().any(|n| names.contains(*n)) && !names.contains(".portable") {
        return None;
    }
    let data = read_json(dir.join("apps.json")).await;
    let mut apps: HashMap<String, Json> = HashMap::new();
    let listed = as_object(data.as_ref())
        .and_then(|d| d.get("apps"))
        .and_then(Value::as_array);
    for raw in listed.into_iter().flatten() {
        let Some(raw) = raw.as_object() else {
            continue;
        };
        if let Some(folder) = str_of(raw.get("folderName")) {
            apps.insert(folder.to_lowercase(), raw.clone());
        }
    }
    let settings = read_json(dir.join("settings.json")).await;
    // `settings.AppsPath ?? settings.appsPath`: only a missing or null AppsPath gives way to the other spelling.
    let custom = as_object(settings.as_ref()).and_then(|s| {
        let value = match s.get("AppsPath") {
            Some(v) if !v.is_null() => Some(v),
            _ => s.get("appsPath"),
        };
        str_of(value)
    });
    let mut apps_dir: Option<PathBuf> = None;
    if let Some(custom) = custom {
        if is_absolute(&custom) && is_dir(&custom).await {
            apps_dir = Some(resolve(&custom));
        }
    }
    let apps_dir = match apps_dir {
        Some(found) => found,
        None => match child_named(dir, "apps").await {
            Some(found) => found,
            None => dir.join("apps"),
        },
    };
    Some(QuiverRoot {
        root: dir.to_path_buf(),
        apps_dir,
        apps,
    })
}

static PASCAL_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"([a-z0-9])([A-Z])"));
static PASCAL_ACRONYM: LazyLock<Regex> = LazyLock::new(|| re(r"([A-Z]+)([A-Z][a-z])"));

/// The PascalCase part of Quiver's "<GameName>-<Project>" folder name, spaced ("SkateIt" -> "Skate It").
fn spaced_pascal(s: &str) -> String {
    let spaced = PASCAL_WORD.replace_all(s, "$1 $2");
    let spaced = PASCAL_ACRONYM.replace_all(&spaced, "$1 $2");
    js_trim(&spaced).to_string()
}

static EXE_OR_MSI: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\.(exe|msi)$"));
static NOTE_FILE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\.(txt|md|url|ico|png|jpg|log)$"));

/// The last part of a '/' key.
fn key_name(key: &str) -> &str {
    key.rsplit('/').next().unwrap_or(key)
}

/// Whether the folder holds only a setup program (and launcher or developer notes).
async fn installer_only(folder: &Path, skip: &[&str]) -> bool {
    let listed = list_files(
        folder,
        ListFilesOptions {
            max_depth: Some(1),
            ..Default::default()
        },
    )
    .await;
    let mut files: Vec<&str> = Vec::new();
    for f in &listed {
        let key: &str = &f.key;
        if !skip.contains(&key_name(key)) {
            files.push(key);
        }
    }
    let mut exes: Vec<&str> = Vec::new();
    let mut not_notes = 0usize;
    for &key in &files {
        if EXE_OR_MSI.is_match(key) {
            exes.push(key);
        }
        if !NOTE_FILE.is_match(key) {
            not_notes += 1;
        }
    }
    !exes.is_empty() && exes.iter().all(|key| is_installer_name(key)) && not_notes <= 3
}

/// Whether the folder holds anything but the launcher's own files.
async fn has_app_files(folder: &Path, skip: &[&str]) -> bool {
    for e in entries_of(folder).await {
        if e.is_directory() {
            return true;
        }
        if !skip.contains(&e.name.to_lowercase().as_str()) {
            return true;
        }
    }
    false
}

/// `new Date(ms).toISOString()`.
fn iso_of_ms(ms: f64) -> Option<String> {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms.trunc() as i64)
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

async fn mtime_iso(paths: &[Option<&PathBuf>]) -> Option<String> {
    for p in paths.iter().flatten() {
        if let Some(st) = stat_or_null(p).await {
            if st.is_file() {
                return iso_of_ms(st.mtime_ms());
            }
        }
    }
    None
}

static EXE_NAME: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\.exe$"));
static SHA256_HEX: LazyLock<Regex> = LazyLock::new(|| re(r"(?i-u)^[0-9a-f]{64}$"));

/// The repository a launcher's record names.
fn repo_of(repo_ref: &str, host: Option<&str>) -> Option<ImportRepo> {
    parse_repo_ref(repo_ref, host).map(|r| ImportRepo {
        host: r.host,
        repo: r.repo,
    })
}

async fn read_quiver_app(folder: &Path, app: Option<&Json>) -> Option<ImportCandidate> {
    let mut markers: HashMap<String, PathBuf> = HashMap::new();
    for e in entries_of(folder).await {
        let lower = e.name.to_lowercase();
        if e.is_file() && QUIVER_MARKERS.contains(&lower.as_str()) {
            markers.insert(lower, folder.join(&e.name));
        }
    }
    // Not installed: Quiver's placeholder only (an app without a release), or an empty folder.
    if !has_app_files(folder, QUIVER_MARKERS).await {
        return None;
    }
    // Quiver's own: listed in its apps.json, or with its record files in it. Any other folder of its apps folder
    // (which settings.json may point anywhere, Documents included) is not an app it installed.
    if app.is_none() && !markers.keys().any(|k| k != QUIVER_PLACEHOLDER) {
        return None;
    }
    let version_text = match markers.get("version.txt") {
        Some(path) => read_small_text(path).await,
        None => None,
    };
    let build = match markers.get("installed-build.txt") {
        Some(path) => read_small_text(path).await,
        None => None,
    };
    let build = build.unwrap_or_default();
    let build_lines: Vec<&str> = split_lines(&build).into_iter().map(js_trim).collect();
    let selected = match markers.get("selected_executable.txt") {
        Some(path) => read_small_text(path)
            .await
            .map(|text| js_trim(&text).to_string()),
        None => None,
    };
    let folder_name = basename(folder);
    // JS `split('-', 2)`: the first two pieces (what follows a second '-' is dropped).
    let mut pieces = folder_name.split('-');
    let game_part = pieces.next().unwrap_or_default();
    let project_part = pieces.next();
    let repo = match app.and_then(|a| str_of(a.get("repository"))) {
        Some(repo_ref) => {
            let host = app
                .and_then(|a| str_of(a.get("repositorySource")).or_else(|| str_of(a.get("host"))));
            repo_of(&repo_ref, host.as_deref())
        }
        None => None,
    };
    let name = app
        .and_then(|a| str_of(a.get("name")))
        .unwrap_or_else(|| spaced_pascal(game_part));
    let other_names: Vec<String> = [
        Some(folder_name.clone()),
        (!game_part.is_empty()).then(|| spaced_pascal(game_part)),
        app.and_then(|a| str_of(a.get("project")))
            .or_else(|| project_part.map(str::to_string)),
    ]
    .into_iter()
    .flatten()
    .filter(|n| !n.is_empty() && *n != name)
    .collect();
    let tag = version_text
        .as_deref()
        .and_then(|text| split_lines(text).first().copied())
        .map(js_trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string);
    let asset = build_lines
        .first()
        .filter(|line| !line.is_empty())
        .map(|line| line.to_string());
    let sha256 = build_lines
        .get(1)
        .filter(|line| SHA256_HEX.is_match(line))
        .map(|line| line.to_lowercase());
    let user_exe = selected.filter(|s| !s.is_empty() && EXE_NAME.is_match(s) && is_absolute(s));
    Some(ImportCandidate {
        folder: path_string(folder),
        launcher: RecompImportLauncher::Quiver,
        name,
        other_names,
        repo,
        rl_id: None,
        tag,
        asset,
        sha256,
        exe_hint: None,
        user_exe,
        release_files: Vec::new(),
        installed_at: mtime_iso(&[
            markers.get("installed-build.txt"),
            markers.get("version.txt"),
        ])
        .await,
        installer_only: installer_only(folder, QUIVER_MARKERS).await,
        reads_game_in_place: false,
        launcher_backups: None,
        refused: None,
    })
}

// --- RecompLauncher ----------------------------------------------------------------------------------------------

/// Whether an app folder carries Quiver Launcher's record files (version.txt with installed-build.txt, its log …).
async fn looks_quiver_app(folder: &Path) -> bool {
    let names: HashSet<String> = entries_of(folder)
        .await
        .into_iter()
        .filter(|e| e.is_file())
        .map(|e| e.name.to_lowercase())
        .collect();
    (names.contains("version.txt") && names.contains("installed-build.txt"))
        || names.contains("quiver-launch.log")
        || names.contains("selected_executable.txt")
        || names.contains(QUIVER_PLACEHOLDER)
}

/// Whether `dir` is a RecompLauncher library: its .backups folder, or its .staging / .downloads folders while none
/// of its app folders is one of Quiver Launcher's (whose apps folder has those two as well).
async fn is_rl_library(dir: &Path) -> bool {
    let names: HashSet<String> = entries_of(dir)
        .await
        .into_iter()
        .map(|e| e.name.to_lowercase())
        .collect();
    if names.contains(".backups") {
        return true;
    }
    if !RL_LIBRARY_MARKERS.iter().any(|m| names.contains(*m)) {
        return false;
    }
    for f in app_folders(dir).await {
        if looks_quiver_app(&f).await {
            return false;
        }
    }
    true
}

// JS `\b`, `\d` and the `i` flag without `u` are ASCII: the same here.
static VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i-u)\bv?([0-9]+(?:\.[0-9]+){1,3}(?:-[0-9a-z.]+)?)(?:\+[0-9a-z.]+)?\b"));

/// A version written in a project's own version file ("ProjectVersion=0.0.8", "0.4.1+6151ac4f", JSON "version").
pub fn version_from_text(text: &str) -> Option<String> {
    let trimmed = js_trim(text);
    if trimmed.starts_with('{') {
        match serde_json::from_str::<Value>(trimmed) {
            Ok(Value::Object(data)) => {
                let v = str_of(data.get("version"))
                    .or_else(|| str_of(data.get("tag")))
                    .or_else(|| str_of(data.get("Version")));
                return v.and_then(|v| version_from_text(&v));
            }
            Ok(_) => {}
            Err(_) => return None,
        }
    }
    let head = split_lines(trimmed)
        .into_iter()
        .take(5)
        .collect::<Vec<_>>()
        .join(" ");
    VERSION_RE
        .captures(&head)
        .and_then(|m| m.get(1))
        .map(|m| m.as_str().to_string())
}

static ISO_OR_FOLDER: LazyLock<Regex> = LazyLock::new(|| re(r"iso|folder"));

/// An app folder as RecompLauncher sees it: what the project's own recomplauncher.json (its repository, its version)
/// and version files say.
pub(crate) async fn read_rl_app(folder: &Path, library: Option<&Path>) -> Option<ImportCandidate> {
    if !has_app_files(folder, &[]).await {
        return None;
    }
    let profile = read_json(folder.join("recomplauncher.json")).await;
    let p = as_object(profile.as_ref());
    let repo = match p.and_then(|p| str_of(p.get("repo"))) {
        Some(repo_ref) => {
            let host = p.and_then(|p| str_of(p.get("host")));
            repo_of(&repo_ref, host.as_deref())
        }
        None => None,
    };
    let mut tag: Option<String> = p
        .and_then(|p| str_of(p.get("version")))
        .and_then(|v| version_from_text(&v));
    for f in VERSION_FILES {
        if tag.is_some() {
            break;
        }
        if let Some(text) = read_small_text(folder.join(f)).await {
            if !text.is_empty() {
                tag = version_from_text(&text);
            }
        }
    }
    let game = p.and_then(|p| as_object(p.get("game")));
    let folder_name = basename(folder);
    let profile_name = p.and_then(|p| str_of(p.get("name")));
    let mut launcher_backups: Option<String> = None;
    if let Some(library) = library {
        let backups = library.join(".backups").join(&folder_name);
        if is_dir(&backups).await {
            launcher_backups = Some(path_string(&backups));
        }
    }
    Some(ImportCandidate {
        folder: path_string(folder),
        launcher: RecompImportLauncher::Recomplauncher,
        name: profile_name.clone().unwrap_or_else(|| folder_name.clone()),
        other_names: if profile_name.is_some() {
            vec![folder_name.clone()]
        } else {
            Vec::new()
        },
        repo,
        rl_id: Some(folder_name.to_lowercase()),
        tag,
        asset: None,
        sha256: None,
        exe_hint: None,
        user_exe: None,
        release_files: Vec::new(),
        installed_at: None,
        installer_only: installer_only(folder, &["recomplauncher.json"]).await,
        reads_game_in_place: game
            .is_some_and(|game| ISO_OR_FOLDER.is_match(&js_string(game.get("kind")))),
        launcher_backups,
        refused: None,
    })
}

// --- Decomp Buddy -------------------------------------------------------------------------------------------------

static GITLAB_URL: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^https?://(www\.)?gitlab\.com/"));
static CODEBERG_URL: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^https?://(www\.)?codeberg\.org/"));
static GITHUB_URL: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^https?://(www\.)?github\.com/"));

fn host_of_url(url: Option<&str>) -> Option<Host> {
    let url = url?;
    if GITLAB_URL.is_match(url) {
        return Some(RecompHost::Gitlab);
    }
    if CODEBERG_URL.is_match(url) {
        return Some(RecompHost::Codeberg);
    }
    if GITHUB_URL.is_match(url) {
        return Some(RecompHost::Github);
    }
    None
}

async fn read_db_app(folder: &Path) -> Option<ImportCandidate> {
    let data = read_json(folder.join("decomp-buddy.json")).await;
    let data = as_object(data.as_ref())?;
    let host = host_of_url(str_of(data.get("repoUrl")).as_deref()).unwrap_or(RecompHost::Github);
    let repo =
        str_of(data.get("repo")).and_then(|repo_ref| repo_of(&repo_ref, Some(host.as_str())));
    let release = as_object(data.get("release"));
    let plan = as_object(data.get("plan"));
    let build = plan.and_then(|plan| as_object(plan.get("build")));
    let exe = build.and_then(|build| str_of(build.get("executable")));
    let files: &[Value] = release
        .and_then(|release| release.get("files"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let target = str_of(data.get("target")).unwrap_or_else(|| "windows".to_string());
    let folder_name = basename(folder);
    let name = str_of(data.get("displayName"))
        .or_else(|| plan.and_then(|plan| str_of(plan.get("game_title"))))
        .or_else(|| str_of(data.get("folder")))
        .unwrap_or_else(|| folder_name.clone());
    let mut release_files: Vec<String> = Vec::new();
    for f in files.iter().filter_map(Value::as_str) {
        if f.is_empty() || has_parent_part(f) {
            continue;
        }
        let key: String = key_of(f);
        if !DB_MARKERS.contains(&key.as_str()) {
            release_files.push(key);
        }
    }
    Some(ImportCandidate {
        folder: path_string(folder),
        launcher: RecompImportLauncher::Decompbuddy,
        other_names: if folder_name != name {
            vec![folder_name]
        } else {
            Vec::new()
        },
        name,
        repo,
        rl_id: None,
        tag: release.and_then(|release| str_of(release.get("tag"))),
        asset: None,
        sha256: None,
        exe_hint: exe.filter(|exe| !is_absolute(exe) && !has_parent_part(exe)),
        user_exe: None,
        release_files,
        installed_at: str_of(data.get("setUpAt")),
        installer_only: installer_only(folder, DB_MARKERS).await,
        reads_game_in_place: false,
        launcher_backups: None,
        refused: if target.to_lowercase() == "windows" {
            None
        } else {
            Some(ImportRefused::NotWindows)
        },
    })
}

// --- detection ----------------------------------------------------------------------------------------------------

/// `skip` of [`detect_import`]: folders never taken.
pub type ImportSkip<'a> = &'a (dyn Fn(&Path) -> bool + Send + Sync);

/// What [`detect_import`] has found so far.
struct Detected {
    out: Vec<ImportCandidate>,
    seen: HashSet<String>,
    ignored: u32,
}

impl Detected {
    fn add(&mut self, c: Option<ImportCandidate>, folder: &Path) {
        if !self.seen.insert(normalize_path(folder)) {
            return;
        }
        match c {
            Some(c) => self.out.push(c),
            None => self.ignored += 1,
        }
    }

    async fn quiver_apps(&mut self, q: &QuiverRoot, skip: Option<ImportSkip<'_>>) {
        for f in app_folders(&q.apps_dir).await {
            if skip.is_some_and(|skip| skip(&f)) {
                continue;
            }
            let app = q.apps.get(&basename(&f).to_lowercase());
            let candidate = read_quiver_app(&f, app).await;
            self.add(candidate, &f);
        }
    }
}

/// The installed apps in the picked folders. Each picked folder may be a launcher's own folder (Quiver Launcher's, a
/// RecompLauncher library, a Decomp Buddy install folder), its apps folder, or one app folder: only it and its own
/// child folders are read. `skip`: folders never taken (PlayOut's Recompilations folder and what is in it).
pub async fn detect_import(picked: &[String], skip: Option<ImportSkip<'_>>) -> ImportDetection {
    let mut found = Detected {
        out: Vec::new(),
        seen: HashSet::new(),
        ignored: 0,
    };
    let skipped = |folder: &Path| skip.is_some_and(|skip| skip(folder));

    for raw in picked {
        let dir = resolve(raw);
        if !is_dir(&dir).await || skipped(&dir) {
            continue;
        }
        // A Quiver Launcher folder, its apps folder, or one of its apps.
        if let Some(q) = quiver_root_at(&dir).await {
            found.quiver_apps(&q, skip).await;
            continue;
        }
        let parent = dirname(&dir);
        if let Some(parent_q) = quiver_root_at(&parent).await {
            if normalize_path(&parent_q.apps_dir) == normalize_path(&dir) {
                found.quiver_apps(&parent_q, skip).await;
                continue;
            }
        }
        if let Some(grand_q) = quiver_root_at(&dirname(&parent)).await {
            if normalize_path(&grand_q.apps_dir) == normalize_path(&parent) {
                let app = grand_q.apps.get(&basename(&dir).to_lowercase());
                let candidate = read_quiver_app(&dir, app).await;
                found.add(candidate, &dir);
                continue;
            }
        }
        // One app folder of Decomp Buddy or RecompLauncher.
        if is_file(dir.join("decomp-buddy.json")).await {
            let candidate = read_db_app(&dir).await;
            found.add(candidate, &dir);
            continue;
        }
        // One of Quiver's apps whose Quiver folder is not where it would be (a custom apps folder, apps.json gone).
        if looks_quiver_app(&dir).await {
            let candidate = read_quiver_app(&dir, None).await;
            found.add(candidate, &dir);
            continue;
        }
        if is_rl_library(&parent).await
            || (is_file(dir.join("recomplauncher.json")).await && !is_rl_library(&dir).await)
        {
            let library = if is_rl_library(&parent).await {
                Some(parent.as_path())
            } else {
                None
            };
            let candidate = read_rl_app(&dir, library).await;
            found.add(candidate, &dir);
            continue;
        }
        // A folder of app folders: a RecompLauncher library or a Decomp Buddy install folder.
        let library = if is_rl_library(&dir).await {
            Some(dir.as_path())
        } else {
            None
        };
        for f in app_folders(&dir).await {
            if skipped(&f) {
                continue;
            }
            let child_q = if library.is_some() {
                None
            } else {
                quiver_root_at(&f).await
            };
            if let Some(child_q) = child_q {
                found.quiver_apps(&child_q, skip).await;
            } else if is_file(f.join("decomp-buddy.json")).await {
                let candidate = read_db_app(&f).await;
                found.add(candidate, &f);
            } else if looks_quiver_app(&f).await {
                let candidate = read_quiver_app(&f, None).await;
                found.add(candidate, &f);
            } else if library.is_some() || is_file(f.join("recomplauncher.json")).await {
                let candidate = read_rl_app(&f, library).await;
                found.add(candidate, &f);
            } else {
                found.add(None, &f);
            }
        }
    }
    ImportDetection {
        candidates: found.out,
        ignored: found.ignored,
    }
}

/// Whether `dir` holds nothing but the placeholder or record files a launcher makes again for an app folder that
/// went (Quiver's "Place app files here.txt"): small files only, no folder. Safe to remove so the app's own folder
/// can go back there.
pub async fn only_launcher_leftovers(dir: impl AsRef<Path>) -> bool {
    let dir = dir.as_ref();
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return false;
    };
    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(_) => return false,
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_plain_file = entry.file_type().await.is_ok_and(|t| t.is_file());
        if !is_plain_file || !QUIVER_MARKERS.contains(&name.to_lowercase().as_str()) {
            return false;
        }
        match stat_or_null(dir.join(&name)).await {
            Some(st) if st.len() <= 64 * 1024 => {}
            _ => return false,
        }
    }
    true
}

// --- matching -----------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct ImportMatch {
    pub match_: RecompImportMatch,
    /// Entry ids (the pick first when there is one).
    pub ids: Vec<String>,
}

/// The last part of "owner/repo", lowercase.
fn repo_name(repo: &str) -> String {
    repo.rsplit('/').next().unwrap_or(repo).to_lowercase()
}

/// JS `s.length`.
pub(crate) fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Which catalog recompilation a candidate is: its repository (several entries for a multi-game repository: the user
/// picks), else RecompLauncher's app id, else a project of the same name that moved owner (to confirm), else the
/// game's name (to confirm).
pub fn match_candidate(c: &ImportCandidate, catalog: Option<&RecompCatalog>) -> ImportMatch {
    let none = || ImportMatch {
        match_: RecompImportMatch::None,
        ids: Vec::new(),
    };
    let Some(catalog) = catalog else {
        return none();
    };
    let known = |ids: Option<&Vec<String>>| -> Vec<String> {
        ids.into_iter()
            .flatten()
            .filter(|id| catalog.entries.contains_key(id.as_str()))
            .cloned()
            .collect()
    };
    if let Some(repo) = &c.repo {
        let ids = known(catalog.by_repo.get(&repo_key(repo.host, &repo.repo)));
        if !ids.is_empty() {
            return ImportMatch {
                match_: RecompImportMatch::Repo,
                ids,
            };
        }
    }
    if let Some(rl_id) = &c.rl_id {
        let ids = known(catalog.by_rl.as_ref().and_then(|by_rl| by_rl.get(rl_id)));
        if !ids.is_empty() {
            return ImportMatch {
                match_: RecompImportMatch::LauncherId,
                ids,
            };
        }
    }
    if let Some(repo) = &c.repo {
        let name = repo_name(&repo.repo);
        let ids: Vec<String> = catalog
            .entries
            .values()
            .filter(|e| repo_name(&e.repo) == name)
            .map(|e| e.id.clone())
            .collect();
        if !ids.is_empty() {
            return ImportMatch {
                match_: RecompImportMatch::Title,
                ids,
            };
        }
    }
    let wanted: HashSet<String> = std::iter::once(&c.name)
        .chain(c.other_names.iter())
        .map(|n| normalize_game_title(n))
        .filter(|n| utf16_len(n) >= 3)
        .collect();
    let ids: Vec<String> = catalog
        .entries
        .values()
        .filter(|e| {
            [&e.game, &e.name]
                .into_iter()
                .chain(e.other_names.iter().flatten())
                .any(|n| wanted.contains(&normalize_game_title(n)))
        })
        .map(|e| e.id.clone())
        .collect();
    if ids.is_empty() {
        none()
    } else {
        ImportMatch {
            match_: RecompImportMatch::Title,
            ids,
        }
    }
}

// --- after the move -----------------------------------------------------------------------------------------------

/// Settings files whose old folder path is rewritten after the move (logs are left as they are).
const CONFIG_EXTENSIONS: &[&str] = &[
    ".txt", ".json", ".ini", ".cfg", ".conf", ".toml", ".yaml", ".yml", ".xml",
];
const MAX_CONFIG_BYTES: u64 = 256 * 1024;

/// `path` spelled with any of the separators a file may use for it ("\", "/", JSON's "\\").
// PORT-NOTE: the TypeScript pattern ends with a look-ahead, which the `regex` crate has not: `replace_paths` checks
// the character after each hit instead (same result: no part of the pattern can match another way from the same
// start).
fn path_pattern(path: &Path) -> Result<Regex, regex::Error> {
    let resolved = resolve(path);
    let resolved = resolved.to_string_lossy();
    let parts: Vec<String> = SEPARATORS
        .split(&resolved)
        .filter(|part| !part.is_empty())
        .map(regex::escape)
        .collect();
    Regex::new(&format!("(?i){}", parts.join(r"(?:\\\\|\\|/)")))
}

/// What may follow a path in a file: a separator, a quote, a list separator or the end of a line, never a space:
/// the name may go on ("…\zelda 2\save.dat" is another folder than "…\zelda").
fn ends_path(next: Option<char>) -> bool {
    match next {
        None => true,
        Some(c) => matches!(
            c,
            '\\' | '/'
                | '"'
                | '\''
                | '<'
                | '>'
                | ';'
                | ','
                | '|'
                | '\t'
                | '\r'
                | '\n'
                | '\u{2028}'
                | '\u{2029}'
        ),
    }
}

/// `text.replace(re, replace)` for [`path_pattern`]; None when nothing of `text` is the path.
fn replace_paths(re: &Regex, text: &str, replace: impl Fn(&str) -> String) -> Option<String> {
    let step = |from: usize| text[from..].chars().next().map_or(1, char::len_utf8);
    let mut out = String::new();
    let mut last = 0;
    let mut at = 0;
    let mut any = false;
    while at <= text.len() {
        let Some(hit) = re.find_at(text, at) else {
            break;
        };
        if !ends_path(text[hit.end()..].chars().next()) {
            at = hit.start() + step(hit.start());
            continue;
        }
        any = true;
        out.push_str(&text[last..hit.start()]);
        out.push_str(&replace(hit.as_str()));
        last = hit.end();
        at = if hit.is_empty() {
            hit.end() + step(hit.end())
        } else {
            hit.end()
        };
    }
    if !any {
        return None;
    }
    out.push_str(&text[last..]);
    Some(out)
}

/// Every character of `s` fits in one byte (latin1): a path a non-UTF-8 file can hold byte for byte.
fn one_byte(s: &str) -> bool {
    s.chars().all(|ch| ch as u32 <= 0xff)
}

/// `${path}${suffix}`.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut out = path.as_os_str().to_os_string();
    out.push(suffix);
    PathBuf::from(out)
}

/// A free backup name beside `path`: "<name>.playout-old", then "-2", "-3"…
async fn free_backup_name(path: &Path) -> PathBuf {
    let mut i: u64 = 1;
    loop {
        let name = if i == 1 {
            with_suffix(path, ".playout-old")
        } else {
            with_suffix(path, &format!(".playout-old-{i}"))
        };
        if stat_or_null(&name).await.is_none() {
            return name;
        }
        i += 1;
    }
}

static LOG_NAME: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)log"));

/// The moved app's small settings files that name its old folder (Quiver's selected_executable.txt, a game's
/// launcher settings) name the new one: each changed file is kept first as "<name>.playout-old". Logs, big files and
/// binary files are left alone. Returns the files changed.
pub async fn rewrite_old_paths(
    dir: impl AsRef<Path>,
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
) -> anyhow::Result<Vec<PathBuf>> {
    let pattern = path_pattern(from.as_ref())?;
    let from = resolve(from.as_ref()).to_string_lossy().into_owned();
    let to = resolve(to.as_ref()).to_string_lossy().into_owned();
    let mut changed: Vec<PathBuf> = Vec::new();
    let files = list_files(
        dir.as_ref(),
        ListFilesOptions {
            max_depth: Some(3),
            ..Default::default()
        },
    )
    .await;
    for f in &files {
        let key: &str = &f.key;
        // `key.slice(key.lastIndexOf('.'))`: a name without a dot has no extension here either.
        let ext = key.rfind('.').map_or("", |at| &key[at..]);
        if !CONFIG_EXTENSIONS.contains(&ext)
            || f.size as u64 > MAX_CONFIG_BYTES
            || LOG_NAME.is_match(key_name(key))
        {
            continue;
        }
        let path = PathBuf::from(&f.path);
        let Ok(buf) = tokio::fs::read(&path).await else {
            continue;
        };
        if buf.contains(&0) {
            continue;
        }
        // UTF-8 is read as UTF-8; any other file (an ANSI .ini) byte for byte as latin1, so every byte but the
        // path's own is written back exactly as it was. A path that does not fit in one byte per character is then
        // left alone.
        let (text, latin1) = match String::from_utf8(buf) {
            Ok(text) => (text, false),
            Err(err) => {
                if !one_byte(&from) || !one_byte(&to) {
                    continue;
                }
                let text: String = err.as_bytes().iter().map(|&b| b as char).collect();
                (text, true)
            }
        };
        let replaced = replace_paths(&pattern, &text, |hit| {
            let sep = if hit.contains(r"\\") {
                r"\\"
            } else if hit.contains('/') {
                "/"
            } else {
                r"\"
            };
            SEPARATORS.split(&to).collect::<Vec<_>>().join(sep)
        });
        let Some(next) = replaced else {
            continue;
        };
        if next == text {
            continue;
        }
        // Always kept first, under a name that is free (an earlier backup stays as it is).
        tokio::fs::copy(&path, free_backup_name(&path).await).await?;
        let bytes: Vec<u8> = if latin1 {
            next.chars().map(|ch| ch as u32 as u8).collect()
        } else {
            next.into_bytes()
        };
        tokio::fs::write(&path, bytes).await?;
        changed.push(path);
    }
    Ok(changed)
}

static LEADING_SEPARATORS: LazyLock<Regex> = LazyLock::new(|| re(r"^[\\/]+"));

/// `path` (inside `from`) at the same place inside `to`; None when it is not inside `from`.
pub fn rebase_into(
    path: impl AsRef<Path>,
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
) -> Option<PathBuf> {
    let p = resolve(path);
    let f = resolve(from);
    if !is_inside(&f, &p) {
        return None;
    }
    // `p.slice(f.length)`: counted in UTF-16 units, as the TypeScript did.
    let p_units: Vec<u16> = p.to_string_lossy().encode_utf16().collect();
    let skip = utf16_len(&f.to_string_lossy()).min(p_units.len());
    let rest = String::from_utf16_lossy(&p_units[skip..]);
    let rest = LEADING_SEPARATORS.replace(&rest, "");
    let base = resolve(to);
    Some(if rest.is_empty() {
        base
    } else {
        base.join(&*rest)
    })
}
