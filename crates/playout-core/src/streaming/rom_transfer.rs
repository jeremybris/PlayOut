//! ROM transfer between two PlayOut PCs. The host turns one ROM game into its whole file set (a .cue needs its tracks,
//! an .m3u its discs, a game folder everything under it) and only ever serves files of that set; the client downloads
//! the set into its own ROM folder at the same relative paths, so the rescan gives the game the same id as on the
//! host.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::hash::BuildHasher;
use std::io;
use std::path::{Component, Path, PathBuf, MAIN_SEPARATOR, MAIN_SEPARATOR_STR};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail};
use futures::future::{join_all, BoxFuture};
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::translate_vars;
use playout_shared::types::Game;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::emulation::ps3_hdd::Ps3HddMoveFs;
use crate::emulation::rom_scanner::{
    is_game_folder_executable_name, parse_cue_files, parse_m3u, rom_game_folder, RomFolderGame,
};
use crate::i18n::t_main;
use crate::services::held_files::is_held_dir_name;
use crate::streaming::host_server::ROM_DOWNLOAD_STREAMS;
use crate::util::fs::{list_dir, rename_retry, RenameRetryOptions, StatsExt, RM_RETRY};
use crate::util::paths::{lexical_normalize, resolve};
use crate::util::real_fs::{rm, RmOptions};
use crate::util::zip::safe_entry_path;

/// One file of a ROM set: its path relative to the ROM root ('/'-separated) and its size in bytes.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RomFile {
    pub path: String,
    pub size: i64,
    /// Last modified (ms), for files that change in place (a PS3 game's updates and DLC): a copy already on the
    /// client is kept only when it has this time too, and a downloaded one gets it. Without it, a copy of the right
    /// size is kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RomFileSet {
    pub files: Vec<RomFile>,
    pub total_bytes: i64,
}

/// Whether an area takes a path, given as its segments after the area's name.
pub type RomAreaAllows = Arc<dyn Fn(&[String]) -> bool + Send + Sync>;

/// A folder outside the ROM folder whose files travel with a game under a fixed first path segment, `name`: the PS3
/// HDD (Emulation\Updates and DLC\PS3, named "PS3 HDD" on the wire), whose updates and DLC go along with a PS3 game.
/// Each PC maps the segment to its own folder, so the files land in the client's Updates and DLC\PS3\dev_hdd0
/// wherever its ROM folder is.
#[derive(Clone, Default)]
pub struct RomArea {
    pub name: String,
    pub dir: PathBuf,
    /// The paths this area takes, as their segments after `name` (the PS3 HDD: a game's own folders and its
    /// licenses, never the savedata or trophy junctions). Others are refused, on both PCs. Default: any.
    pub allows: Option<RomAreaAllows>,
    /// A file of this area already on this PC is kept whatever its size or time, never replaced (the texture packs:
    /// a client's own edits of a pack stay). Default: replaced when it is not the host's copy.
    pub keep_existing: Option<bool>,
    /// A file of this area already on this PC with the host's size is kept whatever its time (a Switch update
    /// copied here by hand); otherwise the file's time decides as usual (a newer copy kept, an older one replaced).
    pub keep_same_size: Option<bool>,
    /// The folder's name in a "not enough free space" message (default: `name`).
    pub label: Option<String>,
    /// Extras of the game (a Switch game's updates and DLC): fetched after the game's own files, and a file that
    /// cannot be fetched (the host still writing it, no room left for it) is skipped (on_skipped) instead of failing
    /// the download.
    pub optional: Option<bool>,
}

impl RomArea {
    fn label(&self) -> String {
        self.label.clone().unwrap_or_else(|| self.name.clone())
    }
}

impl fmt::Debug for RomArea {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RomArea")
            .field("name", &self.name)
            .field("dir", &self.dir)
            .field("allows", &self.allows.is_some())
            .field("keep_existing", &self.keep_existing)
            .field("keep_same_size", &self.keep_same_size)
            .field("label", &self.label)
            .field("optional", &self.optional)
            .finish()
    }
}

/// Where a set's relative path is on this PC: under the area its first segment names, else under `root`. `None` for a
/// path that is unsafe, or that would be the folder itself or leave it.
pub fn rom_target(root: impl AsRef<Path>, rel_path: &str, areas: &[RomArea]) -> Option<PathBuf> {
    let safe = safe_entry_path(rel_path)?;
    let segments: Vec<String> = safe.split(MAIN_SEPARATOR).map(str::to_string).collect();
    let (first, rest) = segments.split_first()?;
    let first = first.to_lowercase();
    let area = areas.iter().find(|a| a.name.to_lowercase() == first);
    if let Some(allows) = area.and_then(|a| a.allows.as_ref()) {
        if !allows(rest) {
            return None;
        }
    }
    let base = resolve(area.map_or(root.as_ref(), |a| a.dir.as_path()));
    let mut target = base.clone();
    target.extend(if area.is_some() { rest } else { &segments[..] });
    if !is_inside(&base, &target) || target == base {
        return None;
    }
    // PORT-NOTE: Node hands Windows verbatim (\\?\) paths, Rust plain ones, which Windows reads its own way ("NUL",
    // ".. "): what it makes of the path must be inside the folder too, as the path comes from another PC.
    let read = resolve(&target);
    if !is_inside(&base, &read) || read == base {
        return None;
    }
    Some(target)
}

/// The part of a Game the host needs to find its files: `platform_id` and `extra` tell a dumped game folder (a PS4
/// game's eboot.bin, see rom_game_folder) from a lone file. Anything that is a [`RomGame`] (a library `Game`) serves.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RomGameRef {
    pub external_id: String,
    pub rom_path: Option<String>,
    pub platform_id: Option<String>,
    pub extra: Option<IndexMap<String, Value>>,
}

/// What the ROM transfer reads of a game (the TS took any object with the fields of `RomGameRef`).
pub trait RomGame: RomFolderGame + Sync {
    fn rom_path(&self) -> Option<&str>;
}

impl RomFolderGame for RomGameRef {
    fn external_id(&self) -> &str {
        &self.external_id
    }
    fn platform_id(&self) -> Option<&str> {
        self.platform_id.as_deref()
    }
    fn extra(&self) -> Option<&IndexMap<String, Value>> {
        self.extra.as_ref()
    }
}

impl RomGame for RomGameRef {
    fn rom_path(&self) -> Option<&str> {
        self.rom_path.as_deref()
    }
}

impl RomGame for Game {
    fn rom_path(&self) -> Option<&str> {
        self.rom_path.as_deref()
    }
}

/// Sheets whose referenced files are part of the game (each also kept itself).
const SHEET_EXTENSIONS: [&str; 4] = [".cue", ".m3u", ".gdi", ".ccd"];

