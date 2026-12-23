// <generated-mods> (keep this block; module list is generated)
#[cfg(test)]
mod index_tests;
pub mod lzx;
pub mod meta_toml;
pub mod testing;
pub mod unlock_file;
#[cfg(test)]
mod unlock_file_tests;
pub mod xdbf;
pub mod xdvdfs;
pub mod xex;
#[cfg(test)]
mod xex_tests;
// </generated-mods>

// Achievements of installed Xbox 360 recompilations built on ReXGlue, read without any launcher or service: the
// unlocks from the recompilation's own unlock file (unlock_file.rs), the names, descriptions and gamerscore from
// the achievement table in the player's own copy of the game (default.xex, xex.rs + xdbf.rs) with the
// recompilation's own achievements.toml laid over it when it ships one (meta_toml.rs), as the runtime does.
// The game's table never changes, so what was read from the executable (or that it has none) is kept per
// recompilation in <userData>\recomp-achievements\<hash>.json; a "none" is tried again only when the files it was
// read from change (or, when no executable was found at all, after the recompilation is played). The unlocks and
// the recompilation's achievements.toml are read fresh each time. The executable is decrypted and unpacked in steps
// that give the executor a turn, so the main process never stalls on it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use playout_shared::types::{
    AchievementsInfo, AchievementsInfoListItem, AchievementsInfoPoints, AchievementsProvider, Game,
};

use crate::i18n::main_language;
use crate::logger::Logger;
use crate::recomp::saves::{expand_save_template, is_plausible_save_folder, SaveContext};
use crate::util::fs::StatsExt;
use crate::util::paths::{is_inside, normalize_path, resolve};

use self::meta_toml::{
    find_achievements_toml, merge_achievements, read_achievements_toml, MetadataRoot,
};
use self::unlock_file::{locate_unlock_file, read_unlock_file, UnlockLookup, Unlocks};
use self::xdbf::{parse_xdbf, XdbfAchievement, XACH_SHOW_UNACHIEVED, XLANGUAGE};
use self::xdvdfs::read_xdvdfs_root_file;
use self::xex::read_xex_title_data_async;

/// The file system as this folder's modules read it (the TypeScript's `util/real-fs`), in one place so the tests can
/// see which paths were looked at (what the TypeScript tests did with `vi.spyOn(fs, ...)`).
pub(crate) mod fsx {
    use std::path::Path;

    use crate::util::fs::{list_dir, Dirent, Stats};

