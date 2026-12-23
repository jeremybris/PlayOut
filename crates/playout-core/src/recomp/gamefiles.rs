// The player's own game files for a recompilation: which ones it asks for (catalog needs, or the developer's own
// `recomplauncher.json` next to the release), which library file or folder fits each one, whether a picked file is a
// known good dump (hashing it once), and how they reach the recomp at launch (a command-line argument, an
// environment variable, or a copy into a folder of the install). Behaviour follows RecompLauncher's "game" / named
// inputs format (docs/DEVELOPERS.md, docs/SETUP-INPUTS.md), reimplemented here; nothing of the recomp is run.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use anyhow::anyhow;
use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::{IndexMap, IndexSet};
use md5::Md5;
use parking_lot::Mutex;
use playout_shared::recomp::{
    GameFileAccepts, GameFileHash, GameFileHashAlgo, GameFileHow, GameFileNeed, GameFileNeedKind,
    GameFileSource, GameFileState, GameFileVerified, InstalledRecomp, RecompEntry,
    RecompGameFileChoice,
};
use playout_shared::translate_vars;
use playout_shared::types::{Game, LaunchSpec};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use crate::convert::god::locale_compare;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::fs::{list_dir, StatsExt};
use crate::util::hash::crc32_update;
use crate::util::paths::{is_inside, lexical_normalize, normalize_path, resolve};
use crate::util::real_fs::{rm, RmOptions};
use crate::util::text::js_trim;

/// 'match' | 'mismatch' | 'unverified'.
pub type VerifyResult = GameFileVerified;
type HashAlgo = GameFileHashAlgo;

/// Files bigger than this are not hashed (a whole Blu-ray image would take minutes); they count as unverified.
pub const MAX_VERIFY_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// The developer profile RecompLauncher reads next to a release.
pub const DEVELOPER_PROFILE: &str = "recomplauncher.json";
const MAX_PROFILE_BYTES: u64 = 1024 * 1024;

// ---------------------------------------------------------------------------
// Node's `path`, on text
// ---------------------------------------------------------------------------

/// `path.extname` (either separator ends a folder name; a name that only starts with a dot has none).
fn extname(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['\\', '/']);
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    match base.rfind('.') {
        Some(at) if at > 0 && base != ".." => &base[at..],
        _ => "",
    }
}

/// `path.basename`.
fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `path.isAbsolute`: Windows' rule on Windows (a separator first, or a drive followed by one), '/' first elsewhere.
fn is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    if cfg!(windows) {
        match bytes.first() {
            Some(b'/' | b'\\') => true,
            Some(first) => {
                first.is_ascii_alphabetic()
                    && bytes.get(1) == Some(&b':')
                    && matches!(bytes.get(2), Some(b'/' | b'\\'))
            }
            None => false,
        }
    } else {
        bytes.first() == Some(&b'/')
    }
}

/// The parts as one path: a later absolute part replaces what came before it, an empty part counts for nothing.
fn push_parts(parts: &[&str]) -> PathBuf {
    let mut out = PathBuf::new();
    for part in parts.iter().filter(|p| !p.is_empty()) {
        out.push(part);
    }
    out
}

/// `path.resolve(...parts)`.
fn resolve_parts(parts: &[&str]) -> PathBuf {
    resolve(push_parts(parts))
}

/// `path.join(...parts)`: joined and normalized.
fn join_text(parts: &[&str]) -> String {
    // Joined as text: `join` never lets a part replace the ones before it, and the first keeps its root ("/home/me" on
    // Linux, a network share on Windows).
    let joined = parts
        .iter()
        .copied()
        .filter(|p| !p.is_empty())
        .collect::<Vec<&str>>()
        .join(std::path::MAIN_SEPARATOR_STR);
    lexical_normalize(joined).to_string_lossy().into_owned()
}

/// `parsePath(resolve(path)).root`: the drive (or share) and its separator.
fn root_of(path: &Path) -> String {
    let resolved = resolve(path);
    let mut root = String::new();
    for component in resolved.components() {
        match component {
            Component::Prefix(prefix) => root.push_str(&prefix.as_os_str().to_string_lossy()),
            Component::RootDir => root.push(std::path::MAIN_SEPARATOR),
            _ => break,
        }
    }
    root
}

/// A text that is there and not empty (JavaScript's truthiness of `string | null | undefined`).
fn truthy(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|t| !t.is_empty())
}

// ---------------------------------------------------------------------------
// The parts of an entry and an install these functions read (`Pick<RecompEntry, ...>`, `Pick<InstalledRecomp, ...>`)
// ---------------------------------------------------------------------------

/// `Pick<RecompEntry, 'needs'>`: a catalog entry, or its needs alone.
pub trait EntryNeeds {
    fn needs(&self) -> &[GameFileNeed];
}

impl EntryNeeds for RecompEntry {
    fn needs(&self) -> &[GameFileNeed] {
        &self.needs
    }
}

impl EntryNeeds for [GameFileNeed] {
    fn needs(&self) -> &[GameFileNeed] {
        self
    }
}

impl EntryNeeds for Vec<GameFileNeed> {
    fn needs(&self) -> &[GameFileNeed] {
        self
    }
}

/// `Pick<InstalledRecomp, 'dir'>`: an installed recompilation, or its folder alone.
pub trait InstalledDir {
    fn dir(&self) -> &str;
}

impl InstalledDir for InstalledRecomp {
    fn dir(&self) -> &str {
        &self.dir
    }
}

impl InstalledDir for str {
    fn dir(&self) -> &str {
        self
    }
}

impl InstalledDir for String {
    fn dir(&self) -> &str {
        self
    }
}

/// `Pick<GameFileNeed, 'hashes'>`: a need (or a state), or its known dumps alone.
pub trait NeedHashes {
    fn hashes(&self) -> &[GameFileHash];
}

impl NeedHashes for GameFileNeed {
    fn hashes(&self) -> &[GameFileHash] {
        &self.hashes
    }
}

impl NeedHashes for GameFileState {
    fn hashes(&self) -> &[GameFileHash] {
        &self.need.hashes
    }
}

impl NeedHashes for [GameFileHash] {
    fn hashes(&self) -> &[GameFileHash] {
        self
    }
}

impl NeedHashes for Vec<GameFileHash> {
    fn hashes(&self) -> &[GameFileHash] {
        self
    }
}

// ---------------------------------------------------------------------------
// States
// ---------------------------------------------------------------------------

