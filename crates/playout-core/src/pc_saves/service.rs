//! PC Saves (docs/USER-GUIDE.md, "Saves of PC games you added"): for a PC game the user added (source 'manual'), the
//! user picks its save folder; PlayOut copies it into `<Emulation folder>/PC Saves/<Title (key hash)>/` after play
//! and copies a newer copy back before play, with the recompilations' machinery (recomp/cloud: current/ + meta.json,
//! three-way hashes, backups of whatever is replaced in `<userData>/pc-save-backups`, all-or-nothing restores). The
//! Emulation folder sync (streaming/emulation_sync) carries the copy to the other PCs; each copy holds that sync off
//! while it swaps files.
//!
//! The copy folder is named after the game's stable key (game_metadata_key, frozen when the folder is chosen), so the
//! same game on another PC finds it although library ids differ. A folder that only looks like the game's (same
//! title, another key) is used only after the user said yes ("Use the copy from <PC>?"). Saves are never deleted
//! outside what a restore replaces (and that is backed up first); Clear forgets the folder and leaves both sides as
//! they are.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, LazyLock, OnceLock, Weak};
use std::time::Duration;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use playout_shared::api::{SaveConflictKeep, Unsubscribe};
use playout_shared::metadata_edit::game_metadata_key;
use playout_shared::pc_saves::{
    PcSaveFolderCheck, PcSaveView, PcSaveViewConfirm, PcSaveViewConflict, PC_SAVES_CONFIRM_BYTES,
    PC_SAVES_FOLDER,
};
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, LaunchError, LaunchErrorKind, PcSavesChangedPayload, PlayOutEvent, PlayOutEventName,
    SourceId,
};
use sha1::{Digest, Sha1};
use unicode_normalization::UnicodeNormalization;

use crate::events::EventBus;
use crate::i18n::t_main;
use crate::launcher::types::{BeforeGameLaunchOptions, LauncherService, RunningGame};
use crate::logger::Logger;
use crate::recomp::cloud::{
    read_copy_meta, resolve_conflict, sync_saves, CloudMeta, CloudSyncDeps, SaveConflictAnswer,
    SyncDirection,
};
use crate::recomp::saves::{to_save_template, SaveContext};
use crate::save_copy::shared::{create_keyed_lock, folder_names_within, machine_id_of, KeyedLock};
use crate::util::paths::{
    known_folders as real_known_folders, normalize_path, resolve, KnownFolders,
};

use super::folders::{
    check_save_folder, parent_still_there, refuse_path, OtherSaveFolder, SaveFolderRules,
};
use super::state::{
    create_pc_saves_store, fresh_copy_state, PcSaveProposed, PcSaveRecord, PcSavesFile,
    PcSavesStore, SaveCopyState,
};

/// What PC Saves uses of the library (TS: `{ getGame(id: string): Game | undefined }`); LibraryService is one.
pub trait PcSavesLibrary: Send + Sync {
    fn get_game(&self, id: &str) -> Option<Game>;
}

impl PcSavesLibrary for crate::services::library_service::LibraryService {
    fn get_game(&self, id: &str) -> Option<Game> {
        crate::services::library_service::LibraryService::get_game(self, id)
    }
}

/// What PC Saves uses of the launcher (TS: `Pick<LauncherService, 'running'>`); every LauncherService is one.
pub trait PcSavesLauncher: Send + Sync {
    fn running(&self) -> Option<RunningGame>;
}

impl<T: LauncherService + ?Sized> PcSavesLauncher for T {
    fn running(&self) -> Option<RunningGame> {
        LauncherService::running(self)
    }
}

pub struct PcSavesDeps {
    pub user_data: PathBuf,
    pub library: Arc<dyn PcSavesLibrary>,
    pub launcher: Arc<dyn PcSavesLauncher>,
    /// TS: `Pick<EventBus, 'on' | 'emit'>`.
    pub events: Arc<EventBus>,
    /// Settings › Library › "Copy saves of games you added".
    pub enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    /// The Emulation folder in use (Settings › Library).
    pub emulation_dir: Arc<dyn Fn() -> PathBuf + Send + Sync>,
    /// PlayOut's own folders, never a save folder (its install folder, Recompilations, Emulators...).
    pub own_folders: Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>,
    /// Holds the Emulation folder sync off while a copy swaps files (streaming.hold_emulation_sync).
    pub hold_sync: Option<Arc<dyn Fn() -> Unsubscribe + Send + Sync>>,
    /// The Emulation folder is being moved: no copy starts meanwhile.
    pub moving: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub log: Logger,
    pub documents: Option<PathBuf>,
    // --- seams (tests) ---
    pub known_folders: Option<Arc<dyn Fn() -> KnownFolders + Send + Sync>>,
    pub machine: Option<String>,
    /// This install's own id in the copies' meta.json (default: machine_id_of(user_data)).
    pub machine_id: Option<String>,
    pub now: Option<Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>>,
    /// The records file (default `<userData>/pc-saves.json`).
    pub file: Option<PathBuf>,
    /// How long after a game closed its saves are copied (its files closed; default 2 s).
    pub after_play_delay_ms: Option<u64>,
}

/// How long reading the PC Saves folder may take (an Emulation folder on a drive that is gone).
const FOLDER_READ_MS: u64 = 1500;
const TITLE_CHARS: usize = 40;
/// How soon after its before-play copy a session must start to count as started with Play (a start that failed after
/// the copy leaves no session; a PeerParty one started later is not copied).
const ARMED_MS: i64 = 2 * 60_000;

/// The short stable hash of a key that ends its copy folder's name.
pub fn key_hash(key: &str) -> String {
    let digest = Sha1::digest(key.to_lowercase().as_bytes());
    let mut hash = hex::encode(digest);
    hash.truncate(10);
    hash
}