    #[cfg(test)]
    thread_local! {
        static CALLS: std::cell::RefCell<Vec<(&'static str, String)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// The calls made on this thread since the last `take_calls`: (`stat` | `readdir` | `readFile`, path).
    #[cfg(test)]
    pub(crate) fn take_calls() -> Vec<(&'static str, String)> {
        CALLS.with(|calls| std::mem::take(&mut *calls.borrow_mut()))
    }

    /// The calls made on this thread since the last `take_calls`, left in place.
    #[cfg(test)]
    pub(crate) fn calls() -> Vec<(&'static str, String)> {
        CALLS.with(|calls| calls.borrow().clone())
    }

    #[cfg(test)]
    fn note(op: &'static str, path: &Path) {
        CALLS.with(|calls| {
            calls
                .borrow_mut()
                .push((op, path.to_string_lossy().into_owned()))
        });
    }

    #[cfg(not(test))]
    fn note(_op: &'static str, _path: &Path) {}

    /// `fs.stat(path).catch(() => null)`.
    pub(crate) async fn stat(path: &Path) -> Option<Stats> {
        note("stat", path);
        tokio::fs::metadata(path).await.ok()
    }

    /// `fs.readdir(dir, { withFileTypes: true }).catch(() => [])`.
    pub(crate) async fn read_dir(dir: &Path) -> Vec<Dirent> {
        note("readdir", dir);
        list_dir(dir).await
    }

    /// `fs.readFile(path).catch(() => null)`.
    pub(crate) async fn read(path: &Path) -> Option<Vec<u8>> {
        note("readFile", path);
        tokio::fs::read(path).await.ok()
    }

    /// `fs.readFile(path, 'utf8').catch(() => null)`: bytes that are not UTF-8 read as the replacement character.
    pub(crate) async fn read_text(path: &Path) -> Option<String> {
        let bytes = read(path).await?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// What the recompilation service knows of an installed recompilation with achievements.
#[derive(Debug, Clone)]
pub struct RecompAchievementSource {
    pub recomp_id: String,
    /// From the catalog (8 hex digits), when it gives one.
    pub title_id: Option<String>,
    /// The catalog's folder template for the game's user data ({game} = the install folder).
    pub folder: Option<String>,
    pub install: PathBuf,
    pub ctx: SaveContext,
    /// The installed recompilation's save folders, as templates.
    pub save_templates: Vec<String>,
    /// The game files chosen for it (folders or disc images).
    pub game_files: Vec<PathBuf>,
}

#[async_trait]
pub trait RecompAchievementsReader: Send + Sync {
    /// The achievements of installed recompilation `recomp_id` for library game `game`; `None` when none can be
    /// read.
    async fn read(&self, game: &Game, recomp_id: &str) -> anyhow::Result<Option<AchievementsInfo>>;
    /// A play session of `recomp_id` ended: its unlock file (which appears with the first unlock) and a game
    /// executable that was not found before are looked for again on the next read.
    fn played(&self, recomp_id: &str);
}

/// `source(recompId)`: what the recompilation service knows of it, `None` when it has no achievements to read.
pub type RecompAchievementSourceFn =
    Arc<dyn Fn(&str) -> BoxFuture<'static, Option<RecompAchievementSource>> + Send + Sync>;

pub struct RecompAchievementsDeps {
    /// <userData>\recomp-achievements.
    pub dir: PathBuf,
    pub source: RecompAchievementSourceFn,
    pub log: Logger,
    /// The UI language (the achievement texts follow it when the game has them); default: the main process's.
    pub language: Option<Arc<dyn Fn() -> String + Send + Sync>>,
}

/// The game's achievement definitions, as [`achievements_info`] takes them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Definitions {
    pub title_id: Option<String>,
    pub achievements: Vec<XdbfAchievement>,
}

/// A file the game's list was read from (or looked for in), as it was then.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Seen {
    path: String,
    size: u64,
    mtime_ms: f64,
}

/// What the game's executable gave, kept per recompilation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct KeptFile {
    /// Always 2.
    version: u32,
    recomp_id: String,
    title_id: Option<String>,
    /// The list per UI language (XLANGUAGE); `None`: the executable has no achievement table (or none could be
    /// read).
    lists: Option<IndexMap<String, Vec<XdbfAchievement>>>,
    /// The folder of the executable found: the game's data folder, where its achievements.toml may be.
    game_root: Option<String>,
    /// The places looked in (install folder, game files, the card's disc image).
    places: Vec<String>,
    /// The files read: a "none" is tried again when one of them changes.
    #[serde(default)]
    files: Vec<Seen>,
}

static TITLE_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9A-F]{8}$").expect("static regex"));
static GAME_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\{game\}").expect("static regex"));
/// A default.xex bigger than this is not read (a game's executable is tens of megabytes at most).
const MAX_XEX: u64 = 96 * 1024 * 1024;

/// A network (UNC) or device path.
fn remote(p: &str) -> bool {
    let mut chars = p.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some('\\' | '/'), Some('\\' | '/'))
    )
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