/// Files a single game folder may hold before we call it something else than a game.
const MAX_DIRECTORY_FILES: usize = 20_000;
/// The same for a dumped game folder (a PS4 game launched through its eboot.bin): a dump is commonly a few thousand
/// files, but a game shipping loose assets can hold tens of thousands. Still a cap: a list this long stays well
/// inside the client's 32 MB answer limit (about 100 bytes per file), and a folder past it is not one game.
pub const MAX_GAME_FOLDER_FILES: usize = 100_000;

/// `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// Node's `path.relative(from, to)` of two paths that are absolute and normalized already: the common start dropped
/// (without regard to case on Windows), one '..' for each folder of `from` that is left; `to` itself when the two
/// have nothing in common (another drive).
fn relative(from: &Path, to: &Path) -> String {
    let mut a = from.components().peekable();
    let mut b = to.components().peekable();
    let mut common = 0usize;
    while let (Some(x), Some(y)) = (a.peek(), b.peek()) {
        let same = x == y
            || (cfg!(windows)
                && x.as_os_str().to_string_lossy().to_lowercase()
                    == y.as_os_str().to_string_lossy().to_lowercase());
        if !same {
            break;
        }
        common += 1;
        a.next();
        b.next();
    }
    if common == 0 {
        return to.to_string_lossy().into_owned();
    }
    let mut out: Vec<String> = a.map(|_| "..".to_string()).collect();
    out.extend(b.map(|c| c.as_os_str().to_string_lossy().into_owned()));
    out.join(MAIN_SEPARATOR_STR)
}

/// `child` is `root` itself or below it (case-insensitive on Windows, like the file system). Both absolute and
/// normalized.
fn is_inside(root: &Path, child: &Path) -> bool {
    let rel = relative(root, child);
    rel.is_empty() || (!rel.starts_with("..") && !Path::new(&rel).has_root())
}

fn relative_key(path: &str) -> String {
    path.to_lowercase()
}

/// A path as text, lower-cased: how two spellings of it are compared.
fn path_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

/// `${path}${suffix}`.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut out = path.as_os_str().to_os_string();
    out.push(suffix);
    PathBuf::from(out)
}

/// Node's `path.join(base, rel)`: the texts joined and normalized (`Path::join` would let a rooted `rel` replace
/// `base`).
fn node_join(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.as_os_str().to_os_string();
    out.push(MAIN_SEPARATOR_STR);
    out.push(rel);
    lexical_normalize(PathBuf::from(out))
}

/// Node's `path.dirname`: a root is its own.
fn dirname(path: &Path) -> &Path {
    path.parent().unwrap_or(path)
}

/// Node's `path.basename`.
fn basename(path: &str) -> &str {
    let is_sep = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    let path = path.trim_end_matches(is_sep);
    path.rsplit(is_sep).next().unwrap_or(path)
}

/// Node's `path.extname`: the last '.' of the file name and what follows; '' without one, or when the name starts
/// with it.
fn extname(path: &str) -> &str {
    let name = basename(path);
    match name.rfind('.') {
        Some(dot) if dot > 0 && name != ".." => &name[dot..],
        _ => "",
    }
}

/// Node's `path.parse(path).root`, lower-cased ("c:\"): which drive a path is on.
fn drive_of(path: &Path) -> String {
    let root: PathBuf = path
        .components()
        .take_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
        .collect();
    path_key(&root)
}

/// Whether a set's file is a sheet (.cue, .m3u, .gdi, .ccd).
fn is_sheet(f: &RomFile) -> bool {
    SHEET_EXTENSIONS.contains(&extname(&f.path).to_lowercase().as_str())
}

static GDI_TRACK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^[\s\x{FEFF}]*[0-9]+[\s\x{FEFF}]+[0-9]+[\s\x{FEFF}]+[0-9]+[\s\x{FEFF}]+[0-9]+[\s\x{FEFF}]+(?:"([^"]+)"|([^\s\x{FEFF}]+))"#,
    )
    .expect("static regex")
});

/// Tracks of a Dreamcast .gdi sheet: a count line, then `n lba type sector file offset` (file may be quoted).
pub fn parse_gdi_files(text: &str, base_dir: impl AsRef<Path>) -> Vec<String> {
    let base_dir = base_dir.as_ref();
    text.split('\n')
        .skip(1)
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter_map(|line| GDI_TRACK.captures(line))
        .filter_map(|m| {
            m.get(1)
                .or_else(|| m.get(2))
                .map(|name| name.as_str().to_string())
        })
        .map(|name| resolve(base_dir.join(name)).to_string_lossy().into_owned())
        .collect()
}

/// CloneCD keeps its image and subchannel data next to the .ccd with the same stem.
fn ccd_companions(ccd_path: &Path) -> Vec<String> {
    let text = ccd_path.to_string_lossy();
    let stem = &text[..text.len() - extname(&text).len()];
    [".img", ".sub"]
        .iter()
        .map(|ext| format!("{stem}{ext}"))
        .collect()
}

struct FileStat {
    size: i64,
    dir: bool,
}

fn byte_count(len: u64) -> i64 {
    i64::try_from(len).unwrap_or(i64::MAX)
}

async fn stat_file(path: &Path) -> Option<FileStat> {
    let st = tokio::fs::metadata(path).await.ok()?;
    Some(FileStat {
        size: byte_count(st.len()),
        dir: st.is_dir(),
    })
}

/// The absolute path of a ROM game on this PC: its rom_path, else the ROM root plus its relative external_id.
pub fn rom_game_path<G: RomGame + ?Sized>(game: &G, roms_root: impl AsRef<Path>) -> PathBuf {
    match game.rom_path() {
        Some(rom_path) => resolve(rom_path),
        None => resolve(node_join(roms_root.as_ref(), game.external_id())),
    }
}

/// Lower file caps for [`rom_file_set`] (tests).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RomFileSetOptions {
    pub directory_files: Option<usize>,
    pub game_folder_files: Option<usize>,
}

/// How a sheet is read (the seam the TS test had by spying on `fs.readFile`).
pub(crate) type SheetReader =
    Arc<dyn Fn(PathBuf) -> BoxFuture<'static, io::Result<Vec<u8>>> + Send + Sync>;

/// A set as it is gathered.
struct SetBuilder {
    root: PathBuf,
    max_files: usize,
    files: Vec<RomFile>,
    seen: HashSet<String>,
    // Work guards, separate from `seen`: sheets that list themselves or each other must be read once, not once per
    // mention (a self-listing playlist would otherwise cost N^depth reads), and a folder reached twice walked once.
    expanded: HashSet<String>,
    walked: HashSet<String>,
    read_sheet: SheetReader,
}