/// What JavaScript's `\s` (and `trim`) counts as white space.
fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// "<Title cut to 40> (<key hash>)", safe as a Windows folder name.
pub fn copy_folder_name(title: &str, key: &str) -> String {
    // Characters that cannot be in a file name (control characters among them), then runs of white space, each
    // become one space: together, every run of either is one space.
    let mut spaced = String::with_capacity(title.len());
    let mut in_run = false;
    for c in title.chars() {
        let replaced = matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            || c <= '\u{001F}'
            || is_js_space(c);
        if replaced {
            if !in_run {
                spaced.push(' ');
            }
            in_run = true;
        } else {
            spaced.push(c);
            in_run = false;
        }
    }
    // `.slice(0, 40)` counts UTF-16 units.
    // PORT-NOTE: a character outside the BMP that straddles the cut is dropped whole (JavaScript kept half of it,
    // an unpaired surrogate no folder name should carry).
    let mut cut = String::new();
    let mut units = 0;
    for c in spaced.trim_matches(' ').chars() {
        units += c.len_utf16();
        if units > TITLE_CHARS {
            break;
        }
        cut.push(c);
    }
    let clean = cut.trim_end_matches(['.', ' ']);
    let clean = if clean.is_empty() { "Game" } else { clean };
    format!("{clean} ({})", key_hash(key))
}

/// A title compared across PCs: letters and digits only, lower case.
pub fn title_key(title: &str) -> String {
    title
        .nfkd()
        .collect::<String>()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .collect()
}

fn is_eligible(game: &Game) -> bool {
    game.source == SourceId::Manual && game.remote.is_none()
}

/// `os.hostname()`: this PC's name as the network knows it (the DNS host name the TypeScript version wrote into the
/// copies' meta.json, not Windows' upper-case NetBIOS name).
fn hostname() -> String {
    static NAME: LazyLock<String> = LazyLock::new(crate::host::os::host_name);
    NAME.clone()
}

/// Which way a copy goes (the TS `'before-play' | 'after-play' | 'manual'`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    BeforePlay,
    AfterPlay,
    Manual,
}

impl Direction {
    const fn as_str(self) -> &'static str {
        match self {
            Direction::BeforePlay => "before-play",
            Direction::AfterPlay => "after-play",
            Direction::Manual => "manual",
        }
    }
}

/// What one copy does (the TS `run` callback of `sync`).
#[derive(Debug, Clone, Copy)]
enum CopyRun {
    Sync(Direction),
    Resolve(SaveConflictKeep),
}

impl CopyRun {
    /// The copy's name in the log.
    fn label(self) -> String {
        match self {
            CopyRun::Sync(direction) => direction.as_str().to_string(),
            CopyRun::Resolve(keep) => format!("keep {}", keep.as_str()),
        }
    }
}

enum Pick {
    Use {
        name: String,
        switched: bool,
    },
    Ask {
        name: String,
        machine: String,
        title: String,
    },
    Unreachable,
}

/// `refused_now`'s answer.
enum FolderCheck {
    Refused(String),
    /// `make`: the save folder is gone and may be made again.
    Usable {
        make: bool,
    },
}

/// Folder names compared the same way on every PC (case-blind, then by UTF-16 code unit, as JavaScript compares
/// strings).
fn by_name(a: &str, b: &str) -> Ordering {
    a.to_lowercase()
        .encode_utf16()
        .cmp(b.to_lowercase().encode_utf16())
}

/// A text that is there and not empty (a JavaScript truthy string).
fn filled(text: Option<&String>) -> Option<&str> {
    text.map(String::as_str).filter(|t| !t.is_empty())
}

fn to_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Node's `dirname`.
fn dirname(path: &str) -> PathBuf {
    match Path::new(path).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        Some(_) => PathBuf::from("."),
        // A root is its own parent.
        None => PathBuf::from(path),
    }
}

fn install_of(game: &Game) -> Option<PathBuf> {
    match &game.install_dir {
        Some(dir) => Some(PathBuf::from(dir)),
        None => filled(game.exe_path.as_ref()).map(dirname),
    }
}

/// The Emulation folder sync held off while a copy swaps files: let go when dropped, however the copy ended (the TS
/// `finally`).
struct SyncHold(Option<Unsubscribe>);

impl Drop for SyncHold {
    fn drop(&mut self) {
        if let Some(release) = self.0.take() {
            release();
        }
    }
}

/// Run `work` on a task of its own and wait for it. A TypeScript promise goes on whether or not its caller still
/// waits; a Rust future stops when it is dropped, and a copy dropped half-way would leave saves half swapped.
async fn on_own_task<T: Send + 'static>(
    work: impl Future<Output = anyhow::Result<T>> + Send + 'static,
) -> anyhow::Result<T> {
    match crate::main_process::spawn_awaited(work).await {
        Ok(result) => result,
        Err(err) => match err.try_into_panic() {
            Ok(panic) => crate::main_process::rethrow(panic),
            // The runtime is shutting down.
            Err(err) => Err(err.into()),
        },
    }
}

struct Inner {
    deps: PcSavesDeps,
    log: Logger,
    store: PcSavesStore,
    lock: KeyedLock,
    machine: String,
    machine_id: OnceLock<String>,
    backups_dir: PathBuf,
    /// Games started through Play, with when their before-play copy ran (ms since the epoch): only a session that
    /// started right after it (ARMED_MS) is copied after play.
    armed: Mutex<HashMap<String, i64>>,
    /// The after-play copies still waiting for their delay.
    timers: Mutex<HashMap<u64, tokio::task::JoinHandle<()>>>,
    next_timer: AtomicU64,
    off_ended: Mutex<Option<Unsubscribe>>,
    /// The runtime the service was made on, for work started from an event listener that runs outside it.
    runtime: Option<tokio::runtime::Handle>,
}