/// Each need of the entry with what is in use for it: the user's pick (or an earlier library choice) stored on the
/// install, else a fitting file from the library. `verified` holds results of `verify_game_file` by path.
/// A need is ready when it is optional, the recomp asks for it itself ('self' / 'none'), or a path is set and is not
/// a library file known to be the wrong dump (an explicit pick of a mismatching file is respected: some recomps
/// accept other revisions, and the page shows the mismatch).
pub fn game_file_states<E: EntryNeeds + ?Sized>(
    entry: &E,
    installed: Option<&InstalledRecomp>,
    library_files: &[String],
    verified: &HashMap<String, VerifyResult>,
) -> Vec<GameFileState> {
    let base: Vec<GameFileState> = entry
        .needs()
        .iter()
        .filter(|n| n.how != GameFileHow::None)
        .map(|need| {
            let chosen = installed.and_then(|i| i.game_files.get(&need.id));
            with_path(
                need,
                chosen.map(|c| c.path.clone()),
                chosen.map(|c| c.source),
                verified,
            )
        })
        .collect();
    let picks = auto_pick(&base, library_files);
    base.into_iter()
        .map(|s| match picks.get(&s.need.id) {
            Some(pick) => with_path(
                &s.need,
                Some(pick.path.clone()),
                Some(pick.source),
                verified,
            ),
            None => s,
        })
        .collect()
}

fn with_path(
    need: &GameFileNeed,
    path: Option<String>,
    source: Option<GameFileSource>,
    verified: &HashMap<String, VerifyResult>,
) -> GameFileState {
    let set = truthy(&path).is_some();
    let v = if set {
        path.as_ref().and_then(|p| verified.get(p).copied())
    } else {
        None
    };
    let ready = is_ready(need, path.as_deref(), source, v);
    GameFileState {
        need: need.clone(),
        path,
        source: if set { source } else { None },
        verified: v,
        ready,
    }
}

fn is_ready(
    need: &GameFileNeed,
    path: Option<&str>,
    source: Option<GameFileSource>,
    verified: Option<VerifyResult>,
) -> bool {
    if need.optional || need.how == GameFileHow::Self_ || need.how == GameFileHow::None {
        return true;
    }
    if path.is_none_or(str::is_empty) {
        return false;
    }
    !(source == Some(GameFileSource::Library) && verified == Some(GameFileVerified::Mismatch))
}

/// States whose file or folder is gone from disk (moved, drive unplugged) lose their path, so the page asks again
/// instead of the launch failing inside the recomp.
pub async fn drop_missing_paths(states: &[GameFileState]) -> Vec<GameFileState> {
    futures::future::join_all(states.iter().map(|s| async move {
        let Some(path) = truthy(&s.path) else {
            return s.clone();
        };
        let fits = match tokio::fs::metadata(path).await {
            Ok(st) => {
                if st.is_dir() {
                    s.need.accepts != GameFileAccepts::File
                } else {
                    s.need.accepts != GameFileAccepts::Folder
                }
            }
            Err(_) => false,
        };
        if fits {
            return s.clone();
        }
        GameFileState {
            need: s.need.clone(),
            path: None,
            source: None,
            verified: None,
            ready: is_ready(&s.need, None, None, None),
        }
    }))
    .await
}

// ---------------------------------------------------------------------------
// Library files
// ---------------------------------------------------------------------------

/// The library's copy of a game that can serve as a recomp's game file: a ROM / disc image for emulated games, the
/// install folder for PC games (source ports want the original's data folder). .m3u / .cue companions are not
/// listed: the recomps want the image itself.
pub fn library_files_for(game: &Game) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |p: Option<&str>| {
        let Some(p) = p.filter(|p| !p.is_empty()) else {
            return;
        };
        if !out.iter().any(|o| normalize_path(o) == normalize_path(p)) {
            out.push(p.to_string());
        }
    };
    add(game.rom_path.as_deref());
    if let LaunchSpec::Emulator { rom_path, .. } = &game.launch {
        add(Some(rom_path.as_str()));
    }
    if game.source.as_str() != "rom" {
        add(game.install_dir.as_deref());
    }
    out
}

static FILE_EXTENSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\.[a-z0-9]{1,5}$").expect("static regex"));

/// A library path that names a file (it has a real extension: letters, not a version number like "Game 1.0").
fn looks_like_file(path: &str) -> bool {
    let ext = extname(path).to_lowercase();
    FILE_EXTENSION.is_match(&ext) && ext.chars().any(|c| c.is_ascii_lowercase())
}

fn fits_need(need: &GameFileNeed, path: &str) -> bool {
    if looks_like_file(path) {
        if need.accepts == GameFileAccepts::Folder {
            return false;
        }
        let ext = extname(path).to_lowercase();
        return need.formats.is_empty() || need.formats.contains(&ext);
    }
    need.accepts != GameFileAccepts::File
}

/// Library files for the needs nothing is set for yet: only 'game' needs (a ROM is never a BIOS or an update), a
/// file whose extension the need accepts (any, when it lists none) or a folder for needs that take folders. One
/// library path serves one need at most.
pub fn auto_pick(
    states: &[GameFileState],
    library_files: &[String],
) -> IndexMap<String, RecompGameFileChoice> {
    let mut out: IndexMap<String, RecompGameFileChoice> = IndexMap::new();
    let mut used: HashSet<String> = states
        .iter()
        .filter_map(|s| truthy(&s.path))
        .map(normalize_path)
        .collect();
    for s in states {
        if truthy(&s.path).is_some()
            || s.need.kind != GameFileNeedKind::Game
            || s.need.how == GameFileHow::None
        {
            continue;
        }
        let Some(hit) = library_files
            .iter()
            .find(|p| !used.contains(&normalize_path(p)) && fits_need(&s.need, p))
        else {
            continue;
        };
        // `if (!hit) continue`: an empty path is no file.
        if hit.is_empty() {
            continue;
        }
        used.insert(normalize_path(hit));
        out.insert(
            s.need.id.clone(),
            RecompGameFileChoice {
                path: hit.clone(),
                source: GameFileSource::Library,
            },
        );
    }
    out
}

// ---------------------------------------------------------------------------
// Verification
// ---------------------------------------------------------------------------

/// Digests computed for one file version (path + size + mtime), by algorithm.
pub type DigestCache = IndexMap<String, IndexMap<GameFileHashAlgo, String>>;