/// Node's `dirname`: a root is its own parent.
fn dirname(path: &Path) -> &Path {
    path.parent().unwrap_or(path)
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Whether a folder named by the catalog may be looked in for the unlock file: a local folder inside the install, a
/// plausible save place (saves.rs is_plausible_save_folder), or a named folder below the user's profile. Never a
/// network (UNC) or device path, another drive's or Windows' folder: looking there would make Windows sign in to
/// whoever runs a named server, or stall on a dead one.
pub fn is_safe_user_root(path: impl AsRef<Path>, ctx: &SaveContext) -> bool {
    let path = path.as_ref();
    let as_text = path.to_string_lossy();
    if !is_absolute(&as_text) || remote(&as_text) {
        return false;
    }
    let p = resolve(path);
    if remote(&p.to_string_lossy()) {
        return false;
    }
    if is_inside(Path::new(&ctx.install), &p) {
        return true;
    }
    if is_plausible_save_folder(&p, ctx) {
        return true;
    }
    let profile = Path::new(&ctx.folders.user_profile);
    !profile.as_os_str().is_empty()
        && is_inside(profile, &p)
        && normalize_path(profile) != normalize_path(&p)
}

/// The catalog's folder template on this PC ({game} is the install folder); `None` when it cannot be used.
pub fn expand_achievements_folder(template: &str, ctx: &SaveContext) -> Option<PathBuf> {
    let path = expand_save_template(&GAME_PLACEHOLDER.replace_all(template, "{install}"), ctx)
        .map(PathBuf::from)?;
    (!path.as_os_str().is_empty() && is_safe_user_root(&path, ctx)).then_some(path)
}

/// The user folders an unlock file may be under (two levels down).
pub fn unlock_roots(ctx: &SaveContext) -> Vec<PathBuf> {
    let f = &ctx.folders;
    let profile = Path::new(&f.user_profile);
    vec![
        PathBuf::from(&f.app_data),
        PathBuf::from(&f.local_app_data),
        profile.join("AppData").join("LocalLow"),
        profile.join("Saved Games"),
        ctx.documents
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| profile.join("Documents")),
    ]
}

/// A default.xex under `dir`, at most `depth` folders down.
async fn find_xex(dir: &Path, depth: usize) -> Option<PathBuf> {
    let mut level: Vec<PathBuf> = vec![dir.to_path_buf()];
    let mut visited = 0usize;
    let mut d = 0usize;
    while d <= depth && !level.is_empty() {
        let mut next: Vec<PathBuf> = Vec::new();
        for folder in &level {
            visited += 1;
            if visited > 2000 {
                return None;
            }
            let entries = fsx::read_dir(folder).await;
            if let Some(hit) = entries
                .iter()
                .find(|e| e.is_file() && e.name.to_lowercase() == "default.xex")
            {
                return Some(folder.join(&hit.name));
            }
            for e in &entries {
                if e.is_directory() {
                    next.push(folder.join(&e.name));
                }
            }
        }
        level = next;
        d += 1;
    }
    None
}

async fn seen(path: &str) -> Option<Seen> {
    let info = fsx::stat(Path::new(path)).await?;
    info.is_file().then(|| Seen {
        path: path.to_string(),
        size: info.len(),
        mtime_ms: info.mtime_ms(),
    })
}

/// PORT-NOTE: the TypeScript compared the two times with `!==`. The time is a fraction of a millisecond kept as
/// JSON, and it is not computed here the way Node computes it, so a kept time may come back off by the last bit: a
/// microsecond's difference is the same time (a real change of the file is far more).
fn same_time(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.001
}

/// The game's executable at `path` (an .xex or a disc image holding one): its bytes, or `None`.
async fn xex_bytes(path: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let path = Path::new(path);
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if ext == "iso" || ext == "xiso" {
        return read_xdvdfs_root_file(path, "default.xex").await;
    }
    let Some(info) = fsx::stat(path).await else {
        return Ok(None);
    };
    if !info.is_file() || info.len() > MAX_XEX {
        return Ok(None);
    }
    Ok(fsx::read(path).await)
}