impl SetBuilder {
    fn add(&mut self, abs: &Path, size: i64) -> anyhow::Result<()> {
        if !is_inside(&self.root, abs) {
            return Ok(());
        }
        let rel = relative(&self.root, abs).replace(MAIN_SEPARATOR, "/");
        // A name the client would refuse (':' in a folder name, say) is not worth offering.
        if rel.is_empty() || safe_entry_path(&rel).is_none() {
            return Ok(());
        }
        if !self.seen.insert(relative_key(&rel)) {
            return Ok(());
        }
        self.files.push(RomFile {
            path: rel,
            size,
            mtime_ms: None,
        });
        // Counted here so files a sheet pulls in hit the cap too, not only folder walks.
        if self.files.len() > self.max_files {
            bail!(t_main("mainStreaming.rom.tooManyFiles", None));
        }
        Ok(())
    }

    async fn add_tree(&mut self, dir: &Path) -> anyhow::Result<()> {
        if !self.walked.insert(path_key(dir)) {
            return Ok(());
        }
        let mut stack = vec![dir.to_path_buf()];
        while let Some(current) = stack.pop() {
            for entry in list_dir(&current).await {
                let abs = current.join(&entry.name);
                // Links could point anywhere on the disk; a game folder never needs them.
                if entry.is_symbolic_link() {
                    continue;
                }
                // A disc image moved aside while its recompilation is tested (services/held_files.rs) is never sent.
                if entry.is_directory() {
                    if !is_held_dir_name(&entry.name) {
                        stack.push(abs);
                    }
                } else if entry.is_file() {
                    if let Some(st) = stat_file(&abs).await {
                        self.add(&abs, st.size)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Sheets can reference sheets (.m3u -> .cue -> .bin); each sheet is read once, and the depth guard bounds the
    /// chain.
    fn add_file(&mut self, abs: PathBuf, depth: u32) -> BoxFuture<'_, anyhow::Result<()>> {
        async move {
            if !is_inside(&self.root, &abs) {
                return Ok(());
            }
            let Some(st) = stat_file(&abs).await else {
                return Ok(());
            };
            if st.dir {
                return self.add_tree(&abs).await;
            }
            self.add(&abs, st.size)?;
            let ext = extname(&abs.to_string_lossy()).to_lowercase();
            if depth > 3 || !SHEET_EXTENSIONS.contains(&ext.as_str()) {
                return Ok(());
            }
            if !self.expanded.insert(path_key(&abs)) {
                return Ok(());
            }
            let referenced = if ext == ".ccd" {
                ccd_companions(&abs)
            } else {
                let Ok(bytes) = (self.read_sheet)(abs.clone()).await else {
                    return Ok(());
                };
                let text = String::from_utf8_lossy(&bytes);
                let base = dirname(&abs);
                match ext.as_str() {
                    ".cue" => parse_cue_files(&text, base),
                    ".gdi" => parse_gdi_files(&text, base),
                    _ => parse_m3u(&text, base),
                }
            };
            for reference in referenced {
                self.add_file(PathBuf::from(reference), depth + 1).await?;
            }
            Ok(())
        }
        .boxed()
    }
}

/// Every file of one ROM game, relative to `roms_root` with forward slashes. The game's own file must exist and be
/// inside the root (fails otherwise); files a sheet references that are missing or outside the ROM root are left out
/// (the game still plays from what is there on the host, and nothing outside the ROM folder is ever offered). A
/// dumped PS4 game is its main file (eboot.bin, listed first) plus everything else in its folder. `limits` lowers the
/// file caps (tests).
pub async fn rom_file_set<G: RomGame + ?Sized>(
    game: &G,
    roms_root: impl AsRef<Path>,
    limits: RomFileSetOptions,
) -> anyhow::Result<RomFileSet> {
    let root = resolve(roms_root);
    rom_file_set_with(
        game,
        root,
        limits,
        Arc::new(|file| tokio::fs::read(file).boxed()),
    )
    .await
}

/// [`rom_file_set`] with the sheets read through `read_sheet`.
pub(crate) async fn rom_file_set_with<G: RomGame + ?Sized>(
    game: &G,
    roms_root: PathBuf,
    limits: RomFileSetOptions,
    read_sheet: SheetReader,
) -> anyhow::Result<RomFileSet> {
    let root = resolve(roms_root);
    let main = rom_game_path(game, &root);
    if !is_inside(&root, &main) || main == root {
        bail!(t_main("mainStreaming.rom.outside", None));
    }
    let Some(main_stat) = stat_file(&main).await else {
        bail!(t_main("mainStreaming.rom.gone", None));
    };
    // A dumped game (PS4) is its whole folder, not just the eboot.bin it is launched through.
    let folder = if main_stat.dir {
        None
    } else {
        rom_game_folder(&main.to_string_lossy(), game)
            .map(PathBuf::from)
            .filter(|folder| is_inside(&root, folder) && *folder != root)
    };
    let max_files = if folder.is_some() {
        limits.game_folder_files.unwrap_or(MAX_GAME_FOLDER_FILES)
    } else {
        limits.directory_files.unwrap_or(MAX_DIRECTORY_FILES)
    };

    let mut set = SetBuilder {
        root,
        max_files,
        files: Vec::new(),
        seen: HashSet::new(),
        expanded: HashSet::new(),
        walked: HashSet::new(),
        read_sheet,
    };
    // The main file first (the client finds the downloaded game by it), then the rest of a game folder.
    set.add_file(main, 0).await?;
    if let Some(folder) = folder {
        set.add_tree(&folder).await?;
    }
    let files = set.files;
    if files.is_empty() {
        bail!(t_main("mainStreaming.rom.noFiles", None));
    }
    let total_bytes = files.iter().map(|f| f.size).sum();
    Ok(RomFileSet { files, total_bytes })
}

/// A set's files by the hash of their lower-cased path. Which set it is of is told by where its list is and how long;
/// what is found is always checked against the set itself, so an index of a list that is gone answers nothing wrong.
struct FileIndex {
    list: usize,
    count: usize,
    index: HashMap<u64, u32>,
}

/// Sets this small are looked through as they are.
const INDEXED_FROM: usize = 64;
/// Indexes kept (a paired client downloads one game at a time).
const MAX_FILE_INDEXES: usize = 8;

/// The indexes of the sets asked for last (the host keeps its sets a while: a game with a large texture pack is asked
/// for thousands of files, each looked up here).
///
/// PORT-NOTE: the TS kept them in a WeakMap keyed by the set. A set is a plain value here, so the last few are kept by
/// the address of the set's list and checked on use.
static FILE_INDEXES: LazyLock<Mutex<VecDeque<FileIndex>>> =
    LazyLock::new(|| Mutex::new(VecDeque::new()));
static FILE_INDEX_HASHER: LazyLock<std::collections::hash_map::RandomState> =
    LazyLock::new(std::collections::hash_map::RandomState::new);

/// The set's file with this lower-cased path (the first, if several).
fn file_of<'a>(set: &'a RomFileSet, key: &str) -> Option<&'a RomFile> {
    let scan = || set.files.iter().find(|f| relative_key(&f.path) == key);
    if set.files.len() < INDEXED_FROM {
        return scan();
    }
    let hash = FILE_INDEX_HASHER.hash_one(key);
    let (list, count) = (set.files.as_ptr() as usize, set.files.len());
    let is_it = |at: Option<&u32>| {
        at.and_then(|at| set.files.get(*at as usize))
            .filter(|f| relative_key(&f.path) == key)
    };
    let mut indexes = FILE_INDEXES.lock();
    if let Some(known) = indexes.iter().find(|i| i.list == list && i.count == count) {
        if let Some(file) = is_it(known.index.get(&hash)) {
            return Some(file);
        }
        // Not in it, or the index of another list that was at the same place.
        indexes.retain(|i| i.list != list);
    }
    let mut index: HashMap<u64, u32> = HashMap::with_capacity(count);
    for (at, f) in set.files.iter().enumerate() {
        let Ok(at) = u32::try_from(at) else { break };
        index
            .entry(FILE_INDEX_HASHER.hash_one(relative_key(&f.path).as_str()))
            .or_insert(at);
    }
    let found = is_it(index.get(&hash));
    // The list grew or was replaced at its place: the older index goes.
    indexes.retain(|i| i.list != list);
    if indexes.len() >= MAX_FILE_INDEXES {
        indexes.pop_front();
    }
    indexes.push_back(FileIndex { list, count, index });
    drop(indexes);
    found.or_else(scan)
}

/// Where a file of a set is on this PC (what [`open_rom_file`] answers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedRomFile {
    pub path: PathBuf,
    pub size: i64,
}

/// Check that `rel_path` is a file of the game's set and return where it is on disk. The host serves only these paths,
/// so a paired client cannot read anything else from the ROM folder (or outside it). Pass `set` when it is already
/// known.
pub async fn open_rom_file<G: RomGame + ?Sized>(
    game: &G,
    roms_root: impl AsRef<Path>,
    rel_path: &str,
    set: Option<&RomFileSet>,
    areas: &[RomArea],
) -> anyhow::Result<OpenedRomFile> {
    let roms_root = roms_root.as_ref().to_path_buf();
    let built;
    let files = match set {
        Some(set) => set,
        None => {
            built = rom_file_set(game, &roms_root, RomFileSetOptions::default()).await?;
            &built
        }
    };
    let wanted = rel_path.replace('\\', "/");
    let abs = file_of(files, &relative_key(&wanted))
        .and_then(|file| rom_target(&roms_root, &file.path, areas))
        .ok_or_else(|| anyhow!("Not a file of this ROM"))?;
    match stat_file(&abs).await {
        Some(st) if !st.dir => Ok(OpenedRomFile {
            path: abs,
            size: st.size,
        }),
        _ => bail!(t_main("mainStreaming.rom.fileGone", None)),
    }
}

// ---------------------------------------------------------------------------
// Client: download a set into the ROM folder

/// Reports bytes appended since the last call (a delta, not a running total).
pub type OnBytes = Arc<dyn Fn(i64) + Send + Sync>;

#[derive(Clone)]
pub struct RomFetchRequest {
    /// The file's path relative to the host's ROM root, as the host listed it.
    pub path: String,
    /// Where to append the bytes (`<final>.part`); it already holds `from` bytes. Everything written must be flushed
    /// before the fetch resolves: the file's size on disk decides whether it is complete.
    pub dest: PathBuf,
    /// Byte offset to resume from (`Range: bytes=<from>-`).
    pub from: i64,
    /// The whole file's size as the host listed it. The fetcher must stop and reject once `from` plus what it wrote
    /// would pass it, and reject a full (200) reply to a ranged request with `from` > 0, so a broken or hostile host
    /// cannot fill the drive. download_rom_set also cancels `signal` itself when the reported bytes pass it.
    pub size: i64,
    /// Report bytes appended since the last call (a delta, not a running total).
    pub on_bytes: OnBytes,
    pub signal: Option<CancellationToken>,
}

impl fmt::Debug for RomFetchRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RomFetchRequest")
            .field("path", &self.path)
            .field("dest", &self.dest)
            .field("from", &self.from)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RomDownloadStep {
    pub bytes_done: i64,
    pub bytes_total: i64,
    /// 0-100
    pub percent: f64,
    /// The file being fetched (relative path), when one is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub file_index: usize,
    pub file_count: usize,
}

/// Fetches one file (or its rest) and appends it to `dest`; resolves when the host finished sending.
pub type FetchRomFile =
    Arc<dyn Fn(RomFetchRequest) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// Bytes free on the drive holding a folder; `None` when unknown.
pub type RomFreeBytes = Arc<dyn Fn(PathBuf) -> BoxFuture<'static, Option<i64>> + Send + Sync>;

/// What [`download_rom_set`] works with: [`DownloadRomSetOptions::new`] for the three it needs, the rest by field
/// (`..DownloadRomSetOptions::new(files, dest_root, fetch_file)`).
#[derive(Clone)]
pub struct DownloadRomSetOptions {
    pub files: Vec<RomFile>,
    /// This PC's ROM root.
    pub dest_root: PathBuf,
    /// Folders outside the ROM root that paths starting with their name go to (rom_target).
    pub areas: Vec<RomArea>,
    /// Fetch one file (or its rest) and append it to `dest`; resolve when the host finished sending.
    pub fetch_file: FetchRomFile,
    pub on_progress: Option<Arc<dyn Fn(RomDownloadStep) + Send + Sync>>,
    pub signal: Option<CancellationToken>,
    /// Delete the .part files when the download is cancelled (default: keep them so it can resume). Asked only then:
    /// what stops a download may decide it (a getter in the TS).
    pub remove_parts_on_cancel: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Clock (ms) for the progress throttle (tests).
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    /// Free space check (bytes free on the drive holding the folder); `None` when unknown. Defaults to asking the
    /// drive.
    pub free_bytes: Option<RomFreeBytes>,
    /// How many small files (SMALL_FILE_BYTES or less) are fetched at once (default ROM_DOWNLOAD_STREAMS, one short
    /// of the host's per-client limit; 1: one after another).
    pub concurrency: Option<usize>,
    /// A file of an `optional` area that was not fetched, and why (path, reason); the download goes on without it.
    pub on_skipped: Option<Arc<dyn Fn(&str, &str) + Send + Sync>>,
}

impl DownloadRomSetOptions {
    pub fn new(
        files: Vec<RomFile>,
        dest_root: impl Into<PathBuf>,
        fetch_file: FetchRomFile,
    ) -> Self {
        DownloadRomSetOptions {
            files,
            dest_root: dest_root.into(),
            areas: Vec::new(),
            fetch_file,
            on_progress: None,
            signal: None,
            remove_parts_on_cancel: None,
            now: None,
            free_bytes: None,
            concurrency: None,
            on_skipped: None,
        }
    }
}

/// Files this small (texture pack images, a game folder's data) are fetched several at once.
pub const SMALL_FILE_BYTES: i64 = 8 * 1024 * 1024;

/// Progress is throttled to at most four updates a second; the first and the last always go out.
const PROGRESS_INTERVAL_MS: i64 = 250;

/// The download was cancelled (the TS error's `name` was 'AbortError').
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct RomDownloadCancelled {
    pub message: String,
}

impl RomDownloadCancelled {
    pub fn new() -> Self {
        RomDownloadCancelled {
            message: t_main("mainStreaming.download.cancelled", None),
        }
    }
}

impl Default for RomDownloadCancelled {
    fn default() -> Self {
        Self::new()
    }
}

async fn default_free_bytes(dir: PathBuf) -> Option<i64> {
    let ask = Ps3HddMoveFs::default().free_bytes;
    ask(&dir).await.map(byte_count)
}

async fn size_of(path: &Path) -> Option<i64> {
    let st = tokio::fs::metadata(path).await.ok()?;
    st.is_file().then(|| byte_count(st.len()))
}

/// The size of a file already at `target`, or `None` when there is none worth keeping: for a file the host gives a
/// time (one that changes in place), a copy of another time does not count, so it is fetched again.
async fn current_size(target: &Path, file: &RomFile) -> Option<i64> {
    let Some(mtime_ms) = file.mtime_ms else {
        return size_of(target).await;
    };
    let st = tokio::fs::metadata(target).await.ok()?;
    if !st.is_file() {
        return None;
    }
    // The same time (FAT drives keep local time in 2 s steps, and read back an hour off after a daylight saving
    // change), or a newer copy (an update installed on this PC itself): kept. Only an older copy is replaced.
    let here = st.mtime_ms();
    let host = mtime_ms as f64;
    let off = (here - host).abs();
    if off < 2000.0 || (off - 3_600_000.0).abs() < 2000.0 {
        return Some(byte_count(st.len()));
    }
    // Newer: done, whatever its size (an update of another size installed here must not be downgraded).
    (here > host).then_some(file.size)
}

/// The partial file of a download: `<file>.part`, or for a file the host gives a time `<file>.t<time>.part`, so a part
/// of another version of it (the host updated the game meanwhile) is never resumed with this version's bytes.
fn part_of(target: &Path, file: &RomFile) -> PathBuf {
    match file.mtime_ms {
        None => with_suffix(target, ".part"),
        Some(mtime_ms) => with_suffix(target, &format!(".t{mtime_ms}.part")),
    }
}

/// `{ force: true }`: a missing file is no error, a folder is.
const RM_FORCE: RmOptions = RmOptions {
    recursive: false,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};

/// Whether `lower` (a lower-cased file name) is a part (part_of) of the file `name` (lower-cased too), of any version.
fn is_part_name(lower: &str, name: &str) -> bool {
    let Some(rest) = lower.strip_prefix(name) else {
        return false;
    };
    rest == ".part"
        || rest
            .strip_prefix(".t")
            .and_then(|rest| rest.strip_suffix(".part"))
            .is_some_and(|time| !time.is_empty() && time.bytes().all(|b| b.is_ascii_digit()))
}

/// Parts of other versions of `target` (part_of) are of no use once another version is downloaded.
async fn remove_other_parts(target: &Path, keep: &Path) -> io::Result<()> {
    let name = basename(&target.to_string_lossy()).to_lowercase();
    let dir = dirname(target);
    for other in list_dir(dir).await {
        if !is_part_name(&other.name.to_lowercase(), &name) {
            continue;
        }
        let path = dir.join(&other.name);
        if path_key(&path) != path_key(keep) {
            rm(&path, RM_FORCE).await?;
        }
    }
    Ok(())
}

/// The nearest folder that exists, for the free space check before anything is created.
async fn existing_ancestor(dir: &Path) -> PathBuf {
    let mut current = resolve(dir);
    loop {
        if tokio::fs::metadata(&current)
            .await
            .is_ok_and(|st| st.is_dir())
        {
            return current;
        }
        match current.parent() {
            Some(parent) => current = parent.to_path_buf(),
            None => return current,
        }
    }
}

/// The order to write a set in: the sheets (.cue, .gdi, .m3u, .ccd) after everything they reference, the game's own
/// file (first in a rom_file_set list) last. A ROM scan that runs mid-download imports a sheet as a game; with its
/// tracks not there yet it would be a broken game, and the host-only entry (with its Download action) would fold into
/// it.
pub fn write_order(files: &[RomFile]) -> Vec<RomFile> {
    let (mut sheets, rest): (Vec<RomFile>, Vec<RomFile>) =
        files.iter().cloned().partition(is_sheet);
    sheets.reverse();
    // A PS4 dump's eboot.bin makes its folder a game to the scan: it comes after the rest of the folder.
    let (executables, mut out): (Vec<RomFile>, Vec<RomFile>) =
        rest.into_iter().partition(is_executable);
    out.extend(executables);
    out.extend(sheets);
    out
}

/// A dumped game's executable (eboot.bin): written last, never alongside other files.
fn is_executable(f: &RomFile) -> bool {
    is_game_folder_executable_name(basename(&f.path))
}

/// One file to download, where it goes and the area its path names (an index into the options' areas).
struct Planned {
    file: RomFile,
    target: PathBuf,
    area: Option<usize>,
}

struct ProgressState {
    bytes_done: i64,
    last_emit: Option<i64>,
}

/// The running total, and the throttled reports of it.
struct Progress {
    on_progress: Option<Arc<dyn Fn(RomDownloadStep) + Send + Sync>>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    bytes_total: i64,
    file_count: usize,
    state: Mutex<ProgressState>,
}

impl Progress {
    fn add(&self, bytes: i64) {
        let mut state = self.state.lock();
        state.bytes_done = state.bytes_done.saturating_add(bytes);
    }