/// Whether the file is one of the need's known good dumps. The file is read once for every algorithm the need lists;
/// digests are kept in `cache` by path, size and modification time, so a later check of the same file (another need,
/// the next launch) costs nothing. Folders, missing files, files over 8 GB and needs without hashes are 'unverified'.
///
/// PORT-NOTE: the cache is behind a lock (the original shared one `Map` between calls running at once); it is never
/// held while the file is read.
pub async fn verify_game_file<N: NeedHashes + ?Sized>(
    path: &str,
    need: &N,
    cache: Option<&Mutex<DigestCache>>,
) -> VerifyResult {
    let hashes: Vec<&GameFileHash> = need
        .hashes()
        .iter()
        .filter(|h| !js_trim(&h.value).is_empty())
        .collect();
    if hashes.is_empty() {
        return GameFileVerified::Unverified;
    }
    let Ok(st) = tokio::fs::metadata(path).await else {
        return GameFileVerified::Unverified;
    };
    if !st.is_file() || st.len() > MAX_VERIFY_BYTES {
        return GameFileVerified::Unverified;
    }
    let key = format!(
        "{}|{}|{}",
        normalize_path(path),
        st.len(),
        st.mtime_ms().round() as i64
    );
    let mut known: IndexMap<HashAlgo, String> = cache
        .and_then(|c| c.lock().get(&key).cloned())
        .unwrap_or_default();
    let mut wanted: Vec<HashAlgo> = Vec::new();
    for h in &hashes {
        let have = known.get(&h.algo).is_some_and(|d| !d.is_empty());
        if !have && !wanted.contains(&h.algo) {
            wanted.push(h.algo);
        }
    }
    if !wanted.is_empty() {
        let Some(fresh) = digest_file(path, &wanted).await else {
            return GameFileVerified::Unverified;
        };
        for (algo, digest) in fresh {
            known.insert(algo, digest);
        }
        if let Some(cache) = cache {
            cache.lock().insert(key, known.clone());
        }
    }
    let matched = hashes
        .iter()
        .any(|h| known.get(&h.algo) == Some(&normalize_hex(h.algo, &h.value)));
    if matched {
        GameFileVerified::Match
    } else {
        GameFileVerified::Mismatch
    }
}

fn normalize_hex(algo: HashAlgo, value: &str) -> String {
    let lower = js_trim(value).to_lowercase();
    let hex = lower.strip_prefix("0x").unwrap_or(&lower);
    if algo == GameFileHashAlgo::Crc32 {
        format!("{hex:0>8}")
    } else {
        hex.to_string()
    }
}

async fn digest_file(path: &str, algos: &[HashAlgo]) -> Option<IndexMap<HashAlgo, String>> {
    let mut sha1 = algos.contains(&GameFileHashAlgo::Sha1).then(Sha1::new);
    let mut md5 = algos.contains(&GameFileHashAlgo::Md5).then(Md5::new);
    let mut sha256 = algos.contains(&GameFileHashAlgo::Sha256).then(Sha256::new);
    let want_crc = algos.contains(&GameFileHashAlgo::Crc32);
    let mut crc: u32 = 0;
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf).await.ok()?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        if let Some(h) = sha1.as_mut() {
            h.update(chunk);
        }
        if let Some(h) = md5.as_mut() {
            h.update(chunk);
        }
        if let Some(h) = sha256.as_mut() {
            h.update(chunk);
        }
        if want_crc {
            crc = crc32_update(crc, chunk);
        }
    }
    let mut out: IndexMap<HashAlgo, String> = IndexMap::new();
    for algo in algos {
        match algo {
            GameFileHashAlgo::Sha1 => {
                if let Some(h) = sha1.take() {
                    out.insert(*algo, hex::encode(h.finalize()));
                }
            }
            GameFileHashAlgo::Md5 => {
                if let Some(h) = md5.take() {
                    out.insert(*algo, hex::encode(h.finalize()));
                }
            }
            GameFileHashAlgo::Sha256 => {
                if let Some(h) = sha256.take() {
                    out.insert(*algo, hex::encode(h.finalize()));
                }
            }
            GameFileHashAlgo::Crc32 => {}
        }
    }
    if want_crc {
        out.insert(GameFileHashAlgo::Crc32, format!("{crc:08x}"));
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Launch
// ---------------------------------------------------------------------------

/// A file (or folder) to place into the install before starting (`LaunchPrep.copies[]`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LaunchCopy {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LaunchPrep {
    /// Arguments for the game files, appended after the recomp's own.
    pub args: Vec<String>,
    pub env: IndexMap<String, String>,
    /// Files (or folders) to place into the install before starting.
    pub copies: Vec<LaunchCopy>,
    /// Required needs that are not ready: the launch stops and the page asks for them.
    pub missing: Vec<GameFileState>,
}

/// How the chosen game files reach the recomp. 'flag' needs become `[flag, path]` (`[path]` for a bare argument,
/// `[flag + path]` when the flag ends with "=" as in "--game="), 'env' needs an environment variable, 'folder' needs
/// a copy into `<install>/<folder>/<fileName or the file's own name>` (never outside the install). 'self' needs are
/// left to the recomp's own picker and never block.
///
/// `entry` (`Pick<RecompEntry, 'id'>`) is not read, as in the original.
pub fn prepare_launch<E: ?Sized, I: InstalledDir + ?Sized>(
    _entry: &E,
    installed: &I,
    states: &[GameFileState],
) -> LaunchPrep {
    let install_dir = installed.dir();
    let mut prep = LaunchPrep::default();
    for s in states {
        if s.need.how == GameFileHow::None || s.need.how == GameFileHow::Self_ {
            continue;
        }
        let path = match truthy(&s.path) {
            Some(path) if s.ready => path,
            _ => {
                if !s.ready {
                    prep.missing.push(s.clone());
                }
                continue;
            }
        };
        match s.need.how {
            GameFileHow::Flag => {
                let flag = s.need.flag.as_deref().unwrap_or("");
                if flag.is_empty() {
                    prep.args.push(path.to_string());
                } else if flag.ends_with('=') {
                    prep.args.push(format!("{flag}{path}"));
                } else {
                    prep.args.push(flag.to_string());
                    prep.args.push(path.to_string());
                }
            }
            GameFileHow::Env => {
                if let Some(name) = truthy(&s.need.env) {
                    prep.env.insert(name.to_string(), path.to_string());
                }
            }
            GameFileHow::Folder => {
                // `into_folder`: the picked folder's files go straight into `folder` (the install itself for '.'),
                // else the pick goes in under its own (or the catalog's) name.
                let into_folder = s.need.into_folder.unwrap_or(false);
                let folder = s.need.folder.as_deref().unwrap_or("");
                let to = if into_folder {
                    resolve_parts(&[install_dir, folder])
                } else {
                    let name = match &s.need.file_name {
                        Some(name) => name.clone(),
                        None => basename(path),
                    };
                    resolve_parts(&[install_dir, folder, name.as_str()])
                };
                // A catalog folder like "../x" must never place files outside the install.
                if !is_inside(install_dir, &to)
                    || (!into_folder && normalize_path(&to) == normalize_path(install_dir))
                {
                    continue;
                }
                // The pick is the target (nothing to copy), or one holds the other: a folder holding the target (the
                // install itself, or a folder above it) would be copied into its own copy without end.
                let from = resolve(path);
                if is_inside(&from, &to) || is_inside(&to, &from) {
                    continue;
                }
                prep.copies.push(LaunchCopy {
                    from: path.to_string(),
                    to: to.to_string_lossy().into_owned(),
                });
            }
            GameFileHow::None | GameFileHow::Self_ => {}
        }
    }
    prep
}