/// PC Saves: see the module comment.
///
/// PORT-NOTE: the TS `PcSavesService` was an interface with one implementation (`createPcSavesService`); here it is
/// that implementation.
pub struct PcSavesService {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for PcSavesService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PcSavesService").finish_non_exhaustive()
    }
}

pub fn create_pc_saves_service(deps: PcSavesDeps) -> PcSavesService {
    let file = deps
        .file
        .clone()
        .unwrap_or_else(|| deps.user_data.join("pc-saves.json"));
    let machine = deps.machine.clone().unwrap_or_else(hostname);
    let machine_id = OnceLock::new();
    if let Some(id) = &deps.machine_id {
        let _ = machine_id.set(id.clone());
    }
    let inner = Arc::new(Inner {
        log: deps.log.clone(),
        store: create_pc_saves_store(file),
        lock: create_keyed_lock(),
        machine,
        machine_id,
        backups_dir: deps.user_data.join("pc-save-backups"),
        armed: Mutex::new(HashMap::new()),
        timers: Mutex::new(HashMap::new()),
        next_timer: AtomicU64::new(0),
        off_ended: Mutex::new(None),
        runtime: tokio::runtime::Handle::try_current().ok(),
        deps,
    });
    let weak: Weak<Inner> = Arc::downgrade(&inner);
    let off_ended = inner
        .deps
        .events
        .on(PlayOutEventName::SessionEnded, move |event| {
            let PlayOutEvent::SessionEnded(payload) = event else {
                return;
            };
            if let Some(inner) = weak.upgrade() {
                inner.session_ended(&payload.game_id, &payload.started_at);
            }
        });
    *inner.off_ended.lock() = Some(off_ended);
    PcSavesService { inner }
}

impl Inner {
    fn folders(&self) -> KnownFolders {
        match &self.deps.known_folders {
            Some(known_folders) => known_folders(),
            None => real_known_folders(),
        }
    }

    fn machine_id(&self) -> String {
        self.machine_id
            .get_or_init(|| machine_id_of(&self.deps.user_data))
            .clone()
    }

    fn now(&self) -> DateTime<Utc> {
        match &self.deps.now {
            Some(now) => now(),
            None => Utc::now(),
        }
    }

    fn enabled(&self) -> bool {
        (self.deps.enabled)()
    }

    fn moving(&self) -> bool {
        self.deps.moving.as_ref().is_some_and(|moving| moving())
    }

    fn emulation_dir(&self) -> PathBuf {
        resolve((self.deps.emulation_dir)())
    }

    fn copies_root(&self) -> PathBuf {
        self.emulation_dir().join(PC_SAVES_FOLDER)
    }

    fn running(&self, game_id: &str) -> bool {
        self.deps
            .launcher
            .running()
            .is_some_and(|running| running.game_id == game_id)
    }

    fn game_of(&self, game_id: &str) -> anyhow::Result<Game> {
        match self.deps.library.get_game(game_id) {
            Some(game) if is_eligible(&game) => Ok(game),
            _ => Err(anyhow::Error::msg(t_main("mainPcSaves.notManual", None))),
        }
    }

    fn rules_for(&self, game: &Game, file: &PcSavesFile) -> SaveFolderRules {
        let mut own = vec![
            self.emulation_dir(),
            self.deps.user_data.clone(),
            self.backups_dir.clone(),
        ];
        own.extend((self.deps.own_folders)());
        SaveFolderRules {
            folders: self.folders(),
            documents: self.deps.documents.clone(),
            install: install_of(game),
            exe_path: game.exe_path.as_ref().map(PathBuf::from),
            own,
            others: file
                .games
                .iter()
                .filter(|(id, _)| id.as_str() != game.id)
                .map(|(id, r)| OtherSaveFolder {
                    title: self
                        .deps
                        .library
                        .get_game(id)
                        .map_or_else(|| r.title.clone(), |g| g.title),
                    folder: PathBuf::from(&r.folder),
                })
                .collect(),
        }
    }

    fn to_view(&self, game_id: &str, rec: Option<&PcSaveRecord>) -> PcSaveView {
        PcSaveView {
            game_id: game_id.to_string(),
            feature_on: self.enabled(),
            folder: rec.map(|r| r.folder.clone()),
            copy_dir: rec
                .and_then(|r| filled(r.copy_folder.as_ref()))
                .map(|name| to_text(&self.copies_root().join(name))),
            synced_at: rec.and_then(|r| r.state.synced_at.clone()),
            copy_machine: rec.and_then(|r| r.copy_machine.clone()),
            pending: rec.is_some_and(|r| r.state.pending),
            error: rec.and_then(|r| r.state.error.clone()),
            conflict: rec
                .and_then(|r| r.state.conflict.as_ref())
                .map(|c| PcSaveViewConflict {
                    local_at: c.local_at.clone(),
                    cloud_at: c.cloud_at.clone(),
                    cloud_device: c.cloud_device.clone(),
                    gone: c.gone,
                }),
            confirm: rec
                .and_then(|r| r.proposed.as_ref())
                .map(|p| PcSaveViewConfirm {
                    machine: p.machine.clone(),
                    title: p.title.clone(),
                }),
            running: self.running(game_id),
        }
    }

    /// The records with their last-synced hashes valid for the Emulation folder in use: when it changed (and was not
    /// moved with its copies), every last-synced hash is forgotten, so a copy already in the new folder that differs
    /// from the saves is a conflict for the user, never a silent copy back over them.
    async fn file_for(&self, root_dir: &Path) -> anyhow::Result<PcSavesFile> {
        let same_root = |f: &PcSavesFile| {
            filled(f.saves_root.as_ref())
                .is_some_and(|root| normalize_path(root) == normalize_path(root_dir))
        };
        let f = self.store.read().await;
        if same_root(&f) {
            return Ok(f);
        }
        self.store
            .update(|ff| {
                if same_root(ff) {
                    return;
                }
                if filled(ff.saves_root.as_ref()).is_some() {
                    for r in ff.games.values_mut() {
                        r.state.synced_hash = None;
                        r.state.conflict = None;
                        r.state.pending = false;
                        r.state.error = None;
                        r.proposed = None;
                    }
                }
                ff.saves_root = Some(to_text(root_dir));
            })
            .await
    }