/// The list a player sees: definitions with this player's unlocks.
pub fn achievements_info(
    defs: Option<&Definitions>,
    unlocks: Option<&Unlocks>,
) -> Option<AchievementsInfo> {
    let defs = defs.filter(|d| !d.achievements.is_empty());
    let Some(defs) = defs else {
        // Counts only: the unlocks, without the game's list.
        return unlocks.filter(|u| !u.is_empty()).map(|u| AchievementsInfo {
            provider: Some(AchievementsProvider::Recomp),
            total: 0,
            unlocked: u.len() as i64,
            points: None,
            url: None,
            list: Vec::new(),
        });
    };
    let mut earned: i64 = 0;
    let mut total: i64 = 0;
    let mut unlocked: i64 = 0;
    let list: Vec<AchievementsInfoListItem> = defs
        .achievements
        .iter()
        .map(|a| {
            let done = unlocks.is_some_and(|u| u.contains_key(&a.id));
            let at = unlocks
                .and_then(|u| u.get(&a.id))
                .and_then(|at| at.clone())
                .filter(|at| !at.is_empty());
            // (Saturating: an achievements.toml may give any number, and the TypeScript's did not overflow.)
            total = total.saturating_add(a.gamerscore);
            if done {
                unlocked += 1;
                earned = earned.saturating_add(a.gamerscore);
            }
            let hidden = a.flags & XACH_SHOW_UNACHIEVED == 0;
            let description = if done || a.unachieved.is_empty() {
                &a.description
            } else {
                &a.unachieved
            };
            AchievementsInfoListItem {
                id: a.id.to_string(),
                name: if a.name.is_empty() {
                    format!("#{}", a.id)
                } else {
                    a.name.clone()
                },
                description: (!description.is_empty()).then(|| description.clone()),
                unlocked: done,
                unlocked_at: at,
                icon: None,
                hidden: hidden.then_some(true),
                points: Some(a.gamerscore),
                hardcore: None,
            }
        })
        .collect();
    Some(AchievementsInfo {
        provider: Some(AchievementsProvider::Recomp),
        total: list.len() as i64,
        unlocked,
        points: (total > 0).then_some(AchievementsInfoPoints { earned, total }),
        url: None,
        list,
    })
}

/// What reading one place's executable gave.
enum Read {
    /// Nothing of this game's here.
    Skip,
    /// The game's lists, per language.
    Lists(Option<String>, IndexMap<String, Vec<XdbfAchievement>>),
    /// This game's executable, without an achievement table.
    NoTable(Option<String>),
}

/// The reader [`create_recomp_achievements`] makes.
pub struct RecompAchievements {
    inner: Arc<Inner>,
}

struct Inner {
    deps: RecompAchievementsDeps,
    /// Recompilation id + title id -> its unlock file, once found; or `None`: not found since the last play session.
    unlock_paths: Mutex<HashMap<String, Option<PathBuf>>>,
    /// Recompilation id -> what its game's executable gave (the kept file, read once).
    kept: Mutex<HashMap<String, Option<KeptFile>>>,
    /// Recompilations played since their executable was last looked for.
    played_since: Mutex<HashSet<String>>,
    /// Reads of the executable in progress, so two page opens do not both read it. The text of a panic is the error: a
    /// panic that left a shared future would reach only one of its callers.
    reading: Mutex<HashMap<String, Shared<BoxFuture<'static, Result<KeptFile, String>>>>>,
}

pub fn create_recomp_achievements(deps: RecompAchievementsDeps) -> RecompAchievements {
    RecompAchievements {
        inner: Arc::new(Inner {
            deps,
            unlock_paths: Mutex::new(HashMap::new()),
            kept: Mutex::new(HashMap::new()),
            played_since: Mutex::new(HashSet::new()),
            reading: Mutex::new(HashMap::new()),
        }),
    }
}

impl Inner {
    fn language(&self) -> String {
        match &self.deps.language {
            Some(language) => language(),
            None => main_language(),
        }
    }

    fn cache_file(&self, recomp_id: &str) -> PathBuf {
        let hash = hex::encode(Sha1::digest(recomp_id.as_bytes()));
        self.deps.dir.join(format!("{}.json", &hash[..16]))
    }