/// Put the game files in place: a hard link when source and target share a volume (instant, no extra space), else a
/// copy (through a temporary name, so an interrupted copy is never taken for the real file). A target that already
/// has the source's size and modification time is left alone. Folders are copied file by file the same way.
pub async fn apply_copies(copies: &[LaunchCopy], log: &Logger) -> anyhow::Result<()> {
    for c in copies {
        let from = Path::new(&c.from);
        let to = Path::new(&c.to);
        let st = tokio::fs::metadata(from).await?;
        if st.is_dir() {
            place_folder(from.to_path_buf(), to.to_path_buf(), log, to.to_path_buf()).await?;
        } else {
            place_file(from, to, &st, log).await?;
        }
    }
    Ok(())
}

fn place_folder<'a>(
    from: PathBuf,
    to: PathBuf,
    log: &'a Logger,
    root: PathBuf,
) -> BoxFuture<'a, anyhow::Result<()>> {
    async move {
        // Never into itself: a source holding the destination would be copied into its own copy without end.
        if is_inside(resolve(&from), resolve(&root)) || is_inside(resolve(&root), resolve(&from)) {
            return Err(anyhow!(t_main(
                "mainRecomp.files.nested",
                Some(&translate_vars! {
                    "picked" => from.to_string_lossy(),
                    "folder" => root.to_string_lossy(),
                })
            )));
        }
        tokio::fs::create_dir_all(&to).await?;
        let mut entries = tokio::fs::read_dir(&from).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let src = from.join(&name);
            let dst = to.join(&name);
            if is_inside(resolve(&src), resolve(&root)) {
                continue;
            }
            // The listing's own type: a link is neither a folder nor a file, and is left out.
            let Ok(kind) = entry.file_type().await else {
                continue;
            };
            if kind.is_dir() {
                place_folder(src, dst, log, root.clone()).await?;
            } else if kind.is_file() {
                let st = tokio::fs::metadata(&src).await?;
                place_file(&src, &dst, &st, log).await?;
            }
        }
        Ok(())
    }
    .boxed()
}

fn same_volume(a: &Path, b: &Path) -> bool {
    root_of(a).to_lowercase() == root_of(b).to_lowercase()
}

/// `fs.utimes(path, atime, mtime)`.
fn set_file_times(path: &Path, st: &std::fs::Metadata) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_WRITE_ATTRIBUTES: enough to set the times, and granted on a read-only file (a copy keeps that mark).
        options.access_mode(0x0100);
    }
    #[cfg(not(windows))]
    {
        options.read(true);
    }
    let file = options.open(path)?;
    let mut times = std::fs::FileTimes::new().set_modified(st.modified()?);
    if let Ok(accessed) = st.accessed() {
        times = times.set_accessed(accessed);
    }
    file.set_times(times)
}

const RM_FORCE: RmOptions = RmOptions {
    recursive: false,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};

async fn place_file(
    from: &Path,
    to: &Path,
    st: &std::fs::Metadata,
    log: &Logger,
) -> anyhow::Result<()> {
    let existing = tokio::fs::metadata(to).await.ok();
    if let Some(existing) = &existing {
        if existing.is_dir() {
            return Err(anyhow!(t_main(
                "mainRecomp.files.folderInTheWay",
                Some(&translate_vars! { "path" => to.to_string_lossy() })
            )));
        }
        // FAT / network shares keep 2-second times
        if existing.len() == st.len() && (existing.mtime_ms() - st.mtime_ms()).abs() < 2000.0 {
            return Ok(());
        }
    }
    if let Some(parent) = to.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let tmp = {
        let mut tmp = to.as_os_str().to_os_string();
        tmp.push(".playout-tmp");
        PathBuf::from(tmp)
    };
    rm(&tmp, RM_FORCE).await?;
    let mut linked = false;
    if same_volume(from, to) {
        // On failure: not NTFS, a different volume behind a mount point, or no permission: copy instead.
        linked = tokio::fs::hard_link(from, &tmp).await.is_ok();
    }
    if !linked {
        tokio::fs::copy(from, &tmp).await?;
        let (tmp_path, source) = (tmp.clone(), st.clone());
        crate::main_process::spawn_blocking(move || set_file_times(&tmp_path, &source)).await??;
    }
    let placed: std::io::Result<()> = async {
        rm(to, RM_FORCE).await?;
        tokio::fs::rename(&tmp, to).await
    }
    .await;
    if let Err(err) = placed {
        let _ = rm(&tmp, RM_FORCE).await;
        return Err(err.into());
    }
    log.info(format!(
        "{} game file {} -> {}",
        if linked { "Linked" } else { "Copied" },
        from.display(),
        to.display()
    ));
    Ok(())
}

// ---------------------------------------------------------------------------
// Developer profile (recomplauncher.json)
// ---------------------------------------------------------------------------

/// `DeveloperProfile.start`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DeveloperProfileStart {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<IndexMap<String, String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DeveloperProfile {
    /// What the recomp asks for, translated to PlayOut's needs.
    pub needs: Vec<GameFileNeed>,
    /// Save folders / files as the developer wrote them: templates with {install}, {local}, {config}, {documents},
    /// {home}.
    pub saves: Vec<String>,
    /// The program to start (relative to the install: the first listed one that exists) and its own arguments and
    /// environment, with path tokens filled in. Arguments that carried a game file ({game}, {input:id}) are taken
    /// out here: they come back from `prepare_launch` as the needs' flags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<DeveloperProfileStart>,
}

// The profile's schema (zod in the original), read leniently over the parsed JSON: unknown fields are ignored, a
// section that does not fit is dropped where the schema said `.catch(...)`, and only `format` decides the whole file.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileGameKind {
    Iso,
    Folder,
    IsoOrFolder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileUpdateAccepts {
    File,
    Folder,
    FileOrFolder,
}

#[derive(Debug, Clone)]
struct ProfileDump {
    crc32: String,
}