    async fn save_record(
        &self,
        game_id: &str,
        f: impl FnOnce(&mut PcSaveRecord) + Send,
    ) -> anyhow::Result<PcSavesFile> {
        self.store
            .update(|file| {
                if let Some(r) = file.games.get_mut(game_id) {
                    f(r);
                }
            })
            .await
    }

    /// Whether this PC wrote the copy `meta` describes: by install id when both have one, else by the PC's name.
    ///
    /// PORT-NOTE: recomp/cloud's `isOwnCopy` rule, kept here in its two lines: the TS passed it a bare
    /// `{ machine, machineId }` where it took the copy's whole dependencies.
    fn is_own_copy(&self, meta: &CloudMeta) -> bool {
        let own_id = self.machine_id();
        match filled(meta.machine_id.as_ref()) {
            Some(theirs) if !own_id.is_empty() => theirs == own_id,
            _ => meta.machine == self.machine,
        }
    }

    /// The copy folder for a record. Folders other games on this PC use are never one. With folders ending in
    /// " (<key hash>)" there (two PCs that chose the folder before the Emulation folder sync carried either copy made
    /// one each, named after their own titles), every PC takes the same one, the first by name — switching from its
    /// own (a difference is then a conflict, never a silent copy). Else the one chosen before, else one whose
    /// meta.json names this key, else a single folder another PC made for a game with the same title (asked about
    /// first), else a new one.
    async fn pick_copy(&self, rec: &PcSaveRecord, game_id: &str, file: &PcSavesFile) -> Pick {
        let root = self.copies_root();
        let Some(names) = folder_names(&root, FOLDER_READ_MS).await else {
            return Pick::Unreachable;
        };
        let taken: HashSet<String> = file
            .games
            .iter()
            .filter(|(id, _)| id.as_str() != game_id)
            .filter_map(|(_, r)| filled(r.copy_folder.as_ref()).map(str::to_lowercase))
            .collect();
        let mut free: Vec<String> = names
            .into_iter()
            .filter(|n| !taken.contains(&n.to_lowercase()))
            .collect();
        free.sort_by(|a, b| by_name(a, b));
        let suffix = format!(" ({})", key_hash(&rec.key));
        let exact: Vec<String> = free
            .iter()
            .filter(|n| n.to_lowercase().ends_with(&suffix))
            .cloned()
            .collect();
        if let Some(copy_folder) = filled(rec.copy_folder.as_ref()) {
            let wanted = copy_folder.to_lowercase();
            let stored = free.iter().find(|x| x.to_lowercase() == wanted).cloned();
            // A copy the user said yes to (another key's folder) stays while it is there.
            if let Some(first) = exact.first() {
                if wanted.ends_with(&suffix) || stored.is_none() {
                    return Pick::Use {
                        name: first.clone(),
                        switched: first.to_lowercase() != wanted,
                    };
                }
            }
            return Pick::Use {
                name: stored.unwrap_or_else(|| copy_folder.to_string()),
                switched: false,
            };
        }
        if let Some(first) = exact.first() {
            return Pick::Use {
                name: first.clone(),
                switched: false,
            };
        }
        let declined: HashSet<String> = rec
            .declined
            .iter()
            .flatten()
            .map(|d| d.to_lowercase())
            .collect();
        let ours = title_key(&rec.title);
        let mut alike: Vec<(String, String, String)> = Vec::new();
        for name in &free {
            if declined.contains(&name.to_lowercase()) {
                continue;
            }
            let Some(meta) = copy_meta(&root.join(name)).await else {
                continue;
            };
            let Some(extra) = meta.extra.as_ref() else {
                continue;
            };
            if extra.get("kind").map(String::as_str) != Some("pc-saves") {
                continue;
            }
            if filled(extra.get("key"))
                .is_some_and(|key| key.to_lowercase() == rec.key.to_lowercase())
            {
                return Pick::Use {
                    name: name.clone(),
                    switched: false,
                };
            }
            // A same-titled copy this PC made is another game's here (never offered as "the copy from <this PC>").
            if let Some(title) = filled(extra.get("title")) {
                if !ours.is_empty() && title_key(title) == ours && !self.is_own_copy(&meta) {
                    alike.push((name.clone(), meta.machine.clone(), title.to_string()));
                }
            }
        }
        if alike.len() == 1 {
            if let Some((name, machine, title)) = alike.pop() {
                return Pick::Ask {
                    name,
                    machine,
                    title,
                };
            }
        }
        Pick::Use {
            name: copy_folder_name(&rec.title, &rec.key),
            switched: false,
        }
    }

    fn copy_deps(
        &self,
        game: &Game,
        rec: &PcSaveRecord,
        dir: &Path,
        root_dir: &Path,
    ) -> CloudSyncDeps {
        let ctx = SaveContext {
            install: install_of(game).unwrap_or_else(|| PathBuf::from(&rec.folder)),
            folders: self.folders(),
            documents: self.deps.documents.clone(),
        };
        let now = self.now_fn();
        CloudSyncDeps {
            root_dir: root_dir.to_path_buf(),
            dir: dir.to_path_buf(),
            machine: self.machine.clone(),
            machine_id: Some(self.machine_id()),
            log: self.log.clone(),
            now: Some(now),
            backups_dir: self.backups_dir.clone(),
            templates: Some(vec![to_save_template(Path::new(&rec.folder), &ctx)]),
            log_tag: Some("pc saves".to_string()),
            extra_meta: Some(
                [
                    ("kind".to_string(), "pc-saves".to_string()),
                    ("key".to_string(), rec.key.clone()),
                    ("title".to_string(), rec.title.clone()),
                ]
                .into_iter()
                .collect(),
            ),
            roots_by_position: Some(true),
        }
    }