    async fn load(&self, recomp_id: &str) -> Option<KeptFile> {
        if let Some(known) = self.kept.lock().get(recomp_id) {
            return known.clone();
        }
        // PORT-NOTE: the TypeScript took any JSON with the right version, id and a `places` array; a kept file whose
        // other fields are not what this writes is taken as no kept file (the executable is read again).
        let file = match fsx::read_text(&self.cache_file(recomp_id)).await {
            Some(raw) => serde_json::from_str::<KeptFile>(&raw)
                .ok()
                .filter(|raw| raw.version == 2 && raw.recomp_id == recomp_id),
            None => None,
        };
        self.kept.lock().insert(recomp_id.to_string(), file.clone());
        file
    }

    async fn remember(&self, file: &KeptFile) {
        self.kept
            .lock()
            .insert(file.recomp_id.clone(), Some(file.clone()));
        let write = async {
            tokio::fs::create_dir_all(&self.deps.dir).await?;
            let path = self.cache_file(&file.recomp_id);
            let temp = PathBuf::from(format!("{}.{}.tmp", text(&path), std::process::id()));
            tokio::fs::write(&temp, serde_json::to_string(file)?).await?;
            tokio::fs::rename(&temp, &path).await?;
            anyhow::Ok(())
        };
        if let Err(err) = write.await {
            self.deps.log.warn(format!(
                "recomp achievements: could not keep {}: {err}",
                file.recomp_id
            ));
        }
    }

    /// Whether a kept answer still stands for `src` looked for in `places`.
    async fn still_good(
        &self,
        file: &KeptFile,
        src: &RecompAchievementSource,
        places: &[String],
    ) -> bool {
        if let (Some(wanted), Some(kept)) = (&src.title_id, &file.title_id) {
            if !wanted.is_empty() && !kept.is_empty() && kept != wanted {
                return false;
            }
        }
        // The game's list never changes.
        if file.lists.is_some() {
            return true;
        }
        if file.places != places {
            return false;
        }
        if file.files.is_empty() {
            return !self.played_since.lock().contains(&src.recomp_id);
        }
        for f in &file.files {
            match seen(&f.path).await {
                Some(now) if now.size == f.size && same_time(now.mtime_ms, f.mtime_ms) => {}
                _ => return false,
            }
        }
        true
    }

    /// The executable at `path`: this game's lists, or that it has none.
    async fn read_place(&self, src: &RecompAchievementSource, path: &str) -> anyhow::Result<Read> {
        let Some(bytes) = xex_bytes(path).await? else {
            return Ok(Read::Skip);
        };
        let data = read_xex_title_data_async(&bytes).await?;
        // Another game's executable (a disc image picked for something else): not this one's list.
        if let (Some(wanted), Some(found)) = (&src.title_id, &data.title_id) {
            if found != wanted {
                return Ok(Read::Skip);
            }
        }
        let title_id = src.title_id.clone().or(data.title_id);
        let mut lists: IndexMap<String, Vec<XdbfAchievement>> = IndexMap::new();
        for (lang, number) in XLANGUAGE {
            let parsed = data
                .xdbf
                .as_deref()
                .and_then(|xdbf| parse_xdbf(xdbf, Some(*number)));
            if let Some(parsed) = parsed.filter(|p| !p.achievements.is_empty()) {
                lists.insert(lang.to_string(), parsed.achievements);
            }
        }
        Ok(if lists.is_empty() {
            Read::NoTable(title_id)
        } else {
            Read::Lists(title_id, lists)
        })
    }