#[derive(Debug, Clone)]
struct ProfileUpdate {
    into: String,
    label: String,
    accepts: Option<ProfileUpdateAccepts>,
    optional: Option<bool>,
    name: Option<String>,
    sha256: Option<String>,
}

#[derive(Debug, Clone)]
struct ProfileGame {
    kind: Option<ProfileGameKind>,
    label: Option<String>,
    check: Option<Map<String, Value>>,
    dumps: Option<Vec<ProfileDump>>,
    update: Option<ProfileUpdate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileInputRole {
    Game,
    Disc,
    Dlc,
    Update,
    Key,
    Runtime,
}

#[derive(Debug, Clone)]
struct ProfileFormat {
    /// 'file' (else 'folder').
    file: bool,
    extensions: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
struct ProfileInput {
    id: String,
    label: String,
    role: Option<ProfileInputRole>,
    optional: Option<bool>,
    shared: Option<String>,
    destination: Option<String>,
    formats: Option<Vec<ProfileFormat>>,
}

#[derive(Debug, Clone)]
struct ProfileStart {
    /// `program`: a list, or one name.
    programs: Vec<String>,
    args: Option<Vec<String>>,
    env: Option<IndexMap<String, String>>,
}

#[derive(Debug, Clone)]
struct ProfilePlace {
    path: String,
    if_: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct Profile {
    game: Option<ProfileGame>,
    /// A broken input is `None` (`.nullable().catch(null)`).
    inputs: Option<Vec<Option<ProfileInput>>>,
    start: Option<ProfileStart>,
    saves: Option<Vec<String>>,
    /// `folders.saves` (the only folder list read).
    folder_saves: Option<Vec<ProfilePlace>>,
    /// Each game's `saves` (a broken game is `{}`).
    games: Option<Vec<Option<Vec<String>>>>,
}

/// The value did not fit the schema.
struct Invalid;

/// `z.string().optional()`.
fn opt_text(object: &Map<String, Value>, key: &str) -> Result<Option<String>, Invalid> {
    match object.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(Invalid),
    }
}

/// `z.string()`.
fn text_of(object: &Map<String, Value>, key: &str) -> Result<String, Invalid> {
    opt_text(object, key)?.ok_or(Invalid)
}

/// `z.boolean().optional()`.
fn opt_bool(object: &Map<String, Value>, key: &str) -> Result<Option<bool>, Invalid> {
    match object.get(key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(Invalid),
    }
}

/// `z.array(z.string())`.
fn text_list(value: &Value) -> Result<Vec<String>, Invalid> {
    let Value::Array(items) = value else {
        return Err(Invalid);
    };
    items
        .iter()
        .map(|item| item.as_str().map(str::to_string).ok_or(Invalid))
        .collect()
}

/// `z.array(z.string()).optional()`.
fn opt_text_list(object: &Map<String, Value>, key: &str) -> Result<Option<Vec<String>>, Invalid> {
    object.get(key).map(text_list).transpose()
}

fn object_of(value: &Value) -> Result<&Map<String, Value>, Invalid> {
    value.as_object().ok_or(Invalid)
}

fn parse_dumps(value: &Value) -> Result<Vec<ProfileDump>, Invalid> {
    let Value::Array(items) = value else {
        return Err(Invalid);
    };
    items
        .iter()
        .map(|item| {
            let object = object_of(item)?;
            opt_text(object, "name")?;
            match object.get("size") {
                None | Some(Value::Number(_)) => {}
                Some(_) => return Err(Invalid),
            }
            Ok(ProfileDump {
                crc32: text_of(object, "crc32")?,
            })
        })
        .collect()
}

fn parse_update(value: &Value) -> Result<ProfileUpdate, Invalid> {
    let object = object_of(value)?;
    Ok(ProfileUpdate {
        into: text_of(object, "into")?,
        label: text_of(object, "label")?,
        accepts: match opt_text(object, "accepts")?.as_deref() {
            None => None,
            Some("file") => Some(ProfileUpdateAccepts::File),
            Some("folder") => Some(ProfileUpdateAccepts::Folder),
            Some("file or folder") => Some(ProfileUpdateAccepts::FileOrFolder),
            Some(_) => return Err(Invalid),
        },
        optional: opt_bool(object, "optional")?,
        name: opt_text(object, "name")?,
        sha256: opt_text(object, "sha256")?,
    })
}

fn parse_game(value: &Value) -> Result<ProfileGame, Invalid> {
    let object = object_of(value)?;
    Ok(ProfileGame {
        kind: match opt_text(object, "kind")?.as_deref() {
            None => None,
            Some("iso") => Some(ProfileGameKind::Iso),
            Some("folder") => Some(ProfileGameKind::Folder),
            Some("iso_or_folder") => Some(ProfileGameKind::IsoOrFolder),
            Some(_) => return Err(Invalid),
        },
        label: opt_text(object, "label")?,
        check: match object.get("check") {
            None => None,
            Some(Value::Object(check)) => Some(check.clone()),
            Some(_) => return Err(Invalid),
        },
        dumps: object.get("dumps").and_then(|v| parse_dumps(v).ok()),
        update: object.get("update").and_then(|v| parse_update(v).ok()),
    })
}

static INPUT_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,64}$").expect("static regex"));

fn parse_input(value: &Value) -> Result<ProfileInput, Invalid> {
    let object = object_of(value)?;
    let id = text_of(object, "id")?;
    if !INPUT_ID.is_match(&id) {
        return Err(Invalid);
    }
    let formats = match object.get("formats") {
        None => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(|item| {
                    let format = object_of(item)?;
                    Ok(ProfileFormat {
                        file: match format.get("type").and_then(Value::as_str) {
                            Some("file") => true,
                            Some("folder") => false,
                            _ => return Err(Invalid),
                        },
                        extensions: opt_text_list(format, "extensions")?,
                    })
                })
                .collect::<Result<Vec<ProfileFormat>, Invalid>>()?,
        ),
        Some(_) => return Err(Invalid),
    };
    Ok(ProfileInput {
        id,
        label: text_of(object, "label")?,
        role: match opt_text(object, "role")?.as_deref() {
            None => None,
            Some("game") => Some(ProfileInputRole::Game),
            Some("disc") => Some(ProfileInputRole::Disc),
            Some("dlc") => Some(ProfileInputRole::Dlc),
            Some("update") => Some(ProfileInputRole::Update),
            Some("key") => Some(ProfileInputRole::Key),
            Some("runtime") => Some(ProfileInputRole::Runtime),
            Some(_) => return Err(Invalid),
        },
        optional: opt_bool(object, "optional")?,
        shared: opt_text(object, "shared")?,
        destination: opt_text(object, "destination")?,
        formats,
    })
}