    /// `now`, as the copy machinery takes it.
    fn now_fn(&self) -> Arc<dyn Fn() -> DateTime<Utc> + Send + Sync> {
        match &self.deps.now {
            Some(now) => now.clone(),
            None => Arc::new(Utc::now),
        }
    }

    /// Why the folder cannot be copied now, or that it can: every check made when it was chosen, again (a junction,
    /// programs or a link inside may have come since). A save folder that is gone is made again only while the folder
    /// holding it is there as itself (the game just has not made it yet); gone with its parent, it moved (the game
    /// with it, likely): "choose it again", never a dead folder made and restored into.
    async fn refused_now(
        &self,
        game: &Game,
        rec: &PcSaveRecord,
        file: &PcSavesFile,
    ) -> FolderCheck {
        let rules = self.rules_for(game, file);
        if let Some(refused) = refuse_path(&rec.folder, &rules) {
            return FolderCheck::Refused(refused);
        }
        if tokio::fs::symlink_metadata(&rec.folder).await.is_err() {
            if parent_still_there(&rec.folder).await {
                return FolderCheck::Usable { make: true };
            }
            return FolderCheck::Refused(t_main(
                "mainPcSaves.folder.missing",
                Some(&translate_vars! { "path" => rec.folder.clone() }),
            ));
        }
        match check_save_folder(&rec.folder, &rules).await {
            Ok(_) => FolderCheck::Usable { make: false },
            Err(err) => FolderCheck::Refused(err.to_string()),
        }
    }

    /// One copy (under the game's lock): the record's new state is stored and returned as a view.
    async fn sync(&self, game_id: &str, run: CopyRun) -> anyhow::Result<PcSaveView> {
        let game = self.game_of(game_id)?;
        let root_dir = self.emulation_dir();
        let file = self.file_for(&root_dir).await?;
        let Some(mut rec) = file.games.get(game_id).cloned() else {
            return Ok(self.to_view(game_id, None));
        };
        if !self.enabled() || rec.proposed.is_some() {
            return Ok(self.to_view(game_id, Some(&rec)));
        }
        if self.moving() {
            let error = t_main("mainEmulationMove.busy.moving", None);
            let f = self
                .save_record(game_id, |r| {
                    r.state.pending = true;
                    r.state.error = Some(error);
                })
                .await?;
            return Ok(self.to_view(game_id, f.games.get(game_id)));
        }
        let make = match self.refused_now(&game, &rec, &file).await {
            FolderCheck::Refused(refused) => {
                self.log.warn(format!(
                    "pc saves: {}: {} skipped: {refused}",
                    game.title,
                    run.label()
                ));
                let f = self
                    .save_record(game_id, |r| {
                        r.state.pending = false;
                        r.state.error = Some(refused);
                    })
                    .await?;
                return Ok(self.to_view(game_id, f.games.get(game_id)));
            }
            FolderCheck::Usable { make } => make,
        };
        let (name, switched) = match self.pick_copy(&rec, game_id, &file).await {
            Pick::Unreachable => {
                let error = t_main(
                    "mainRecomp.saves.emulationUnreachable",
                    Some(&translate_vars! { "folder" => root_dir.to_string_lossy() }),
                );
                let f = self
                    .save_record(game_id, |r| {
                        r.state.pending = true;
                        r.state.error = Some(error);
                    })
                    .await?;
                return Ok(self.to_view(game_id, f.games.get(game_id)));
            }
            Pick::Ask {
                name,
                machine,
                title,
            } => {
                self.log.info(format!(
                    "pc saves: {}: {name} (from {machine}) may be its copy; asking",
                    game.title
                ));
                let f = self
                    .save_record(game_id, |r| {
                        r.proposed = Some(PcSaveProposed {
                            name,
                            machine,
                            title,
                        });
                    })
                    .await?;
                return Ok(self.to_view(game_id, f.games.get(game_id)));
            }
            Pick::Use { name, switched } => (name, switched),
        };
        if rec.copy_folder.as_deref() != Some(name.as_str()) || switched {
            let chosen = name.clone();
            let f = self
                .save_record(game_id, |r| {
                    r.copy_folder = Some(chosen);
                    if switched {
                        r.state.synced_hash = None;
                    }
                })
                .await?;
            if let Some(stored) = f.games.get(game_id) {
                rec = stored.clone();
            }
        }
        let dir = self.copies_root().join(&name);
        // A save folder the game has not made (again) yet, in a folder still there: made, so a copy coming back
        // lands in it.
        if make {
            let _ = tokio::fs::create_dir(&rec.folder).await;
        }
        let held = SyncHold(self.deps.hold_sync.as_ref().map(|hold_sync| hold_sync()));
        let cloud = self.copy_deps(&game, &rec, &dir, &root_dir);
        let result = run_copy(run, &rec, &cloud).await;
        drop(held);
        let next = result?;
        let meta = copy_meta(&dir).await;
        let folder = rec.folder.clone();
        let f = self
            .store
            .update(|ff| {
                let Some(r) = ff.games.get_mut(game_id) else {
                    return;
                };
                if normalize_path(&r.folder) != normalize_path(&folder) {
                    return;
                }
                r.state = next;
                // The Emulation folder changed meanwhile: this result belongs to the old one.
                if normalize_path(self.emulation_dir()) != normalize_path(&root_dir) {
                    r.state.synced_hash = None;
                }
                if let Some(meta) = meta {
                    r.copy_machine = Some(meta.machine);
                }
            })
            .await?;
        self.deps
            .events
            .emit(PlayOutEvent::PcSavesChanged(PcSavesChangedPayload {
                game_id: game_id.to_string(),
            }));
        Ok(self.to_view(game_id, f.games.get(game_id)))
    }