    /// Read the game's executable from the places it may be in (the slow part: run once per answer kept).
    async fn read_executable(&self, src: &RecompAchievementSource, places: &[String]) -> KeptFile {
        let mut files: Vec<Seen> = Vec::new();
        let none =
            |title_id: Option<String>, game_root: Option<String>, files: Vec<Seen>| KeptFile {
                version: 2,
                recomp_id: src.recomp_id.clone(),
                title_id,
                lists: None,
                game_root,
                places: places.to_vec(),
                files,
            };
        // The first executable of this game without a table: (title id, game root).
        let mut fallback: Option<(Option<String>, Option<String>)> = None;
        for (i, place) in places.iter().enumerate() {
            let Some(info) = fsx::stat(Path::new(place)).await else {
                continue;
            };
            // The install folder and a game folder hold the executable; a game file may be it or a disc image.
            let path = if info.is_dir() {
                match find_xex(Path::new(place), if i == 0 { 3 } else { 2 }).await {
                    Some(found) => text(&found),
                    None => continue,
                }
            } else {
                place.clone()
            };
            let Some(at) = seen(&path).await else {
                continue;
            };
            files.push(at);
            let game_root = info.is_dir().then(|| text(dirname(Path::new(&path))));
            match self.read_place(src, &path).await {
                Ok(Read::Skip) => {}
                Ok(Read::Lists(title_id, lists)) => {
                    return KeptFile {
                        lists: Some(lists),
                        ..none(title_id, game_root, files)
                    };
                }
                Ok(Read::NoTable(title_id)) => {
                    if fallback.is_none() {
                        fallback = Some((title_id, game_root));
                    }
                }
                Err(err) => self.deps.log.debug(format!(
                    "recomp achievements: could not read the executable in {place}: {err}"
                )),
            }
        }
        match fallback {
            Some((title_id, game_root)) => none(title_id, game_root, files),
            None => none(None, None, files),
        }
    }

    /// What the game's executable gives: kept, or read now (once at a time).
    async fn from_executable(
        self: &Arc<Self>,
        src: &Arc<RecompAchievementSource>,
        game: &Game,
    ) -> KeptFile {
        let places: Vec<String> = std::iter::once(text(&src.install))
            .chain(src.game_files.iter().map(|p| text(p)))
            .chain(game.rom_path.clone())
            .filter(|p| !p.is_empty() && !remote(p))
            .collect();
        if let Some(file) = self.load(&src.recomp_id).await {
            if self.still_good(&file, src, &places).await {
                return file;
            }
        }
        let work = {
            // Looked up and added under one lock, so two reads on different threads cannot both start one.
            let mut reading = self.reading.lock();
            let running = reading.get(&src.recomp_id).cloned();
            match running {
                Some(running) => running,
                None => {
                    let this = self.clone();
                    let src = src.clone();
                    let recomp_id = src.recomp_id.clone();
                    let work = async move {
                        this.played_since.lock().remove(&src.recomp_id);
                        let read = async {
                            let next = this.read_executable(&src, &places).await;
                            this.remember(&next).await;
                            next
                        };
                        let next = match crate::main_process::catch_panic_async(read).await {
                            Ok(next) => next,
                            Err(panic) => {
                                // `.finally(...)`: the next question reads again. Whoever waits gets the failure.
                                this.reading.lock().remove(&src.recomp_id);
                                return Err(playout_shared::panics::panic_text(&*panic));
                            }
                        };
                        this.reading.lock().remove(&src.recomp_id);
                        Ok(next)
                    }
                    .boxed()
                    .shared();
                    reading.insert(recomp_id, work.clone());
                    // As a promise does, the read goes on to its end (and is kept) when nobody waits for it any more.
                    crate::main_process::spawn_awaited(work.clone().map(drop));
                    work
                }
            }
        };
        match work.await {
            Ok(file) => file,
            Err(panic) => crate::main_process::rethrow(Box::new(panic)),
        }
    }

    /// Where the recompilation's achievements.toml may be: beside the game's data, as the runtime looks.
    async fn metadata_roots(
        &self,
        src: &RecompAchievementSource,
        file: &KeptFile,
    ) -> Vec<MetadataRoot> {
        let mut roots: Vec<MetadataRoot> = Vec::new();
        if let Some(game_root) = file.game_root.as_deref().filter(|root| !root.is_empty()) {
            let game_root = Path::new(game_root);
            if is_inside(&src.install, game_root) {
                // Its parent only while that is still the recompilation's own folder (the install folder's parent
                // is shared).
                let parent = dirname(game_root);
                roots.push(MetadataRoot {
                    dir: game_root.to_path_buf(),
                    parent: parent != game_root && is_inside(&src.install, parent),
                });
            }
        }
        for p in &src.game_files {
            if remote(&p.to_string_lossy()) {
                continue;
            }
            if fsx::stat(p).await.is_some_and(|info| info.is_dir()) {
                roots.push(MetadataRoot {
                    dir: p.clone(),
                    parent: true,
                });
            }
        }
        roots.push(MetadataRoot {
            dir: src.install.clone(),
            parent: false,
        });
        roots
    }