    fn emit(&self, file_index: usize, file: Option<&str>, force: bool) {
        let Some(on_progress) = &self.on_progress else {
            return;
        };
        let t = (self.now)();
        let done = {
            let mut state = self.state.lock();
            if !force
                && state
                    .last_emit
                    .is_some_and(|last| t - last < PROGRESS_INTERVAL_MS)
            {
                return;
            }
            state.last_emit = Some(t);
            state.bytes_done.min(self.bytes_total)
        };
        on_progress(RomDownloadStep {
            bytes_done: done,
            bytes_total: self.bytes_total,
            percent: if self.bytes_total > 0 {
                ((done as f64 / self.bytes_total as f64) * 100.0).floor()
            } else {
                100.0
            },
            file: file.map(str::to_string),
            file_index,
            file_count: self.file_count,
        });
    }
}

/// What is needed on one drive, for the free space check.
struct DriveNeed {
    needed: i64,
    dir: PathBuf,
    label: String,
    /// The files (plan indexes) it is for: used for the optional ones, which are skipped when they do not fit.
    at: Vec<usize>,
}

/// A download at work: the plan, and what is known of each of its files.
struct Download {
    options: DownloadRomSetOptions,
    root: PathBuf,
    plan: Vec<Planned>,
    progress: Arc<Progress>,
    /// Per file: the size of the copy already here, when it counts.
    present: Vec<Option<i64>>,
    /// Per file: the bytes its .part holds already.
    partial: Vec<i64>,
    skipped: Mutex<HashSet<usize>>,
    /// Executables moved aside to their part name until the rest is in.
    aside: HashSet<usize>,
    result: Mutex<Vec<Option<PathBuf>>>,
}

fn aborted(signal: Option<&CancellationToken>) -> bool {
    signal.is_some_and(CancellationToken::is_cancelled)
}

/// A token of its own that also stops with `signal`.
fn child_of(signal: Option<&CancellationToken>) -> CancellationToken {
    signal.map_or_else(CancellationToken::new, CancellationToken::child_token)
}

fn no_space(place: &str, needed: i64, free: i64) -> String {
    t_main(
        "mainStreaming.download.noSpace",
        Some(&translate_vars! {
            "place" => place,
            "needed" => format_bytes(needed),
            "free" => format_bytes(free),
        }),
    )
}

impl Download {
    fn signal(&self) -> Option<&CancellationToken> {
        self.options.signal.as_ref()
    }