    async fn sync_direction(
        &self,
        game_id: &str,
        direction: Direction,
    ) -> anyhow::Result<PcSaveView> {
        self.lock
            .with_lock(game_id, || self.sync(game_id, CopyRun::Sync(direction)))
            .await
    }

    async fn after_play(&self, game_id: &str) {
        let result: anyhow::Result<()> = async {
            let Some(game) = self.deps.library.get_game(game_id) else {
                return Ok(());
            };
            if !is_eligible(&game) {
                return Ok(());
            }
            if !self.store.read().await.games.contains_key(game_id) || !self.enabled() {
                return Ok(());
            }
            if self.running(game_id) {
                return Ok(());
            }
            let v = self.sync_direction(game_id, Direction::AfterPlay).await?;
            if let Some(error) = filled(v.error.as_ref()) {
                self.log
                    .warn(format!("pc saves: {}: after play: {error}", game.title));
            }
            Ok(())
        }
        .await;
        if let Err(err) = result {
            self.log.warn_with(
                format!("pc saves: after play of {game_id} failed"),
                format!("{err:#}"),
            );
        }
    }

    /// Whether a session that started at `started_at` is the one the last before-play copy of `game_id` ran for.
    fn started_with_play(&self, game_id: &str, started_at: &str) -> bool {
        let Some(at) = self.armed.lock().get(game_id).copied() else {
            return false;
        };
        let Some(started) = playout_shared::js_date::date_parse_ms(started_at) else {
            return false;
        };
        // A second of slack: the session's start time and the copy's are read from different clocks' calls.
        started >= at - 1000 && started - at <= ARMED_MS
    }

    /// Start `work` on the runtime (an event listener is not async, and may run outside the runtime).
    fn spawn(
        &self,
        work: impl Future<Output = ()> + Send + 'static,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let handle = tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.runtime.clone());
        match handle {
            Some(handle) => {
                Some(handle.spawn(crate::main_process::log_panic(self.log.clone(), work)))
            }
            None => {
                self.log
                    .warn("pc saves: no runtime to copy saves on; nothing was copied");
                None
            }
        }
    }

    /// 'session:ended'.
    fn session_ended(self: &Arc<Self>, game_id: &str, started_at: &str) {
        let Some(game) = self.deps.library.get_game(game_id) else {
            return;
        };
        if !is_eligible(&game) {
            return;
        }
        // A session replaced by a new Play of the same game is not this one: the new session's end is copied.
        let with_play = self.started_with_play(game_id, started_at);
        if with_play {
            self.armed.lock().remove(game_id);
        }
        let inner = Arc::clone(self);
        let game_id = game_id.to_string();
        if !with_play {
            // Started another way (PeerParty): its saves are left as they are (copied at its next Play).
            let _ = self.spawn(async move {
                if inner.store.read().await.games.contains_key(&game_id) {
                    inner.log.info(format!(
                        "pc saves: {} was not started with Play (PeerParty): its saves were not copied",
                        game.title
                    ));
                }
            });
            return;
        }
        let delay = Duration::from_millis(self.deps.after_play_delay_ms.unwrap_or(2000));
        let id = self.next_timer.fetch_add(1, AtomicOrdering::Relaxed);
        // The lock is held until the timer is listed, so the timer cannot take itself off the list before that.
        let mut timers = self.timers.lock();
        let timer = self.spawn(async move {
            tokio::time::sleep(delay).await;
            // Off the list before the copy starts: dispose() stops waiting timers, never a copy under way.
            inner.timers.lock().remove(&id);
            inner.after_play(&game_id).await;
        });
        if let Some(timer) = timer {
            timers.insert(id, timer);
        }
    }

    async fn set_folder(&self, game_id: &str, path: Option<&str>) -> anyhow::Result<PcSaveView> {
        let game = self.game_of(game_id)?;
        let Some(path) = path else {
            let f = self
                .lock
                .with_lock(game_id, || {
                    self.store.update(|ff| {
                        // The other games keep their order.
                        ff.games.shift_remove(game_id);
                    })
                })
                .await?;
            self.log.info(format!(
                "pc saves: {}: save folder cleared (its saves and their copy are kept)",
                game.title
            ));
            self.deps
                .events
                .emit(PlayOutEvent::PcSavesChanged(PcSavesChangedPayload {
                    game_id: game_id.to_string(),
                }));
            return Ok(self.to_view(game_id, f.games.get(game_id)));
        };
        // A folder inside the Emulation folder being moved in could be chosen: no choosing meanwhile.
        if self.moving() {
            return Err(anyhow::Error::msg(t_main(
                "mainEmulationMove.busy.moving",
                None,
            )));
        }
        let p = resolve(path);
        self.lock
            .with_lock(game_id, || self.choose_folder(&game, &p))
            .await?;
        self.log.info(format!(
            "pc saves: {}: save folder {}",
            game.title,
            p.display()
        ));
        if self.running(game_id) || self.moving() || !self.enabled() {
            let file = self.store.read().await;
            return Ok(self.to_view(game_id, file.games.get(game_id)));
        }
        self.sync_direction(game_id, Direction::Manual).await
    }