    /// The game's achievement definitions: its executable's list with the recompilation's own entries laid over it.
    async fn definitions(
        self: &Arc<Self>,
        src: &Arc<RecompAchievementSource>,
        game: &Game,
    ) -> Definitions {
        let file = self.from_executable(src, game).await;
        let base: Vec<XdbfAchievement> = match &file.lists {
            Some(lists) => lists
                .get(&self.language())
                .or_else(|| lists.get("en"))
                .or_else(|| lists.values().next())
                .cloned()
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let toml = find_achievements_toml(&self.metadata_roots(src, &file).await).await;
        let own = match toml {
            Some(toml) => read_achievements_toml(&toml).await,
            None => None,
        };
        Definitions {
            title_id: src.title_id.clone().or(file.title_id),
            achievements: match own {
                Some(own) => merge_achievements(&base, &own),
                None => base,
            },
        }
    }

    async fn unlock_file(
        &self,
        src: &RecompAchievementSource,
        title_id: Option<&str>,
    ) -> Option<PathBuf> {
        let key = format!("{}\n{}", src.recomp_id, title_id.unwrap_or(""));
        let known = self.unlock_paths.lock().get(&key).cloned();
        if let Some(known) = known {
            // Not found since the last play session: it can only appear while the game runs.
            let known = known?;
            if fsx::stat(&known).await.is_some_and(|info| info.is_file()) {
                return Some(known);
            }
        }
        let catalog_folder = src
            .folder
            .as_deref()
            .filter(|folder| !folder.is_empty())
            .and_then(|folder| expand_achievements_folder(folder, &src.ctx));
        let save_folders: Vec<PathBuf> = src
            .save_templates
            .iter()
            .filter_map(|t| expand_save_template(t, &src.ctx).map(PathBuf::from))
            .filter(|p| {
                let p = p.to_string_lossy();
                !p.is_empty() && is_absolute(&p) && !remote(&p)
            })
            .collect();
        let found = locate_unlock_file(&UnlockLookup {
            title_id: title_id.map(str::to_string),
            catalog_folder,
            save_folders,
            install: src.install.clone(),
            roots: unlock_roots(&src.ctx),
        })
        .await;
        self.unlock_paths.lock().insert(key, found.clone());
        found
    }
}

#[async_trait]
impl RecompAchievementsReader for RecompAchievements {
    async fn read(&self, game: &Game, recomp_id: &str) -> anyhow::Result<Option<AchievementsInfo>> {
        let Some(src) = (self.inner.deps.source)(recomp_id).await else {
            return Ok(None);
        };
        let catalog_id = src.title_id.as_ref().map(|id| id.to_uppercase());
        let source = Arc::new(RecompAchievementSource {
            title_id: catalog_id.filter(|id| TITLE_ID.is_match(id)),
            ..src
        });
        let defs = self.inner.definitions(&source, game).await;
        let title_id = source.title_id.clone().or_else(|| defs.title_id.clone());
        let path = self.inner.unlock_file(&source, title_id.as_deref()).await;
        let unlocks = match path {
            Some(path) => read_unlock_file(&path).await,
            None => None,
        };
        Ok(achievements_info(Some(&defs), unlocks.as_ref()))
    }

    fn played(&self, recomp_id: &str) {
        let prefix = format!("{recomp_id}\n");
        self.inner
            .unlock_paths
            .lock()
            .retain(|key, _| !key.starts_with(&prefix));
        self.inner.played_since.lock().insert(recomp_id.to_string());
    }
}