    fn check_abort(&self) -> anyhow::Result<()> {
        if aborted(self.signal()) {
            return Err(RomDownloadCancelled::new().into());
        }
        Ok(())
    }

    fn area(&self, i: usize) -> Option<&RomArea> {
        self.plan[i].area.map(|a| &self.options.areas[a])
    }

    fn is_optional(&self, i: usize) -> bool {
        self.area(i).is_some_and(|a| a.optional == Some(true))
    }

    fn keep_existing(&self, i: usize) -> bool {
        self.area(i).is_some_and(|a| a.keep_existing == Some(true))
    }

    /// The copy already here is the whole file.
    fn is_present(&self, i: usize) -> bool {
        self.present[i] == Some(self.plan[i].file.size)
    }

    fn skip(&self, i: usize, reason: &str) {
        self.skipped.lock().insert(i);
        if let Some(on_skipped) = &self.options.on_skipped {
            on_skipped(&self.plan[i].file.path, reason);
        }
    }

    async fn free_bytes(&self, dir: &Path) -> Option<i64> {
        let dir = existing_ancestor(dir).await;
        match &self.options.free_bytes {
            Some(free_bytes) => free_bytes(dir).await,
            None => default_free_bytes(dir).await,
        }
    }

    async fn run(&mut self) -> anyhow::Result<Vec<PathBuf>> {
        self.check_abort()?;
        self.look_at_what_is_here().await;
        self.check_free_space().await?;
        self.move_executables_aside().await?;
        self.progress
            .emit(0, self.plan.first().map(|p| p.file.path.as_str()), true);
        self.fetch_all().await?;
        {
            let mut state = self.progress.state.lock();
            state.bytes_done = self.progress.bytes_total;
        }
        self.progress.emit(self.plan.len(), None, true);
        let skipped = self.skipped.lock();
        Ok(std::mem::take(&mut *self.result.lock())
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !skipped.contains(i))
            .filter_map(|(_, path)| path)
            .collect())
    }