    /// The locked part of `set_folder`: the folder is checked, then recorded.
    async fn choose_folder(&self, game: &Game, p: &Path) -> anyhow::Result<()> {
        let game_id = game.id.as_str();
        let file = self.store.read().await;
        let key = match file.games.get(game_id) {
            Some(rec) => rec.key.clone(),
            None => game_metadata_key(game).unwrap_or_else(|| format!("game-{}", game.id)),
        };
        // Two entries of one game (or a modded install found as the same game) would share one copy and overwrite
        // each other's saves.
        let same = file
            .games
            .iter()
            .find(|(id, r)| id.as_str() != game_id && r.key.to_lowercase() == key.to_lowercase());
        if let Some((id, r)) = same {
            let title = self
                .deps
                .library
                .get_game(id)
                .map_or_else(|| r.title.clone(), |g| g.title);
            return Err(anyhow::Error::msg(t_main(
                "mainPcSaves.folder.sameGame",
                Some(&translate_vars! { "title" => title }),
            )));
        }
        check_save_folder(p, &self.rules_for(game, &file)).await?;
        let title = game.title.clone();
        self.store
            .update(|ff| {
                let old = ff.games.get(game_id);
                if old.is_some_and(|old| normalize_path(&old.folder) == normalize_path(p)) {
                    return;
                }
                let record = PcSaveRecord {
                    folder: to_text(p),
                    key,
                    title: old.map_or(title, |old| old.title.clone()),
                    copy_folder: old
                        .and_then(|old| filled(old.copy_folder.as_ref()))
                        .map(str::to_string),
                    proposed: None,
                    declined: old.and_then(|old| old.declined.clone()),
                    copy_machine: old.and_then(|old| old.copy_machine.clone()),
                    // Another folder: what was synced before says nothing about it (a difference is a conflict).
                    state: fresh_copy_state(),
                };
                ff.games.insert(game_id.to_string(), record);
            })
            .await?;
        Ok(())
    }

    async fn answer_copy(&self, game_id: &str, use_: bool) -> anyhow::Result<PcSaveView> {
        let game = self.game_of(game_id)?;
        self.lock
            .with_lock(game_id, || {
                self.store.update(|f| {
                    let Some(r) = f.games.get_mut(game_id) else {
                        return;
                    };
                    let Some(proposed) = r.proposed.take() else {
                        return;
                    };
                    if use_ {
                        r.copy_folder = Some(proposed.name);
                        // Never synced with that copy: a difference from this PC's saves is a conflict, none is a
                        // restore.
                        r.state.synced_hash = None;
                    } else {
                        r.declined.get_or_insert_with(Vec::new).push(proposed.name);
                        r.copy_folder = Some(copy_folder_name(&r.title, &r.key));
                    }
                })
            })
            .await?;
        self.log.info(format!(
            "pc saves: {}: {} the copy offered",
            game.title,
            if use_ { "uses" } else { "does not use" }
        ));
        if self.running(game_id) {
            let file = self.store.read().await;
            return Ok(self.to_view(game_id, file.games.get(game_id)));
        }
        self.sync_direction(game_id, Direction::Manual).await
    }

    async fn before_play(&self, game: &Game, streamed: bool) -> Option<LaunchError> {
        if !is_eligible(game) {
            return None;
        }
        // Started with Play: the session that starts next is copied after (a refused or failed start leaves none).
        self.armed
            .lock()
            .insert(game.id.clone(), Utc::now().timestamp_millis());
        if !self.enabled() {
            return None;
        }
        if self.running(&game.id) {
            // Started again while it runs (or streamed by a paired PC while it runs here): copying back now would
            // rewrite the saves under the running game. The new session's end is copied as usual.
            self.log.info(format!(
                "pc saves: {} is running: its saves are not copied back before this start",
                game.title
            ));
            return None;
        }
        let result: anyhow::Result<Option<LaunchError>> = async {
            if !self.store.read().await.games.contains_key(&game.id) {
                return Ok(None);
            }
            let v = self.sync_direction(&game.id, Direction::BeforePlay).await?;
            if v.conflict.is_some() || v.confirm.is_some() {
                if streamed {
                    self.log.info(format!(
                        "pc saves: {} started by a paired PC with its saves question open; it waits for the player here",
                        game.title
                    ));
                    return Ok(None);
                }
                self.armed.lock().remove(&game.id);
                let message = if let Some(confirm) = &v.confirm {
                    t_main(
                        "mainPcSaves.launch.confirm",
                        Some(&translate_vars! {
                            "title" => game.title.clone(),
                            "machine" => confirm.machine.clone(),
                        }),
                    )
                } else if v.conflict.as_ref().and_then(|c| c.gone) == Some(true) {
                    t_main(
                        "mainPcSaves.launch.gone",
                        Some(&translate_vars! { "title" => game.title.clone() }),
                    )
                } else {
                    t_main(
                        "mainPcSaves.launch.conflict",
                        Some(&translate_vars! { "title" => game.title.clone() }),
                    )
                };
                return Ok(Some(LaunchError {
                    kind: LaunchErrorKind::SaveConflict,
                    message,
                    emulator_id: None,
                    core_file: None,
                }));
            }
            if let Some(error) = filled(v.error.as_ref()) {
                self.log
                    .warn(format!("pc saves: {}: before play: {error}", game.title));
            }
            Ok(None)
        }
        .await;
        match result {
            Ok(refusal) => refusal,
            Err(err) => {
                self.log.warn_with(
                    format!(
                        "pc saves: before play of {} failed; it starts anyway",
                        game.title
                    ),
                    format!("{err:#}"),
                );
                None
            }
        }
    }
}

impl PcSavesService {
    pub async fn view(&self, game_id: &str) -> Option<PcSaveView> {
        let inner = &self.inner;
        let game = inner.deps.library.get_game(game_id)?;
        if !is_eligible(&game) {
            return None;
        }
        let file = inner.store.read().await;
        Some(inner.to_view(game_id, file.games.get(game_id)))
    }

    /// A folder's size and count before it is chosen; fails with a translated refusal.
    pub async fn inspect(&self, game_id: &str, path: &str) -> anyhow::Result<PcSaveFolderCheck> {
        let inner = &self.inner;
        let game = inner.game_of(game_id)?;
        let file = inner.store.read().await;
        let p = resolve(path);
        let measure = check_save_folder(&p, &inner.rules_for(&game, &file)).await?;
        Ok(PcSaveFolderCheck {
            path: to_text(&p),
            bytes: measure.bytes,
            files: measure.files.len() as i64,
            large: measure.bytes > PC_SAVES_CONFIRM_BYTES,
        })
    }