fn parse_start(value: &Value) -> Result<ProfileStart, Invalid> {
    let object = object_of(value)?;
    let programs = match object.get("program") {
        Some(Value::String(one)) => vec![one.clone()],
        Some(list) => text_list(list)?,
        None => return Err(Invalid),
    };
    let env = match object.get("env") {
        None => None,
        Some(Value::Object(env)) => Some(
            env.iter()
                .map(|(name, value)| {
                    value
                        .as_str()
                        .map(|v| (name.clone(), v.to_string()))
                        .ok_or(Invalid)
                })
                .collect::<Result<IndexMap<String, String>, Invalid>>()?,
        ),
        Some(_) => return Err(Invalid),
    };
    Ok(ProfileStart {
        programs,
        args: opt_text_list(object, "args")?,
        env,
    })
}

fn parse_places(value: &Value) -> Result<Vec<ProfilePlace>, Invalid> {
    let Value::Array(items) = value else {
        return Err(Invalid);
    };
    items
        .iter()
        .map(|item| {
            let object = object_of(item)?;
            Ok(ProfilePlace {
                path: text_of(object, "path")?,
                if_: opt_text(object, "if")?,
            })
        })
        .collect()
}

/// The profile when it is one of format 1 (`profileSchema.safeParse`).
fn parse_profile(raw: &Value) -> Option<Profile> {
    let object = raw.as_object()?;
    if object.get("format").and_then(Value::as_f64) != Some(1.0) {
        return None;
    }
    Some(Profile {
        game: object.get("game").and_then(|v| parse_game(v).ok()),
        inputs: object
            .get("inputs")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(|item| parse_input(item).ok()).collect()),
        start: object.get("start").and_then(|v| parse_start(v).ok()),
        saves: object.get("saves").and_then(|v| text_list(v).ok()),
        folder_saves: object
            .get("folders")
            .and_then(Value::as_object)
            .and_then(|folders| folders.get("saves"))
            // `placesSchema.catch([])`.
            .map(|places| parse_places(places).unwrap_or_default()),
        games: object.get("games").and_then(Value::as_array).map(|games| {
            games
                .iter()
                .map(|game| {
                    // `.catch({})`: a game that does not fit is one without saves.
                    game.as_object()
                        .and_then(|game| opt_text_list(game, "saves").ok())
                        .flatten()
                })
                .collect()
        }),
    })
}

/// Windows variables a recomp may not set (RecompLauncher refuses them too).
static RESERVED_ENV: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(path|pathext|comspec|systemroot|windir|temp|tmp|userprofile|appdata|localappdata|homedrive|homepath)$",
    )
    .expect("static regex")
});

/// Read the developer's `recomplauncher.json` beside the release (the install folder, or one folder down for a
/// release that keeps its program in bin/). Tolerant: unknown fields are ignored, a broken section is dropped, and a
/// missing, oversized or non-format-1 file gives None so the catalog's description is used instead.
pub async fn read_developer_profile(install_dir: impl AsRef<Path>) -> Option<DeveloperProfile> {
    let install_dir = install_dir.as_ref();
    let file = find_profile(install_dir).await?;
    let bytes = tokio::fs::read(&file).await.ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let raw: Value = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(&*text)).ok()?;
    let parsed = parse_profile(&raw)?;
    Some(translate_profile(parsed, &install_dir.to_string_lossy()).await)
}

async fn find_profile(install_dir: &Path) -> Option<PathBuf> {
    async fn is_small_file(p: &Path) -> bool {
        tokio::fs::metadata(p)
            .await
            .is_ok_and(|st| st.is_file() && st.len() <= MAX_PROFILE_BYTES)
    }
    let direct = install_dir.join(DEVELOPER_PROFILE);
    if is_small_file(&direct).await {
        return Some(direct);
    }
    let mut dirs: Vec<String> = list_dir(install_dir)
        .await
        .into_iter()
        .filter(|d| d.is_directory())
        .map(|d| d.name)
        .collect();
    dirs.sort_by(|a, b| locale_compare(a, b));
    for name in dirs {
        let p = install_dir.join(name).join(DEVELOPER_PROFILE);
        if is_small_file(&p).await {
            return Some(p);
        }
    }
    None
}

/// `process.env.NAME || ...`: an unset or empty variable does not count.
fn env_text(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn path_tokens(install_dir: &str) -> Vec<(&'static str, String)> {
    let home = env_text("USERPROFILE").unwrap_or_else(|| {
        crate::util::paths::home_dir()
            .to_string_lossy()
            .into_owned()
    });
    vec![
        ("{install}", install_dir.to_string()),
        ("{documents}", join_text(&[home.as_str(), "Documents"])),
        (
            "{local}",
            env_text("LOCALAPPDATA")
                .unwrap_or_else(|| join_text(&[home.as_str(), "AppData", "Local"])),
        ),
        (
            "{config}",
            env_text("APPDATA")
                .unwrap_or_else(|| join_text(&[home.as_str(), "AppData", "Roaming"])),
        ),
        ("{home}", home.clone()),
        // The pad in use is not known before start; Xbox layout is the common case on Windows.
        ("{pad}", "xbox".to_string()),
    ]
}

fn fill_tokens(value: &str, tokens: &[(&'static str, String)]) -> String {
    let mut out = value.to_string();
    for (k, v) in tokens {
        out = out.replace(k, v);
    }
    out
}

/// Where one game file goes, from the start arguments / environment that mention its token.
enum Delivery {
    Flag(String),
    Env(String),
}

static CARRIES_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{(game|input:[^}]+)\}").expect("static regex"));

/// Take the arguments carrying `token` out of `args` and say how the file is passed: a lone token is a bare
/// argument, or the value of the flag before it ("--iso", "{game}"); "--game={game}" keeps "--game=" as the flag.
fn take_token(
    args: &mut Vec<String>,
    env: &mut IndexMap<String, String>,
    token: &str,
) -> Option<Delivery> {
    for i in 0..args.len() {
        if args[i] == token {
            if i > 0 {
                let prev = args[i - 1].clone();
                if !prev.is_empty() && prev.starts_with('-') && !CARRIES_TOKEN.is_match(&prev) {
                    args.drain(i - 1..=i);
                    return Some(Delivery::Flag(prev));
                }
            }
            args.remove(i);
            return Some(Delivery::Flag(String::new()));
        }
        if let Some(at) = args[i].find(token) {
            let a = args.remove(i);
            return Some(Delivery::Flag(a[..at].to_string()));
        }
    }
    let name = env
        .iter()
        .find(|(name, value)| value.contains(token) && !RESERVED_ENV.is_match(name))
        .map(|(name, _)| name.clone())?;
    env.shift_remove(&name);
    Some(Delivery::Env(name))
}

fn ext_list(exts: &[String]) -> Vec<String> {
    let unique: IndexSet<String> = exts
        .iter()
        .map(|e| format!(".{}", e.strip_prefix('.').unwrap_or(e).to_lowercase()))
        .collect();
    unique.into_iter().collect()
}

struct Destination {
    folder: String,
    file_name: String,
}

fn safe_destination(dest: &str) -> Option<Destination> {
    let d = dest.replace('\\', "/");
    if d.is_empty()
        || is_absolute(&d)
        || d.contains(':')
        || d.contains(['{', '}'])
        || d.ends_with('/')
    {
        return None;
    }
    if d.split('/').any(|p| p == ".." || p == "." || p.is_empty()) {
        return None;
    }
    Some(match d.rfind('/') {
        None => Destination {
            folder: String::new(),
            file_name: d,
        },
        Some(slash) => Destination {
            folder: d[..slash].to_string(),
            file_name: d[slash + 1..].to_string(),
        },
    })
}

static CRC32_HEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[0-9a-f]{8}$").expect("static regex"));
static SHA256_HEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[0-9a-f]{64}$").expect("static regex"));
/// Tokens of inputs a profile does not declare (or that were dropped).
static UNFILLED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{(game|input:[^}]*)\}").expect("static regex"));
static ENV_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]{0,63}$").expect("static regex"));
static EXE_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\.exe$").expect("static regex"));