    /// What is already on disk (finished or partial) counts as done, so resuming shows the right percent.
    async fn look_at_what_is_here(&mut self) {
        for i in 0..self.plan.len() {
            let Planned { file, target, .. } = &self.plan[i];
            let size = file.size;
            // A file of a keep-existing area (a texture pack) already here is this PC's own: kept as it is.
            if self.keep_existing(i) && size_of(target).await.is_some() {
                self.present.push(Some(size));
                self.partial.push(0);
                self.progress.add(size);
                continue;
            }
            let same_size = self.area(i).is_some_and(|a| a.keep_same_size == Some(true))
                && size_of(target).await == Some(size);
            let existing = if same_size {
                Some(size)
            } else {
                current_size(target, file).await
            };
            let whole = existing == Some(size);
            let part = if whole {
                0
            } else {
                size_of(&part_of(target, file)).await.unwrap_or(0)
            };
            let part = if part <= size { part } else { 0 };
            self.present.push(existing);
            self.partial.push(part);
            self.progress.add(if whole { size } else { part });
        }
    }

    /// Checked per drive: the PS3 HDD (an area) may be on another drive than the ROM folder. The optional files are
    /// checked after the others: when they do not fit as well, they are skipped, never the game.
    async fn check_free_space(&self) -> anyhow::Result<()> {
        let mut by_drive: IndexMap<String, DriveNeed> = IndexMap::new();
        let mut optional_by_drive: IndexMap<String, DriveNeed> = IndexMap::new();
        for (i, Planned { file, target, .. }) in self.plan.iter().enumerate() {
            let missing = if self.is_present(i) {
                0
            } else {
                file.size - self.partial[i]
            };
            if missing <= 0 {
                continue;
            }
            let own_area = self.area(i).filter(|a| a.optional == Some(true));
            let (needs, area) = match own_area {
                Some(area) => (&mut optional_by_drive, Some(area)),
                None => (
                    &mut by_drive,
                    self.options
                        .areas
                        .iter()
                        .find(|a| is_inside(&resolve(&a.dir), target)),
                ),
            };
            let dir = area.map_or_else(|| self.root.clone(), |a| resolve(&a.dir));
            let need = needs.entry(drive_of(&dir)).or_insert_with(|| DriveNeed {
                needed: 0,
                dir,
                label: area.map_or_else(
                    || t_main("mainStreaming.download.romFolder", None),
                    RomArea::label,
                ),
                at: Vec::new(),
            });
            need.needed = need.needed.saturating_add(missing);
            need.at.push(i);
        }
        for need in by_drive.values() {
            if let Some(free) = self.free_bytes(&need.dir).await {
                if free < need.needed {
                    bail!(no_space(&need.label, need.needed, free));
                }
            }
        }
        for (drive, extra) in &optional_by_drive {
            let free = self.free_bytes(&extra.dir).await;
            let needed = by_drive
                .get(drive)
                .map_or(0, |need| need.needed)
                .saturating_add(extra.needed);
            if let Some(free) = free.filter(|free| *free < needed) {
                let reason = no_space(&extra.label, needed, free);
                for i in &extra.at {
                    self.skip(*i, &reason);
                }
            }
        }
        Ok(())
    }