    /// Choose the save folder (validated, then copied at once when the game is not running); `None` clears it.
    pub async fn set_folder(
        &self,
        game_id: &str,
        path: Option<&str>,
    ) -> anyhow::Result<PcSaveView> {
        let inner = self.inner.clone();
        let (game_id, path) = (game_id.to_string(), path.map(str::to_string));
        on_own_task(async move { inner.set_folder(&game_id, path.as_deref()).await }).await
    }

    /// Copy now (refused while the game runs).
    pub async fn sync_now(&self, game_id: &str) -> anyhow::Result<PcSaveView> {
        let inner = &self.inner;
        inner.game_of(game_id)?;
        if inner.running(game_id) {
            return Err(anyhow::Error::msg(t_main(
                "mainRecomp.saves.runningCopiedOnClose",
                None,
            )));
        }
        let (inner, game_id) = (inner.clone(), game_id.to_string());
        on_own_task(async move { inner.sync_direction(&game_id, Direction::Manual).await }).await
    }

    pub async fn resolve(
        &self,
        game_id: &str,
        keep: SaveConflictKeep,
    ) -> anyhow::Result<PcSaveView> {
        let inner = &self.inner;
        inner.game_of(game_id)?;
        if inner.running(game_id) {
            return Err(anyhow::Error::msg(t_main(
                "mainRecomp.saves.runningPick",
                None,
            )));
        }
        let (inner, game_id) = (inner.clone(), game_id.to_string());
        on_own_task(async move {
            inner
                .lock
                .with_lock(&game_id, || inner.sync(&game_id, CopyRun::Resolve(keep)))
                .await
        })
        .await
    }

    /// The answer to "Use the copy from <PC>?".
    pub async fn answer_copy(&self, game_id: &str, use_: bool) -> anyhow::Result<PcSaveView> {
        let (inner, game_id) = (self.inner.clone(), game_id.to_string());
        on_own_task(async move { inner.answer_copy(&game_id, use_).await }).await
    }

    /// Before a manual game starts: a newer copy is copied back. A conflict (or an unanswered question) refuses the
    /// start with a 'save-conflict' error, unless the start is a paired PC's stream (then it starts, the question
    /// waits).
    ///
    /// `context`: `None`, or the launcher's `BeforeGameLaunchOptions` (plain or in `Some`).
    pub async fn before_play(
        &self,
        game: &Game,
        context: impl Into<Option<BeforeGameLaunchOptions>>,
    ) -> Option<LaunchError> {
        let streamed = context.into().is_some_and(|context| context.streamed);
        let (inner, game) = (self.inner.clone(), game.clone());
        on_own_task(async move { Ok(inner.before_play(&game, streamed).await) })
            .await
            .unwrap_or(None)
    }

    /// The copy after a session of `game_id` ended (also run by 'session:ended').
    pub async fn after_play(&self, game_id: &str) {
        let (inner, game_id) = (self.inner.clone(), game_id.to_string());
        let _ = on_own_task(async move {
            inner.after_play(&game_id).await;
            Ok(())
        })
        .await;
    }

    /// The Emulation folder was moved with its copies: the last-synced hashes still hold.
    pub async fn note_emulation_folder_moved(
        &self,
        from: impl AsRef<Path>,
        to: impl AsRef<Path>,
    ) -> anyhow::Result<()> {
        let inner = self.inner.clone();
        let (from, to) = (from.as_ref().to_path_buf(), to.as_ref().to_path_buf());
        on_own_task(async move {
            inner
                .store
                .update(|f| {
                    let was_there = filled(f.saves_root.as_ref())
                        .is_some_and(|root| normalize_path(root) == normalize_path(&from));
                    if was_there {
                        f.saves_root = Some(to_text(&to));
                    }
                })
                .await?;
            Ok(())
        })
        .await
    }

    pub fn dispose(&self) {
        if let Some(off_ended) = self.inner.off_ended.lock().take() {
            off_ended();
        }
        for (_, timer) in self.inner.timers.lock().drain() {
            timer.abort();
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The copy machinery (recomp/cloud, save_copy/shared), as this service calls it

/// The folder names in `dir` (`None` when it cannot be read, or not in time).
async fn folder_names(dir: &Path, ms: u64) -> Option<Vec<String>> {
    folder_names_within(dir, ms).await
}

/// The meta.json of the copy in `dir` (`None` when there is none or it is unreadable).
async fn copy_meta(dir: &Path) -> Option<CloudMeta> {
    read_copy_meta(dir).await
}

/// One copy of `rec`'s save folder: the record's next state.
async fn run_copy(
    run: CopyRun,
    rec: &PcSaveRecord,
    cloud: &CloudSyncDeps,
) -> anyhow::Result<SaveCopyState> {
    let save_paths = [PathBuf::from(&rec.folder)];
    match run {
        CopyRun::Sync(direction) => {
            let direction = match direction {
                Direction::BeforePlay => SyncDirection::BeforePlay,
                Direction::AfterPlay => SyncDirection::AfterPlay,
                Direction::Manual => SyncDirection::Manual,
            };
            Ok(sync_saves(&rec.key, &save_paths, &rec.state, cloud, direction).await)
        }
        CopyRun::Resolve(keep) => {
            let keep = match keep {
                SaveConflictKeep::Local => SaveConflictAnswer::Local,
                SaveConflictKeep::Cloud => SaveConflictAnswer::Cloud,
                SaveConflictKeep::Fresh => SaveConflictAnswer::Fresh,
            };
            resolve_conflict(&rec.key, &save_paths, &rec.state, keep, cloud)
                .await
                .map_err(anyhow::Error::from)
        }
    }
}