/// The need as the start arguments / environment pass it, when they mention `token` (else left to the recomp).
fn deliver(
    args: &mut Vec<String>,
    env: &mut IndexMap<String, String>,
    token: &str,
    mut need: GameFileNeed,
) -> GameFileNeed {
    match take_token(args, env, token) {
        None => {}
        Some(Delivery::Flag(flag)) => {
            need.how = GameFileHow::Flag;
            need.flag = Some(flag);
        }
        Some(Delivery::Env(name)) => {
            need.how = GameFileHow::Env;
            // `{ ...need, env: d.env }` leaves `flag` as it was (never set here).
            need.env = Some(name);
        }
    }
    need
}

async fn translate_profile(p: Profile, install_dir: &str) -> DeveloperProfile {
    let tokens = path_tokens(install_dir);
    let mut args: Vec<String> = p
        .start
        .as_ref()
        .and_then(|s| s.args.clone())
        .unwrap_or_default();
    let mut env: IndexMap<String, String> = p
        .start
        .as_ref()
        .and_then(|s| s.env.clone())
        .unwrap_or_default();
    let mut needs: Vec<GameFileNeed> = Vec::new();

    if let Some(game) = &p.game {
        let kind = game.kind.unwrap_or(ProfileGameKind::Iso);
        let accepts = match kind {
            ProfileGameKind::Folder => GameFileAccepts::Folder,
            ProfileGameKind::Iso => GameFileAccepts::File,
            ProfileGameKind::IsoOrFolder => GameFileAccepts::Either,
        };
        let check = game.check.as_ref();
        let nup = check
            .and_then(|c| c.get("nup_build_id"))
            .is_some_and(Value::is_string);
        let ids: Vec<String> = check
            .and_then(|c| c.get("ids"))
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let need = GameFileNeed {
            id: "game".to_string(),
            label: t_main("mainRecomp.files.yourGame", None),
            description: game.label.clone().unwrap_or_default(),
            kind: GameFileNeedKind::Game,
            // Without {game} in the start arguments the recomp finds the copy itself (or reads it from its
            // settings).
            how: GameFileHow::Self_,
            accepts,
            formats: if kind == ProfileGameKind::Folder || nup {
                vec![]
            } else {
                vec![".iso".to_string()]
            },
            folder: None,
            file_name: None,
            into_folder: None,
            flag: None,
            env: None,
            optional: false,
            hashes: game
                .dumps
                .iter()
                .flatten()
                .filter(|d| CRC32_HEX.is_match(&d.crc32))
                .map(|d| GameFileHash {
                    algo: GameFileHashAlgo::Crc32,
                    value: d.crc32.to_lowercase(),
                })
                .collect(),
            region: None,
            serial: ids.first().cloned(),
        };
        needs.push(deliver(&mut args, &mut env, "{game}", need));
        if let Some(up) = &game.update {
            let name = truthy(&up.name);
            let dest = safe_destination(&match name {
                Some(name) => format!("{}/{name}", up.into),
                None => format!("{}/x", up.into),
            });
            if let Some(dest) = dest {
                needs.push(GameFileNeed {
                    id: "update".to_string(),
                    label: t_main("mainRecomp.files.gameUpdate", None),
                    description: up.label.clone(),
                    kind: GameFileNeedKind::Update,
                    how: GameFileHow::Folder,
                    accepts: match up.accepts {
                        Some(ProfileUpdateAccepts::Folder) => GameFileAccepts::Folder,
                        Some(ProfileUpdateAccepts::FileOrFolder) => GameFileAccepts::Either,
                        _ => GameFileAccepts::File,
                    },
                    formats: vec![],
                    folder: Some(dest.folder),
                    file_name: name.map(str::to_string),
                    into_folder: None,
                    flag: None,
                    env: None,
                    optional: up.optional.unwrap_or(false),
                    hashes: match truthy(&up.sha256) {
                        Some(sha256) if SHA256_HEX.is_match(sha256) => vec![GameFileHash {
                            algo: GameFileHashAlgo::Sha256,
                            value: sha256.to_lowercase(),
                        }],
                        _ => vec![],
                    },
                    region: None,
                    serial: None,
                });
            }
        }
    }

    for input in p.inputs.iter().flatten().flatten() {
        if input.role == Some(ProfileInputRole::Runtime)
            || input.shared.as_deref() == Some("nvidia.dlss")
        {
            continue;
        }
        if needs.iter().any(|n| n.id == input.id) {
            continue;
        }
        let role = input.role.unwrap_or(ProfileInputRole::Game);
        let formats: &[ProfileFormat] = input.formats.as_deref().unwrap_or(&[]);
        let takes_file = formats.is_empty() || formats.iter().any(|f| f.file);
        let takes_folder = formats.iter().any(|f| !f.file);
        let mut need = GameFileNeed {
            id: input.id.clone(),
            label: input.label.clone(),
            description: input.label.clone(),
            kind: match role {
                ProfileInputRole::Game | ProfileInputRole::Disc => GameFileNeedKind::Game,
                ProfileInputRole::Dlc => GameFileNeedKind::Dlc,
                ProfileInputRole::Update => GameFileNeedKind::Update,
                ProfileInputRole::Key | ProfileInputRole::Runtime => GameFileNeedKind::Other,
            },
            how: GameFileHow::Self_,
            accepts: if takes_file && takes_folder {
                GameFileAccepts::Either
            } else if takes_folder {
                GameFileAccepts::Folder
            } else {
                GameFileAccepts::File
            },
            formats: if formats
                .iter()
                .any(|f| f.file && f.extensions.as_ref().is_none_or(Vec::is_empty))
            {
                vec![]
            } else {
                let all: Vec<String> = formats
                    .iter()
                    .flat_map(|f| f.extensions.iter().flatten().cloned())
                    .collect();
                ext_list(&all)
            },
            folder: None,
            file_name: None,
            into_folder: None,
            flag: None,
            env: None,
            // Shared keys are never optional (RecompLauncher's rule).
            optional: if truthy(&input.shared).is_some() {
                false
            } else {
                input.optional.unwrap_or(false)
            },
            hashes: vec![],
            region: None,
            serial: None,
        };
        let token = format!("{{input:{}}}", input.id);
        let dest = truthy(&input.destination).and_then(safe_destination);
        if let Some(dest) = dest {
            // The arguments name the placed copy; point them at it.
            let placed = join_text(&[install_dir, dest.folder.as_str(), dest.file_name.as_str()]);
            need.how = GameFileHow::Folder;
            need.folder = Some(dest.folder);
            need.file_name = Some(dest.file_name);
            for arg in args.iter_mut() {
                *arg = arg.replace(&token, &placed);
            }
            for value in env.values_mut() {
                *value = value.replace(&token, &placed);
            }
        } else {
            need = deliver(&mut args, &mut env, &token, need);
        }
        needs.push(need);
    }

    // Tokens of inputs this profile does not declare (or that were dropped) cannot be filled: leave those arguments
    // out.
    let start_args: Vec<String> = args
        .iter()
        .filter(|a| !UNFILLED.is_match(a))
        .map(|a| fill_tokens(a, &tokens))
        .collect();
    let mut start_env: IndexMap<String, String> = IndexMap::new();
    for (k, v) in &env {
        if RESERVED_ENV.is_match(k) || !ENV_NAME.is_match(k) || UNFILLED.is_match(v) {
            continue;
        }
        start_env.insert(k.clone(), fill_tokens(v, &tokens));
    }

    let mut start: Option<DeveloperProfileStart> = None;
    if let Some(profile_start) = &p.start {
        let mut program: Option<String> = None;
        for prog in &profile_start.programs {
            let rel = prog.replace('\\', "/");
            if rel.is_empty() || is_absolute(&rel) || rel.split('/').any(|part| part == "..") {
                continue;
            }
            let is_file = tokio::fs::metadata(format!("{install_dir}/{rel}"))
                .await
                .is_ok_and(|s| s.is_file());
            if is_file {
                program = Some(rel);
                break;
            }
        }
        // None exists yet (an .exe-less listing, or Linux names): the first Windows-looking one is the best hint.
        let program = program.or_else(|| {
            profile_start
                .programs
                .iter()
                .find(|x| EXE_NAME.is_match(x))
                .cloned()
        });
        start = Some(DeveloperProfileStart {
            // `...(program ? { program } : {})`.
            program: program.filter(|p| !p.is_empty()),
            args: Some(start_args),
            env: Some(start_env),
        });
    }

    let mut saves: IndexSet<String> = IndexSet::new();
    let mut add_save = |s: &str| {
        let t = js_trim(s);
        if !t.is_empty() {
            saves.insert(t.to_string());
        }
    };
    for s in p.saves.iter().flatten() {
        add_save(s);
    }
    for game_saves in p.games.iter().flatten().flatten() {
        for s in game_saves {
            add_save(s);
        }
    }
    let save_places: &[ProfilePlace] = p.folder_saves.as_deref().unwrap_or(&[]);
    if !save_places.is_empty() {
        if let Some(chosen) = choose_place(save_places, &tokens).await {
            // `if (chosen)`: an empty path is none.
            if !chosen.is_empty() {
                add_save(&chosen);
            }
        }
    }

    DeveloperProfile {
        needs,
        saves: saves.into_iter().collect(),
        start,
    }
}