    /// A dumped game's executable (eboot.bin) already here while the rest of its folder is not: moved aside to its
    /// part name before anything is fetched, and put back in place last (it counts as done, nothing is fetched
    /// again). A ROM scan while this download runs, after it stopped or after it failed must never see eboot.bin in a
    /// half-copied folder: it would import the folder as a game.
    async fn move_executables_aside(&mut self) -> anyhow::Result<()> {
        if (0..self.plan.len()).all(|i| self.is_present(i)) {
            return Ok(());
        }
        for i in 0..self.plan.len() {
            let Planned { file, target, .. } = &self.plan[i];
            if !is_executable(file) || !self.is_present(i) || self.keep_existing(i) {
                continue;
            }
            let part = part_of(target, file);
            rm(&part, RM_RETRY).await?;
            rename_retry(target, &part, RenameRetryOptions::default()).await?;
            self.aside.insert(i);
        }
        Ok(())
    }

    /// One file, under `sig` (the download's signal, or a batch's that also stops when a sibling failed).
    async fn fetch_one(&self, i: usize, sig: Option<&CancellationToken>) -> anyhow::Result<()> {
        if self.skipped.lock().contains(&i) {
            return Ok(());
        }
        let fetched = self.fetch_file_at(i, sig).await;
        if !self.is_optional(i) {
            return fetched;
        }
        if let Err(err) = fetched {
            // An extra that failed (not a cancel) is skipped: the game itself still comes.
            if aborted(sig) || aborted(self.signal()) || err.is::<RomDownloadCancelled>() {
                return Err(err);
            }
            self.skip(i, &err.to_string());
        }
        Ok(())
    }

    fn done(&self, i: usize) {
        self.result.lock()[i] = Some(self.plan[i].target.clone());
    }

    async fn fetch_file_at(&self, i: usize, sig: Option<&CancellationToken>) -> anyhow::Result<()> {
        let Planned { file, target, .. } = &self.plan[i];
        if aborted(sig) {
            return Err(RomDownloadCancelled::new().into());
        }
        let part = part_of(target, file);
        if self.aside.contains(&i) {
            // Already whole (moved aside above): back in place, its own time kept.
            rm(target, RM_RETRY).await?;
            rename_retry(&part, target, RenameRetryOptions::default()).await?;
            self.done(i);
            return Ok(());
        }
        if self.is_present(i) {
            self.done(i);
            return Ok(());
        }
        if file.mtime_ms.is_some() {
            remove_other_parts(target, &part).await?;
        }
        tokio::fs::create_dir_all(dirname(target)).await?;
        let from = self.partial[i];
        if from == 0 {
            // A .part bigger than the file is from a different version of it: start over.
            rm(&part, RM_FORCE).await?;
            tokio::fs::write(&part, b"").await?;
        }
        // A big file's start always shows; a small one's (a texture pack's thousands) only within the throttle.
        self.progress
            .emit(i, Some(&file.path), file.size > SMALL_FILE_BYTES);
        let too_much_data = || {
            anyhow!(t_main(
                "mainStreaming.download.tooMuchDataFor",
                Some(&translate_vars! { "file" => basename(&file.path) }),
            ))
        };
        let mut reported = 0;
        if from < file.size {
            let (bytes, overflow, fetched) = self.fetch_bytes(i, &part, from, sig).await;
            reported = bytes;
            if let Err(err) = fetched {
                // The fetcher rejects when we abort it for overflow; that is reported below, not as a cancel.
                if !overflow || aborted(sig) {
                    return Err(err);
                }
            }
            if aborted(sig) {
                return Err(RomDownloadCancelled::new().into());
            }
            if overflow {
                self.progress.add(-reported);
                rm(&part, RM_FORCE).await?;
                return Err(too_much_data());
            }
        }
        // Trust the disk rather than the byte reports (a fetcher may report nothing, or report twice): the .part size
        // decides whether the file is complete, and corrects the running total for the next file's percent.
        let got = size_of(&part).await.unwrap_or(0);
        self.progress.add(got - from - reported);
        if got > file.size {
            rm(&part, RM_FORCE).await?;
            return Err(too_much_data());
        }
        if got < file.size {
            bail!(t_main(
                "mainStreaming.download.stoppedEarly",
                Some(&translate_vars! { "file" => basename(&file.path) }),
            ));
        }
        // An antivirus scan of the just-closed file can hold it for a moment.
        rm(target, RM_RETRY).await?;
        rename_retry(&part, target, RenameRetryOptions::default()).await?;
        if let Some(mtime_ms) = file.mtime_ms {
            let _ = set_times(target.clone(), mtime_ms).await;
        }
        self.done(i);
        Ok(())
    }

    /// Runs the fetcher for one file. Answers the bytes it reported, whether they passed the listed size, and how it
    /// ended.
    async fn fetch_bytes(
        &self,
        i: usize,
        part: &Path,
        from: i64,
        sig: Option<&CancellationToken>,
    ) -> (i64, bool, anyhow::Result<()>) {
        let file = &self.plan[i].file;
        // Our own limit on top of the fetcher's: once the host has sent more than the listed size, stop it here rather
        // than after it finished (it might never finish, and the free space check only covered the listed sizes).
        let limit = child_of(sig);
        // (reported, overflow)
        let seen = Arc::new(Mutex::new((0i64, false)));
        let on_bytes: OnBytes = {
            let (seen, limit) = (seen.clone(), limit.clone());
            let progress = self.progress.clone();
            let (path, size) = (file.path.clone(), file.size);
            Arc::new(move |n| {
                if n <= 0 {
                    return;
                }
                let passed = {
                    let mut seen = seen.lock();
                    seen.0 = seen.0.saturating_add(n);
                    let passed = from.saturating_add(seen.0) > size && !seen.1;
                    seen.1 |= passed;
                    passed
                };
                progress.add(n);
                if passed {
                    limit.cancel();
                }
                progress.emit(i, Some(&path), false);
            })
        };
        let fetched = (self.options.fetch_file)(RomFetchRequest {
            path: file.path.clone(),
            dest: part.to_path_buf(),
            from,
            size: file.size,
            on_bytes,
            signal: Some(limit),
        })
        .await;
        let (reported, overflow) = *seen.lock();
        (reported, overflow, fetched)
    }

    /// Small files of one group (an area, or the ROM folder) go a few at once; anything else, and a group boundary,
    /// waits for what came before, so an area's files are all in place before the game's own, and sheets come last.
    async fn fetch_all(&self) -> anyhow::Result<()> {
        let concurrency = self
            .options
            .concurrency
            .unwrap_or(ROM_DOWNLOAD_STREAMS)
            .max(1);
        let batchable = |k: usize| {
            let file = &self.plan[k].file;
            concurrency > 1
                && file.size <= SMALL_FILE_BYTES
                && !is_sheet(file)
                && !is_executable(file)
        };
        let group_of = |k: usize| {
            self.area(k)
                .map(|a| a.name.to_lowercase())
                .unwrap_or_default()
        };
        let mut i = 0;
        while i < self.plan.len() {
            self.check_abort()?;
            let mut end = i + 1;
            if batchable(i) {
                let group = group_of(i);
                while end < self.plan.len() && batchable(end) && group_of(end) == group {
                    end += 1;
                }
            }
            if end - i == 1 {
                self.fetch_one(i, self.signal()).await?;
            } else {
                self.run_batch(i, end, concurrency).await?;
            }
            i = end;
        }
        Ok(())
    }

    async fn run_batch(&self, from: usize, to: usize, concurrency: usize) -> anyhow::Result<()> {
        let batch = child_of(self.signal());
        let next = AtomicUsize::new(from);
        let failure: Mutex<Option<anyhow::Error>> = Mutex::new(None);
        let worker = || async {
            while failure.lock().is_none() {
                let k = next.fetch_add(1, Ordering::Relaxed);
                if k >= to {
                    break;
                }
                if let Err(err) = self.fetch_one(k, Some(&batch)).await {
                    // The first failure speaks for the batch; the others it stops end with an abort, not reported.
                    let mut failure = failure.lock();
                    if failure.is_none() {
                        *failure = Some(err);
                        batch.cancel();
                    }
                }
            }
        };
        join_all((0..concurrency.min(to - from)).map(|_| worker())).await;
        match failure.into_inner() {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

/// Node's `fs.utimes(path, t, t)`: when the file was last read and written.
async fn set_times(path: PathBuf, mtime_ms: i64) -> io::Result<()> {
    crate::main_process::spawn_blocking(move || {
        // The time comes from the host: one the system cannot hold is an error, where `+` would panic.
        let at: SystemTime = UNIX_EPOCH
            .checked_add(Duration::from_millis(mtime_ms.max(0) as u64))
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .set_times(std::fs::FileTimes::new().set_accessed(at).set_modified(at))
    })
    .await
    .unwrap_or_else(|join| Err(io::Error::other(join.to_string())))
}

/// Download every file of a ROM set into `dest_root` at the same relative paths. Each file goes to `<file>.part`
/// first, resumes from what the .part already holds, and is renamed when its size matches; files already there with
/// the right size are skipped. Paths that would leave `dest_root` are refused before anything is written. Returns the
/// absolute paths of every file of the set (downloaded now or already present). A cancel ends in
/// [`RomDownloadCancelled`].
///
/// PORT-NOTE: the fetches run inside this future: dropping it stops them at once and leaves the .part files. Cancel
/// `signal` instead for the clean-up `remove_parts_on_cancel` asks for.
pub async fn download_rom_set(options: DownloadRomSetOptions) -> anyhow::Result<Vec<PathBuf>> {
    // An area's files (a PS3 game's updates and DLC) first: the game itself, which a ROM scan picks up, comes once its
    // updates are in place, so a download stopped half-way never leaves a playable game without them.
    let names: Vec<String> = options
        .areas
        .iter()
        .map(|a| a.name.to_lowercase())
        .collect();
    let area_of = |f: &RomFile| -> Option<usize> {
        let path = f.path.replace('\\', "/");
        let first = path.split('/').next().unwrap_or_default().to_lowercase();
        names.iter().position(|name| *name == first)
    };
    // ...but an optional area's files (extras: a Switch game's updates) after the game, so they never hold it up.
    let (mut first, mut own, mut optional) = (Vec::new(), Vec::new(), Vec::new());
    for file in write_order(&options.files) {
        let area = area_of(&file);
        match area.map(|a| options.areas[a].optional == Some(true)) {
            Some(false) => first.push((file, area)),
            None => own.push((file, area)),
            Some(true) => optional.push((file, area)),
        }
    }
    let root = resolve(&options.dest_root);

    // Validate the whole list first: a bad entry must not leave half a game behind.
    let mut plan: Vec<Planned> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (file, area) in first.into_iter().chain(own).chain(optional) {
        let Some(target) = rom_target(&root, &file.path, &options.areas) else {
            bail!("Unsafe file path from the host: {}", file.path);
        };
        if !(0..=MAX_SAFE_INTEGER).contains(&file.size) {
            bail!("Bad file size from the host: {}", file.path);
        }
        if file.mtime_ms.is_some_and(|t| t < 0) {
            bail!("Bad file time from the host: {}", file.path);
        }
        if seen.insert(path_key(&target)) {
            plan.push(Planned { file, target, area });
        }
    }

    let progress = Arc::new(Progress {
        on_progress: options.on_progress.clone(),
        now: options
            .now
            .clone()
            .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis())),
        bytes_total: plan
            .iter()
            .fold(0i64, |sum, p| sum.saturating_add(p.file.size)),
        file_count: plan.len(),
        state: Mutex::new(ProgressState {
            bytes_done: 0,
            last_emit: None,
        }),
    });
    let mut download = Download {
        root,
        progress,
        present: Vec::with_capacity(plan.len()),
        partial: Vec::with_capacity(plan.len()),
        skipped: Mutex::new(HashSet::new()),
        aside: HashSet::new(),
        result: Mutex::new(vec![None; plan.len()]),
        plan,
        options,
    };
    let err = match download.run().await {
        Ok(written) => return Ok(written),
        Err(err) => err,
    };
    if !aborted(download.signal()) {
        return Err(err);
    }
    if download
        .options
        .remove_parts_on_cancel
        .as_ref()
        .is_some_and(|remove| remove())
    {
        let removed = join_all(
            download
                .plan
                .iter()
                .map(|p| rm(part_of(&p.target, &p.file), RM_FORCE)),
        )
        .await;
        for result in removed {
            result?;
        }
    }
    if err.is::<RomDownloadCancelled>() {
        Err(err)
    } else {
        Err(RomDownloadCancelled::new().into())
    }
}

/// "1.5 GB", "12.0 MB", "3 KB" (one decimal, a tie rounded up as JS `toFixed` does; KB rounded up).
fn format_bytes(bytes: i64) -> String {
    let tenths = |shift: u32| {
        let n = (i128::from(bytes) * 10 + (1i128 << (shift - 1))) >> shift;
        format!("{}.{}", n / 10, n % 10)
    };
    if bytes >= 1 << 30 {
        format!("{} GB", tenths(30))
    } else if bytes >= 1 << 20 {
        format!("{} MB", tenths(20))
    } else {
        format!(
            "{} KB",
            bytes.div_euclid(1024) + i64::from(bytes.rem_euclid(1024) != 0)
        )
    }
}