/// The first place whose `if` exists, else the first without `if`. Conditions are checked only when they can be
/// resolved (all tokens known); others count as not met.
async fn choose_place(
    places: &[ProfilePlace],
    tokens: &[(&'static str, String)],
) -> Option<String> {
    for place in places {
        let Some(condition) = &place.if_ else {
            return Some(place.path.clone());
        };
        let cond = fill_tokens(condition, tokens);
        if cond.contains(['{', '}']) || !is_absolute(&cond) {
            continue;
        }
        if tokio::fs::metadata(&cond).await.is_ok() {
            return Some(place.path.clone());
        }
    }
    None
}

/// An entry's needs with the developer profile of the installed release taken into account: the developer knows
/// their current release best, so the profile's needs replace the catalog's, keeping the catalog's known dumps,
/// region and serial on the game need when the profile has none of its own.
pub fn merge_profile_needs(
    catalog: &[GameFileNeed],
    profile: &[GameFileNeed],
) -> Vec<GameFileNeed> {
    if profile.is_empty() {
        return catalog.to_vec();
    }
    let cat_game = catalog.iter().find(|n| n.kind == GameFileNeedKind::Game);
    let first_game = profile
        .iter()
        .position(|n| n.kind == GameFileNeedKind::Game);
    profile
        .iter()
        .enumerate()
        .map(|(index, n)| {
            let Some(cat_game) = cat_game.filter(|_| Some(index) == first_game) else {
                return n.clone();
            };
            let mut merged = n.clone();
            if merged.description.is_empty() {
                merged.description = cat_game.description.clone();
            }
            if n.hashes.is_empty() {
                merged.hashes = cat_game.hashes.clone();
            }
            if n.formats.is_empty() && n.accepts != GameFileAccepts::Folder {
                merged.formats = cat_game.formats.clone();
            }
            // `...((n.region ?? catGame.region) ? { region: n.region ?? catGame.region } : {})`: the catalog's, when
            // the profile has none and the catalog's is not empty.
            if n.region.is_none() {
                merged.region = cat_game.region.clone().filter(|r| !r.is_empty());
            }
            if n.serial.is_none() {
                merged.serial = cat_game.serial.clone().filter(|s| !s.is_empty());
            }
            merged
        })
        .collect()
}
