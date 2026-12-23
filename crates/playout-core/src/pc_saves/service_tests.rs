//! Port of `src/main/pc-saves/service.test.ts`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use parking_lot::Mutex;
use playout_shared::api::{SaveConflictKeep, Unsubscribe};
use playout_shared::pc_saves::{PcSaveView, PcSaveViewConfirm, PC_SAVES_FOLDER};
use playout_shared::types::{Game, LaunchErrorKind, PlayOutEvent, SessionEndedPayload};
use regex::Regex;
use serde_json::{json, Value};
use tempfile::TempDir;

use super::service::{
    copy_folder_name, create_pc_saves_service, key_hash, PcSavesDeps, PcSavesLauncher,
    PcSavesLibrary, PcSavesService,
};
use crate::events::EventBus;
use crate::launcher::types::{BeforeGameLaunchOptions, RunningGame};
use crate::logger::{create_logger, Logger};
use crate::recomp::cloud::read_copy_meta;
use crate::streaming::emulation_sync::rules::{is_excluded, SyncScope};
use crate::streaming::emulation_sync::scan::list_tree;
use crate::util::paths::KnownFolders;

struct Fixture {
    /// Removes the folder when the test ends (the TS `afterEach`).
    _tmp: TempDir,
    root: PathBuf,
    emu: PathBuf,
}

/// The TS `beforeEach`.
fn setup() -> Fixture {
    let tmp = tempfile::Builder::new()
        .prefix("playout-pcsaves-")
        .tempdir()
        .expect("a temp folder");
    // The real path: a save folder reached through another name than its own (a short 8.3 name, a link) is refused.
    let real = std::fs::canonicalize(tmp.path()).expect("the temp folder's real path");
    let text = real.to_string_lossy().into_owned();
    let root = match text.strip_prefix("\\\\?\\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => real,
    };
    let emu = root.join("Emulation");
    mkdirp(&emu);
    Fixture {
        _tmp: tmp,
        root,
        emu,
    }
}

struct Games(Mutex<HashMap<String, Game>>);

impl PcSavesLibrary for Games {
    fn get_game(&self, id: &str) -> Option<Game> {
        self.0.lock().get(id).cloned()
    }
}

struct Running(Mutex<Option<RunningGame>>);

impl PcSavesLauncher for Running {
    fn running(&self) -> Option<RunningGame> {
        self.0.lock().clone()
    }
}

struct Pc {
    svc: PcSavesService,
    events: Arc<EventBus>,
    games: Arc<Games>,
    running: Arc<Running>,
    user_data: PathBuf,
    saves: PathBuf,
    enabled: Arc<AtomicBool>,
    moving: Arc<AtomicBool>,
    holds: Arc<Mutex<Vec<i32>>>,
    emulation_dir: Arc<Mutex<PathBuf>>,
    game: Game,
}

impl Drop for Pc {
    /// The TS `afterEach`: `pc.svc.dispose()`.
    fn drop(&mut self) {
        self.svc.dispose();
    }
}

impl Pc {
    fn id(&self) -> &str {
        &self.game.id
    }

    fn add_game(&self, game: &Game) {
        self.games.0.lock().insert(game.id.clone(), game.clone());
    }

    fn set_running(&self, started_at: Option<String>) {
        *self.running.0.lock() = started_at.map(|started_at| RunningGame {
            game_id: self.game.id.clone(),
            started_at,
            ..RunningGame::default()
        });
    }

    /// `svc.setFolder(game.id, path)`.
    async fn set_folder(&self, path: &Path) -> anyhow::Result<PcSaveView> {
        self.svc.set_folder(self.id(), Some(text(path))).await
    }

    async fn view(&self) -> PcSaveView {
        self.svc.view(self.id()).await.expect("the game's view")
    }

    fn end_session(&self, started_at: &str, ended_at: &str) {
        self.events
            .emit(PlayOutEvent::SessionEnded(SessionEndedPayload {
                game_id: self.game.id.clone(),
                started_at: started_at.to_string(),
                ended_at: ended_at.to_string(),
                minutes: 1,
            }));
    }
}

fn folders(base: &Path) -> KnownFolders {
    let profile = base.join("profile");
    KnownFolders {
        user_profile: profile.clone(),
        app_data: profile.join("AppData").join("Roaming"),
        local_app_data: profile.join("AppData").join("Local"),
        program_data: base.join("ProgramData"),
        program_files: base.join("Program Files"),
        program_files_x86: base.join("Program Files (x86)"),
        public_dir: base.join("Public"),
        system_drive: base.to_string_lossy().into_owned(),
    }
}

fn text(path: &Path) -> &str {
    path.to_str().expect("a path that is valid text")
}

/// A game as the library holds it, with `patch` laid over.
fn game(patch: Value) -> Game {
    let mut base = json!({
        "id": "manual:x",
        "source": "manual",
        "externalId": "x",
        "platformId": "pc",
        "title": "",
        "sortTitle": "",
        "installed": true,
        "launch": { "kind": "uri", "uri": "playout://test" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Some(base), Some(patch)) = (base.as_object_mut(), patch.as_object()) {
        for (key, value) in patch {
            base.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(base).expect("a game")
}

/// The game with `patch` laid over (the TS `{ ...game, ...patch }`).
fn patched(original: &Game, patch: Value) -> Game {
    let mut value = serde_json::to_value(original).expect("the game as JSON");
    if let (Some(base), Some(patch)) = (value.as_object_mut(), patch.as_object()) {
        for (key, field) in patch {
            base.insert(key.clone(), field.clone());
        }
    }
    serde_json::from_value(value).expect("a game")
}

fn manual_game(id: &str, exe_path: &Path, title: &str) -> Game {
    game(json!({
        "id": id,
        "source": "manual",
        "externalId": text(exe_path),
        "platformId": "pc",
        "title": title,
        "exePath": text(exe_path),
        "installDir": text(exe_path.parent().expect("the program's folder")),
    }))
}

#[derive(Default)]
struct PcOptions {
    exe: Option<PathBuf>,
    title: Option<&'static str>,
    save_dir: Option<PathBuf>,
    emulation_dir: Option<PathBuf>,
    log: Option<Logger>,
}

fn make_pc(fx: &Fixture, name: &str) -> Pc {
    make_pc_with(fx, name, PcOptions::default())
}

fn make_pc_with(fx: &Fixture, name: &str, opts: PcOptions) -> Pc {
    let base = fx.root.join(name);
    let f = folders(&base);
    let exe = opts.exe.unwrap_or_else(|| {
        base.join("Games")
            .join("Hollow Knight")
            .join("hollow_knight.exe")
    });
    let game = manual_game(
        &format!("manual:{name}:{}", exe.display()),
        &exe,
        opts.title.unwrap_or("Hollow Knight"),
    );
    mkdirp(exe.parent().expect("the program's folder"));
    std::fs::write(&exe, "MZ").expect("the program");
    let saves = opts.save_dir.unwrap_or_else(|| {
        f.user_profile
            .join("AppData")
            .join("LocalLow")
            .join("Team Cherry")
            .join("Hollow Knight")
    });
    mkdirp(&saves);
    let events = Arc::new(EventBus::default());
    let games = Arc::new(Games(Mutex::new(HashMap::from([(
        game.id.clone(),
        game.clone(),
    )]))));
    let running = Arc::new(Running(Mutex::new(None)));
    let user_data = base.join("userData");
    let enabled = Arc::new(AtomicBool::new(true));
    let moving = Arc::new(AtomicBool::new(false));
    let holds: Arc<Mutex<Vec<i32>>> = Arc::new(Mutex::new(Vec::new()));
    let emulation_dir = Arc::new(Mutex::new(
        opts.emulation_dir.unwrap_or_else(|| fx.emu.clone()),
    ));
    let own = base.join("PlayOut");
    let documents = f.user_profile.join("Documents");
    let svc = create_pc_saves_service(PcSavesDeps {
        user_data: user_data.clone(),
        library: games.clone(),
        launcher: running.clone(),
        events: events.clone(),
        enabled: {
            let enabled = enabled.clone();
            Arc::new(move || enabled.load(Ordering::SeqCst))
        },
        emulation_dir: {
            let emulation_dir = emulation_dir.clone();
            Arc::new(move || emulation_dir.lock().clone())
        },
        own_folders: Arc::new(move || vec![own.clone()]),
        hold_sync: Some({
            let holds = holds.clone();
            Arc::new(move || -> Unsubscribe {
                holds.lock().push(1);
                let holds = holds.clone();
                Box::new(move || holds.lock().push(-1))
            })
        }),
        moving: Some({
            let moving = moving.clone();
            Arc::new(move || moving.load(Ordering::SeqCst))
        }),
        log: opts.log.unwrap_or_else(Logger::silent),
        documents: Some(documents),
        known_folders: Some(Arc::new(move || f.clone())),
        machine: Some(name.to_string()),
        machine_id: None,
        now: None,
        file: None,
        after_play_delay_ms: Some(0),
    });
    Pc {
        svc,
        events,
        games,
        running,
        user_data,
        saves,
        enabled,
        moving,
        holds,
        emulation_dir,
        game,
    }
}

fn mkdirp(dir: &Path) {
    std::fs::create_dir_all(dir).expect("a folder");
}

fn write(dir: &Path, file: &str, content: &str) {
    mkdirp(dir);
    std::fs::write(dir.join(file), content).expect("a file");
}

fn read(dir: &Path, file: &str) -> String {
    std::fs::read_to_string(dir.join(file)).expect("the file's text")
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// `fs.readdir(dir)`, sorted; empty when the folder cannot be read.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn copies_of(emu: &Path) -> Vec<String> {
    names_in(&emu.join(PC_SAVES_FOLDER))
}

/// `fs.readdir(dir, { recursive: true })`: every file and folder below `dir`, as paths.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(p.clone());
            }
            out.push(p);
        }
    }
    out
}

fn ends_with(path: &Path, suffix: &str) -> bool {
    path.to_string_lossy().ends_with(suffix)
}

/// `fs.cp(from, to, { recursive: true, force: true })`, leaving out work in progress when `skip_wip`.
fn copy_tree(from: &Path, to: &Path, skip_wip: bool) {
    for p in walk(from) {
        if skip_wip && p.to_string_lossy().contains(".playout-") {
            continue;
        }
        let target = to.join(p.strip_prefix(from).expect("a path below the folder"));
        if p.is_dir() {
            mkdirp(&target);
        } else {
            mkdirp(target.parent().expect("the file's folder"));
            std::fs::copy(&p, &target).expect("the file is copied");
        }
    }
}

/// `fs.symlink(target, link, 'junction')`: a junction on Windows, a symbolic link elsewhere.
fn junction(target: &Path, link: &Path) {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()
            .expect("cmd runs");
        assert!(status.success(), "mklink /J failed");
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target, link).expect("a symbolic link");
    }
}

/// A file of `megabytes` MB that takes no room on the disk (`open` + `truncate`).
fn sparse_file(file: &Path, megabytes: u64) {
    let handle = std::fs::File::create(file).expect("a file");
    handle
        .set_len(megabytes * 1024 * 1024)
        .expect("the file's size");
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

const NOT_STREAMED: Option<BeforeGameLaunchOptions> = None;
const STREAMED: BeforeGameLaunchOptions = BeforeGameLaunchOptions { streamed: true };

async fn sleep(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

async fn error_of<T>(work: impl std::future::Future<Output = anyhow::Result<T>>) -> String {
    match work.await {
        Ok(_) => panic!("the call was not refused"),
        Err(err) => err.to_string(),
    }
}

/// Play: before-play copy, (the game writes saves), session ends, after-play copy.
async fn play(pc: &Pc, change: impl FnOnce()) {
    assert_eq!(pc.svc.before_play(&pc.game, NOT_STREAMED).await, None);
    let started_at = now_iso();
    pc.set_running(Some(started_at.clone()));
    change();
    pc.set_running(None);
    pc.end_session(&started_at, &now_iso());
    sleep(10).await;
    // Waits on the same lock as the copy the event started.
    pc.svc.after_play(pc.id()).await;
}

/// What the logger wrote while a test ran (the TS `log.info` mock): the lines of this thread.
struct LogLines(Arc<Mutex<Vec<String>>>);

struct MessageOf(String);

impl tracing::field::Visit for MessageOf {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl tracing::Subscriber for LogLines {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == tracing::Level::INFO {
            let mut message = MessageOf(String::new());
            event.record(&mut message);
            self.0.lock().push(message.0);
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

fn copy_dir_of(view: &PcSaveView) -> PathBuf {
    PathBuf::from(view.copy_dir.as_deref().expect("the copy's folder"))
}

async fn hash_of(dir: &Path) -> Option<String> {
    read_copy_meta(dir).await.map(|meta| meta.hash)
}

fn name_and_hash() -> Regex {
    Regex::new(r"^Hollow Knight \([0-9a-f]{10}\)$").expect("a regex")
}

// --- PC Saves between two PCs -------------------------------------------------------------------------------------

#[tokio::test]
async fn copies_after_play_copies_back_before_play_on_the_other_pc_and_backs_up_what_it_replaces() {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    let b = make_pc(&fx, "PC-B");
    write(&a.saves, "user1.dat", "A1");
    let va = a.set_folder(&a.saves).await.unwrap();
    assert_eq!(va.error, None);
    assert!(va.synced_at.is_some());
    assert_eq!(*a.holds.lock(), vec![1, -1]);

    // One folder, named by title and key hash, with a meta.json naming the game.
    let names = copies_of(&fx.emu);
    assert_eq!(names.len(), 1);
    assert!(name_and_hash().is_match(&names[0]), "{}", names[0]);
    let copy = fx.emu.join(PC_SAVES_FOLDER).join(&names[0]);
    let meta = read_copy_meta(&copy).await.expect("the copy's meta.json");
    assert_eq!(meta.machine, "PC-A");
    let extra = meta.extra.as_ref().expect("what the copy is of");
    assert_eq!(extra.get("kind").map(String::as_str), Some("pc-saves"));
    assert_eq!(
        extra.get("title").map(String::as_str),
        Some("Hollow Knight")
    );
    let key = extra.get("key").expect("the game's key");
    assert_eq!(names[0], copy_folder_name("Hollow Knight", key));

    // The other PC (another library id, the same key): the copy comes back without a question.
    let vb = b.set_folder(&b.saves).await.unwrap();
    assert_eq!(vb.confirm, None);
    assert_eq!(vb.conflict, None);
    assert_eq!(read(&b.saves, "user1.dat"), "A1");
    assert_eq!(vb.copy_machine.as_deref(), Some("PC-A"));

    // Played on B: copied after play; A gets it before its next play, backing its own saves up first.
    play(&b, || write(&b.saves, "user1.dat", "B2")).await;
    assert_eq!(
        read_copy_meta(&copy).await.map(|m| m.machine).as_deref(),
        Some("PC-B")
    );
    assert_eq!(a.svc.before_play(&a.game, NOT_STREAMED).await, None);
    assert_eq!(read(&a.saves, "user1.dat"), "B2");
    let backups = walk(&a.user_data.join("pc-save-backups"));
    assert!(backups.iter().any(|n| ends_with(n, "before restore.zip")));
    // Never inside the Emulation folder.
    assert!(!walk(&fx.emu).iter().any(|n| ends_with(n, ".zip")));
}

#[tokio::test]
async fn asks_which_saves_to_keep_when_both_changed_a_streamed_start_goes_on_with_the_question_open(
) {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    let b = make_pc(&fx, "PC-B");
    write(&a.saves, "s.dat", "A1");
    a.set_folder(&a.saves).await.unwrap();
    b.set_folder(&b.saves).await.unwrap();
    play(&a, || write(&a.saves, "s.dat", "A2")).await;
    // B changed its saves too without seeing A2 (played outside PlayOut).
    write(&b.saves, "s.dat", "B2");

    let refused = b
        .svc
        .before_play(&b.game, NOT_STREAMED)
        .await
        .expect("the start is refused");
    assert_eq!(refused.kind, LaunchErrorKind::SaveConflict);
    assert!(
        refused
            .message
            .contains("changed on this PC and in the Emulation folder"),
        "{}",
        refused.message
    );
    assert_eq!(read(&b.saves, "s.dat"), "B2");
    let view = b.view().await;
    assert_eq!(
        view.conflict.as_ref().map(|c| c.cloud_device.as_str()),
        Some("PC-A")
    );

    // A paired PC's stream: starts anyway; nothing overwritten, the question waits.
    assert_eq!(b.svc.before_play(&b.game, STREAMED).await, None);
    assert!(b.view().await.conflict.is_some());
    assert_eq!(read(&b.saves, "s.dat"), "B2");

    let kept = b
        .svc
        .resolve(b.id(), SaveConflictKeep::Local)
        .await
        .unwrap();
    assert_eq!(kept.conflict, None);
    assert_eq!(a.svc.before_play(&a.game, NOT_STREAMED).await, None);
    assert_eq!(read(&a.saves, "s.dat"), "B2");
    // A's own A2 was kept as a backup.
    assert!(!walk(&a.user_data.join("pc-save-backups")).is_empty());
}

#[tokio::test]
async fn first_time_both_pcs_have_saves_the_conflict_prompt_never_a_silent_overwrite() {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    let b = make_pc(&fx, "PC-B");
    write(&a.saves, "s.dat", "A");
    write(&b.saves, "s.dat", "B");
    a.set_folder(&a.saves).await.unwrap();
    let vb = b.set_folder(&b.saves).await.unwrap();
    assert!(vb.conflict.is_some());
    assert_eq!(read(&b.saves, "s.dat"), "B");
    let cloud = b
        .svc
        .resolve(b.id(), SaveConflictKeep::Cloud)
        .await
        .unwrap();
    assert_eq!(cloud.conflict, None);
    assert_eq!(read(&b.saves, "s.dat"), "A");
}

#[tokio::test]
async fn asks_before_using_a_copy_matched_only_by_title_and_makes_its_own_when_told_no() {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    write(&a.saves, "s.dat", "A1");
    a.set_folder(&a.saves).await.unwrap();
    // Another install of the same game: another folder and program name, so another key.
    let c = make_pc_with(
        &fx,
        "PC-C",
        PcOptions {
            exe: Some(
                fx.root
                    .join("PC-C")
                    .join("Stuff")
                    .join("HK GOTY")
                    .join("hk.exe"),
            ),
            title: Some("Hollow Knight"),
            ..PcOptions::default()
        },
    );
    let vc = c.set_folder(&c.saves).await.unwrap();
    assert_eq!(
        vc.confirm,
        Some(PcSaveViewConfirm {
            machine: "PC-A".to_string(),
            title: "Hollow Knight".to_string(),
        })
    );
    let refused = c
        .svc
        .before_play(&c.game, NOT_STREAMED)
        .await
        .expect("the start is refused");
    assert_eq!(refused.kind, LaunchErrorKind::SaveConflict);
    assert!(refused.message.contains("PC-A"), "{}", refused.message);
    assert_eq!(names_in(&c.saves), Vec::<String>::new());

    let used = c.svc.answer_copy(c.id(), true).await.unwrap();
    assert_eq!(used.confirm, None);
    assert_eq!(read(&c.saves, "s.dat"), "A1");

    let d = make_pc_with(
        &fx,
        "PC-D",
        PcOptions {
            exe: Some(
                fx.root
                    .join("PC-D")
                    .join("Other")
                    .join("Hollow Knight Copy")
                    .join("hkx.exe"),
            ),
            title: Some("Hollow Knight"),
            ..PcOptions::default()
        },
    );
    write(&d.saves, "mine.dat", "D");
    assert!(d.set_folder(&d.saves).await.unwrap().confirm.is_some());
    let own = d.svc.answer_copy(d.id(), false).await.unwrap();
    assert_eq!(own.confirm, None);
    let own_dir = own.copy_dir.as_deref().expect("the copy's folder");
    assert!(
        Regex::new(r"Hollow Knight \([0-9a-f]{10}\)$")
            .expect("a regex")
            .is_match(own_dir),
        "{own_dir}"
    );
    assert_eq!(copies_of(&fx.emu).len(), 2);
    assert_eq!(names_in(&d.saves), vec!["mine.dat".to_string()]);
}

#[tokio::test]
async fn a_key_match_by_folder_hash_never_asks_whatever_the_title_says_on_the_other_pc() {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    write(&a.saves, "s.dat", "A1");
    a.set_folder(&a.saves).await.unwrap();
    let b = make_pc_with(
        &fx,
        "PC-B",
        PcOptions {
            title: Some("Hollow Knight (renamed)"),
            ..PcOptions::default()
        },
    );
    let vb = b.set_folder(&b.saves).await.unwrap();
    assert_eq!(vb.confirm, None);
    let copy_dir = copy_dir_of(&vb);
    let meta: Value = serde_json::from_str(&read(&copy_dir, "meta.json")).expect("meta.json");
    let key = meta["extra"]["key"].as_str().expect("the game's key");
    assert!(ends_with(&copy_dir, &format!("({})", key_hash(key))));
    assert_eq!(read(&b.saves, "s.dat"), "A1");
}

// --- PC Saves: when copies happen ---------------------------------------------------------------------------------

#[tokio::test]
async fn the_emulation_folder_sync_carries_the_copy_its_work_in_progress_never() {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    write(&a.saves, "s.dat", "A1");
    let v = a.set_folder(&a.saves).await.unwrap();
    let copy_dir = copy_dir_of(&v);
    let name = copy_dir
        .file_name()
        .expect("the copy folder's name")
        .to_string_lossy()
        .into_owned();
    let scope = SyncScope {
        extra_excluded: Vec::new(),
    };
    let tree = list_tree(&fx.emu, &scope).await.expect("the folder's tree");
    let lower = name.to_lowercase();
    assert!(tree
        .files
        .contains_key(&format!("pc saves/{lower}/meta.json")));
    assert!(tree
        .files
        .contains_key(&format!("pc saves/{lower}/current/0/s.dat")));
    assert!(!is_excluded(
        &format!("{PC_SAVES_FOLDER}/{name}/current/0/s.dat"),
        &scope
    ));
    assert!(is_excluded(
        &format!("{PC_SAVES_FOLDER}/{name}/current.1a2b3c4d.playout-new/0/s.dat"),
        &scope
    ));
}

#[tokio::test]
async fn a_peerparty_session_not_started_with_play_is_not_copied() {
    let log = create_logger("pc-saves");
    let lines = Arc::new(Mutex::new(Vec::new()));
    // The test's runtime runs on this thread alone, so the service's lines come here.
    let _capture = tracing::subscriber::set_default(LogLines(lines.clone()));
    let fx = setup();
    let a = make_pc_with(
        &fx,
        "PC-A",
        PcOptions {
            log: Some(log),
            ..PcOptions::default()
        },
    );
    write(&a.saves, "s.dat", "A1");
    a.set_folder(&a.saves).await.unwrap();
    let dir = copy_dir_of(&a.view().await);
    let before = hash_of(&dir).await;
    assert!(before.is_some());
    write(&a.saves, "s.dat", "A2");
    a.end_session(&now_iso(), &now_iso());
    sleep(20).await;
    assert_eq!(hash_of(&dir).await, before);
    let lines = lines.lock().clone();
    assert!(
        lines.iter().any(|l| l.contains("not started with Play")),
        "{lines:?}"
    );
}

#[tokio::test]
async fn copies_even_with_the_emulation_folder_sync_off_and_nothing_with_the_switch_off() {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    a.enabled.store(false, Ordering::SeqCst);
    write(&a.saves, "s.dat", "A1");
    let v = a.set_folder(&a.saves).await.unwrap();
    assert!(!v.feature_on);
    assert_eq!(copies_of(&fx.emu), Vec::<String>::new());
    assert_eq!(a.svc.before_play(&a.game, NOT_STREAMED).await, None);
    a.enabled.store(true, Ordering::SeqCst);
    assert!(a.svc.sync_now(a.id()).await.unwrap().synced_at.is_some());
    assert_eq!(copies_of(&fx.emu).len(), 1);
}

#[tokio::test]
async fn copy_now_is_refused_while_the_game_runs() {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    a.set_folder(&a.saves).await.unwrap();
    a.set_running(Some(now_iso()));
    let why = error_of(a.svc.sync_now(a.id())).await;
    assert!(why.contains("running"), "{why}");
}

#[tokio::test]
async fn re_checks_the_size_before_every_copy_over_512_mb_nothing_is_copied() {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    write(&a.saves, "s.dat", "A1");
    let first = a.set_folder(&a.saves).await.unwrap();
    let copy_dir = copy_dir_of(&first);
    let before = hash_of(&copy_dir).await;
    assert!(before.is_some());
    sparse_file(&a.saves.join("huge.dat"), 513);
    let v = a.svc.sync_now(a.id()).await.unwrap();
    let error = v.error.unwrap_or_default();
    assert!(error.contains("513 MB"), "{error}");
    assert_eq!(hash_of(&copy_dir).await, before);
    assert!(!exists(
        &copy_dir.join("current").join("0").join("huge.dat")
    ));
}

#[tokio::test]
async fn a_changed_emulation_folder_forgets_the_last_copy_a_difference_is_a_conflict_a_moved_one_does_not(
) {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    let b = make_pc(&fx, "PC-B");
    let c = make_pc(&fx, "PC-C");
    write(&a.saves, "s.dat", "A1");
    a.set_folder(&a.saves).await.unwrap();
    // C has A1 too, last copied A1.
    c.set_folder(&c.saves).await.unwrap();
    b.set_folder(&b.saves).await.unwrap();
    play(&b, || write(&b.saves, "s.dat", "B2")).await;
    // The copy (B2, which moved on from A1) also stands in another folder.
    let emu2 = fx.root.join("Emulation2");
    copy_tree(&fx.emu, &emu2, false);

    // Moved with its copies: A's last copy still holds, so B2 simply comes back.
    a.svc
        .note_emulation_folder_moved(&fx.emu, &emu2)
        .await
        .unwrap();
    *a.emulation_dir.lock() = emu2.clone();
    assert_eq!(a.svc.before_play(&a.game, NOT_STREAMED).await, None);
    assert_eq!(read(&a.saves, "s.dat"), "B2");

    // Another folder chosen (not moved): the last copy is forgotten, so the differing copy is asked about.
    *c.emulation_dir.lock() = emu2.clone();
    let refused = c
        .svc
        .before_play(&c.game, NOT_STREAMED)
        .await
        .expect("the start is refused");
    assert_eq!(refused.kind, LaunchErrorKind::SaveConflict);
    assert_eq!(read(&c.saves, "s.dat"), "A1");
}

/// Not in the TS tests: a promise there runs to its end by itself, a Rust future only while something polls it.
#[tokio::test]
async fn a_copy_whose_caller_went_away_is_still_finished() {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    write(&a.saves, "s.dat", "A1");
    tokio::select! {
        biased;
        _ = a.set_folder(&a.saves) => panic!("the copy ended before its caller could go away"),
        () = std::future::ready(()) => {}
    }
    for _ in 0..500 {
        if a.view().await.synced_at.is_some() {
            break;
        }
        sleep(10).await;
    }
    let v = a.view().await;
    assert!(v.synced_at.is_some());
    assert_eq!(*a.holds.lock(), vec![1, -1]);
    assert_eq!(
        read(&copy_dir_of(&v).join("current").join("0"), "s.dat"),
        "A1"
    );
}

// --- PC Saves: folders refused ------------------------------------------------------------------------------------

#[tokio::test]
async fn refuses_another_games_folder_the_emulation_folder_playouts_folders_and_games_it_does_not_copy(
) {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    a.set_folder(&a.saves).await.unwrap();
    let pc_a = fx.root.join("PC-A");
    let other = manual_game(
        "manual:other",
        &pc_a.join("Games").join("Other").join("o.exe"),
        "Other",
    );
    a.add_game(&other);
    let refused = |path: PathBuf| {
        let svc = &a.svc;
        let id = other.id.clone();
        async move { error_of(svc.set_folder(&id, Some(text(&path)))).await }
    };
    assert!(refused(a.saves.clone()).await.contains("Hollow Knight"));
    assert!(refused(fx.emu.join("saves"))
        .await
        .contains("PlayOut’s own"));
    assert!(refused(a.user_data.join("x"))
        .await
        .contains("PlayOut’s own"));
    assert!(refused(pc_a.join("PlayOut").join("Emulators"))
        .await
        .contains("PlayOut’s own"));
    assert!(refused(pc_a.join("profile")).await.contains("too broad"));
    let steam = patched(&other, json!({ "id": "steam:1", "source": "steam" }));
    a.add_game(&steam);
    let why = error_of(a.svc.set_folder(&steam.id, Some(text(&a.saves)))).await;
    assert!(why.contains("PC games you added"), "{why}");
    assert_eq!(a.svc.view(&steam.id).await, None);
    let remote = patched(
        &other,
        json!({
            "id": "manual:remote",
            "remote": {
                "hostId": "h",
                "hostName": "Host",
                "hostGameId": "manual:other",
                "streamable": true,
                "downloadable": false
            }
        }),
    );
    a.add_game(&remote);
    assert_eq!(a.svc.view(&remote.id).await, None);
}

#[tokio::test]
async fn inspect_gives_the_size_and_large_above_100_mb() {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    sparse_file(&a.saves.join("big.dat"), 101);
    let check = a.svc.inspect(a.id(), text(&a.saves)).await.unwrap();
    assert_eq!(check.files, 1);
    assert!(check.large);
    assert_eq!(check.bytes, 101 * 1024 * 1024);
}

#[tokio::test]
async fn clear_keeps_both_the_saves_and_their_copy() {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    write(&a.saves, "s.dat", "A1");
    let v = a.set_folder(&a.saves).await.unwrap();
    let cleared = a.svc.set_folder(a.id(), None).await.unwrap();
    assert_eq!(cleared.folder, None);
    assert_eq!(read(&a.saves, "s.dat"), "A1");
    assert_eq!(
        read(&copy_dir_of(&v).join("current").join("0"), "s.dat"),
        "A1"
    );
}

// --- PC Saves: review fixes ---------------------------------------------------------------------------------------

/// The Emulation folder sync, roughly: every file of `from` that `to` lacks (work in progress left out).
fn carry_missing(from: &Path, to: &Path) {
    for p in walk(from) {
        let rel = p.strip_prefix(from).expect("a path below the folder");
        if rel.to_string_lossy().contains(".playout-") {
            continue;
        }
        if p.is_dir() {
            continue;
        }
        let t = to.join(rel);
        if exists(&t) {
            continue;
        }
        mkdirp(t.parent().expect("the file's folder"));
        std::fs::copy(&p, &t).expect("the file is copied");
    }
}

#[tokio::test]
async fn two_pcs_that_each_made_a_copy_folder_for_one_game_titles_differ_end_up_on_the_same_one_a_conflict(
) {
    let fx = setup();
    let emu_a = fx.root.join("EmuA");
    let emu_b = fx.root.join("EmuB");
    mkdirp(&emu_a);
    mkdirp(&emu_b);
    let a = make_pc_with(
        &fx,
        "PC-A",
        PcOptions {
            title: Some("Hollow Knight"),
            emulation_dir: Some(emu_a.clone()),
            ..PcOptions::default()
        },
    );
    let b = make_pc_with(
        &fx,
        "PC-B",
        PcOptions {
            title: Some("Hollow Knight: Voidheart Edition"),
            emulation_dir: Some(emu_b.clone()),
            ..PcOptions::default()
        },
    );
    write(&a.saves, "s.dat", "A1");
    write(&b.saves, "s.dat", "B1");
    a.set_folder(&a.saves).await.unwrap();
    b.set_folder(&b.saves).await.unwrap();
    carry_missing(&emu_a.join(PC_SAVES_FOLDER), &emu_b.join(PC_SAVES_FOLDER));
    carry_missing(&emu_b.join(PC_SAVES_FOLDER), &emu_a.join(PC_SAVES_FOLDER));
    play(&a, || write(&a.saves, "s.dat", "A2")).await;
    copy_tree(
        &emu_a.join(PC_SAVES_FOLDER),
        &emu_b.join(PC_SAVES_FOLDER),
        true,
    );
    let refused = b
        .svc
        .before_play(&b.game, NOT_STREAMED)
        .await
        .expect("the start is refused");
    assert_eq!(refused.kind, LaunchErrorKind::SaveConflict);
    let view = b.view().await;
    assert!(view.conflict.is_some());
    let a_copy = a.view().await.copy_dir.expect("the copy's folder");
    assert_eq!(
        view.copy_dir,
        Some(a_copy.replace(text(&emu_a), text(&emu_b)))
    );
    assert_eq!(read(&b.saves, "s.dat"), "B1");
}

#[tokio::test]
async fn a_save_folder_gone_with_its_game_folder_is_reported_never_made_again_and_restored_into() {
    let fx = setup();
    let foo = fx.root.join("PC-A").join("D").join("Games").join("Foo");
    let exe = foo.join("foo.exe");
    let saves = foo.join("saves");
    let mut a = make_pc_with(
        &fx,
        "PC-A",
        PcOptions {
            exe: Some(exe),
            title: Some("Foo"),
            save_dir: Some(saves.clone()),
            ..PcOptions::default()
        },
    );
    write(&saves, "s.dat", "A1");
    let first = a.set_folder(&saves).await.unwrap();
    let first_copy = copy_dir_of(&first);
    let moved = fx.root.join("PC-A").join("E").join("Foo");
    mkdirp(moved.parent().expect("the folder it moves to"));
    std::fs::rename(&foo, &moved).expect("the game folder is moved");
    a.game = patched(
        &a.game,
        json!({ "exePath": text(&moved.join("foo.exe")), "installDir": text(&moved) }),
    );
    a.add_game(&a.game);
    let moved_saves = moved.join("saves");
    play(&a, || write(&moved_saves, "s.dat", "A2")).await;
    let v = a.view().await;
    let error = v.error.unwrap_or_default();
    assert!(error.contains("Save folder not found"), "{error}");
    assert!(!exists(&saves));
    assert_eq!(read(&first_copy.join("current").join("0"), "s.dat"), "A1");
    // A save folder the game simply has not made again, in a folder still there, is made and restored into.
    std::fs::remove_dir_all(&moved_saves).expect("the save folder is removed");
    a.svc.set_folder(a.id(), None).await.unwrap();
    std::fs::create_dir(&moved_saves).expect("the save folder");
    a.set_folder(&moved_saves).await.unwrap();
    std::fs::remove_dir_all(&moved_saves).expect("the save folder is removed");
    // This PC copied the game's saves before: their being gone is asked about (Restore from the Emulation folder).
    assert_eq!(
        a.svc
            .before_play(&a.game, NOT_STREAMED)
            .await
            .map(|refused| refused.kind),
        Some(LaunchErrorKind::SaveConflict)
    );
    assert_eq!(a.view().await.conflict.and_then(|c| c.gone), Some(true));
    a.svc
        .resolve(a.id(), SaveConflictKeep::Cloud)
        .await
        .unwrap();
    assert_eq!(read(&moved_saves, "s.dat"), "A1");
}

#[tokio::test]
async fn refuses_a_save_folder_holding_a_junction_its_saves_would_never_be_copied() {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    let b = make_pc(&fx, "PC-B");
    write(&a.saves.join("profile1"), "save.dat", "A1");
    a.set_folder(&a.saves).await.unwrap();
    let elsewhere = fx.root.join("PC-B").join("OtherDrive").join("profile1");
    write(&elsewhere, "save.dat", "B-REAL");
    junction(&elsewhere, &b.saves.join("profile1"));
    let why = error_of(b.set_folder(&b.saves)).await;
    assert!(why.contains("link or junction (profile1)"), "{why}");
    assert_eq!(read(&elsewhere, "save.dat"), "B-REAL");
    assert_eq!(b.view().await.folder, None);
}

#[tokio::test]
async fn two_games_on_one_pc_never_share_a_copy_same_key_refused_a_same_titled_copy_of_this_pc_not_offered(
) {
    let fx = setup();
    let mut a = make_pc_with(
        &fx,
        "PC-A",
        PcOptions {
            title: Some("Doom"),
            ..PcOptions::default()
        },
    );
    write(&a.saves, "s.dat", "A1");
    let steam_keyed = |g: &Game| patched(g, json!({ "extra": { "steamAppId": "2280" } }));
    a.game = steam_keyed(&a.game);
    a.add_game(&a.game);
    let first = a.set_folder(&a.saves).await.unwrap();
    let pc_a = fx.root.join("PC-A");
    let mod_saves = pc_a
        .join("profile")
        .join("AppData")
        .join("Roaming")
        .join("DoomMod");
    write(&mod_saves, "m.dat", "MOD");
    let modded = steam_keyed(&manual_game(
        "manual:mod",
        &pc_a.join("Mods").join("Doom").join("doom.exe"),
        "Doom",
    ));
    a.add_game(&modded);
    let why = error_of(a.svc.set_folder(&modded.id, Some(text(&mod_saves)))).await;
    assert!(why.contains("same game"), "{why}");
    // Another key (no Steam id), same title: its own copy folder, no "Use the copy from PC-A?".
    let other = manual_game(
        "manual:other",
        &pc_a.join("Mods").join("Doom2").join("doom.exe"),
        "Doom",
    );
    a.add_game(&other);
    let v = a
        .svc
        .set_folder(&other.id, Some(text(&mod_saves)))
        .await
        .unwrap();
    assert_eq!(v.confirm, None);
    assert_ne!(v.copy_dir, first.copy_dir);
    assert_eq!(
        read(&copy_dir_of(&first).join("current").join("0"), "s.dat"),
        "A1"
    );
    assert_eq!(read(&a.saves, "s.dat"), "A1");
    assert_eq!(read(&mod_saves, "m.dat"), "MOD");
}

#[tokio::test]
async fn a_start_while_the_game_still_runs_copies_nothing_back_over_its_saves() {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    let b = make_pc(&fx, "PC-B");
    write(&a.saves, "s.dat", "A1");
    a.set_folder(&a.saves).await.unwrap();
    b.set_folder(&b.saves).await.unwrap();
    play(&b, || write(&b.saves, "s.dat", "B2")).await;
    a.set_running(Some(now_iso()));
    assert_eq!(a.svc.before_play(&a.game, STREAMED).await, None);
    assert_eq!(read(&a.saves, "s.dat"), "A1");
}

#[tokio::test]
async fn a_start_that_failed_after_its_before_play_copy_does_not_make_a_later_peerparty_session_copied(
) {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    write(&a.saves, "s.dat", "A1");
    let first = a.set_folder(&a.saves).await.unwrap();
    let copy_dir = copy_dir_of(&first);
    let before = hash_of(&copy_dir).await;
    assert!(before.is_some());
    // ...and then the launch failed: no session.
    assert_eq!(a.svc.before_play(&a.game, NOT_STREAMED).await, None);
    write(&a.saves, "s.dat", "A2");
    let later =
        (Utc::now() + chrono::Duration::minutes(10)).to_rfc3339_opts(SecondsFormat::Millis, true);
    a.end_session(&later, &later);
    sleep(30).await;
    assert_eq!(hash_of(&copy_dir).await, before);
}

#[tokio::test]
async fn no_folder_is_chosen_while_the_emulation_folder_moves_clear_still_works() {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    a.set_folder(&a.saves).await.unwrap();
    a.moving.store(true, Ordering::SeqCst);
    let why = error_of(a.set_folder(&a.saves)).await;
    assert!(why.to_lowercase().contains("mov"), "{why}");
    assert_eq!(a.svc.set_folder(a.id(), None).await.unwrap().folder, None);
}

#[tokio::test]
async fn re_checks_the_folder_before_every_copy_programs_or_a_junction_inside_since_then_stop_it() {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    write(&a.saves, "s.dat", "A1");
    let first = a.set_folder(&a.saves).await.unwrap();
    let copy_dir = copy_dir_of(&first);
    let before = hash_of(&copy_dir).await;
    assert!(before.is_some());
    write(&a.saves, "steam_api64.dll", "MZ");
    let error = a
        .svc
        .sync_now(a.id())
        .await
        .unwrap()
        .error
        .unwrap_or_default();
    assert!(error.contains("holds programs"), "{error}");
    std::fs::remove_file(a.saves.join("steam_api64.dll")).expect("the file is removed");
    let target = fx.root.join("PC-A").join("elsewhere");
    mkdirp(&target);
    junction(&target, &a.saves.join("slot"));
    let error = a
        .svc
        .sync_now(a.id())
        .await
        .unwrap()
        .error
        .unwrap_or_default();
    assert!(error.contains("link or junction (slot)"), "{error}");
    assert_eq!(hash_of(&copy_dir).await, before);
}

// --- PC Saves: saves gone from this PC (asked first) --------------------------------------------------------------

/// Every .zip under `dir`, recursively.
fn zips_under(dir: &Path) -> Vec<PathBuf> {
    walk(dir)
        .into_iter()
        .filter(|p| !p.is_dir() && ends_with(p, ".zip"))
        .collect()
}

/// PC-A copied its saves, then they were deleted from PC-A.
async fn deleted_after_sync(fx: &Fixture) -> (Pc, PathBuf) {
    let a = make_pc(fx, "PC-A");
    write(&a.saves, "s.dat", "A1");
    let v = a.set_folder(&a.saves).await.unwrap();
    assert!(v.synced_at.is_some());
    std::fs::remove_file(a.saves.join("s.dat")).expect("the save is removed");
    let copy_dir = copy_dir_of(&v);
    (a, copy_dir)
}

#[tokio::test]
async fn play_asks_restore_start_fresh_instead_of_copying_back_restore_puts_them_back() {
    let fx = setup();
    let (a, _copy_dir) = deleted_after_sync(&fx).await;
    let refused = a
        .svc
        .before_play(&a.game, NOT_STREAMED)
        .await
        .expect("the start is refused");
    assert_eq!(refused.kind, LaunchErrorKind::SaveConflict);
    assert!(
        refused.message.contains("are gone from this PC"),
        "{}",
        refused.message
    );
    let view = a.view().await;
    assert_eq!(view.conflict.and_then(|c| c.gone), Some(true));
    assert!(!exists(&a.saves.join("s.dat")));
    let after = a
        .svc
        .resolve(a.id(), SaveConflictKeep::Cloud)
        .await
        .unwrap();
    assert_eq!(after.conflict, None);
    assert_eq!(read(&a.saves, "s.dat"), "A1");
    assert_eq!(a.svc.before_play(&a.game, NOT_STREAMED).await, None);
}

#[tokio::test]
async fn start_fresh_the_game_starts_with_none_the_next_copy_after_play_replaces_the_old_one_backed_up_first(
) {
    let fx = setup();
    let (a, copy_dir) = deleted_after_sync(&fx).await;
    assert_eq!(
        a.svc
            .before_play(&a.game, NOT_STREAMED)
            .await
            .map(|refused| refused.kind),
        Some(LaunchErrorKind::SaveConflict)
    );
    let fresh = a
        .svc
        .resolve(a.id(), SaveConflictKeep::Fresh)
        .await
        .unwrap();
    assert_eq!(fresh.conflict, None);
    assert_eq!(fresh.error, None);
    let current = copy_dir.join("current").join("0");
    assert_eq!(read(&current, "s.dat"), "A1");
    play(&a, || write(&a.saves, "new.dat", "N1")).await;
    assert!(!exists(&a.saves.join("s.dat")));
    assert_eq!(read(&current, "new.dat"), "N1");
    assert!(!exists(&current.join("s.dat")));
    let backups = zips_under(&a.user_data.join("pc-save-backups"));
    assert_eq!(
        backups
            .iter()
            .filter(|z| z.to_string_lossy().contains("replaced copies"))
            .count(),
        1
    );
    assert_eq!(a.view().await.conflict, None);
}

#[tokio::test]
async fn a_paired_pcs_stream_starts_the_game_with_the_question_still_open_and_nothing_is_replaced()
{
    let fx = setup();
    let (a, copy_dir) = deleted_after_sync(&fx).await;
    assert_eq!(a.svc.before_play(&a.game, STREAMED).await, None);
    assert_eq!(a.view().await.conflict.and_then(|c| c.gone), Some(true));
    assert!(!exists(&a.saves.join("s.dat")));
    // The streamed session makes saves: still the player's pick (now between both), the copy untouched.
    a.set_running(Some(now_iso()));
    write(&a.saves, "new.dat", "N1");
    a.set_running(None);
    a.svc.after_play(a.id()).await;
    let view = a.view().await;
    let conflict = view.conflict.expect("the question is still open");
    assert_eq!(conflict.gone, None);
    let current = copy_dir.join("current").join("0");
    assert_eq!(read(&current, "s.dat"), "A1");
    assert!(!exists(&current.join("new.dat")));
}

#[tokio::test]
async fn a_pc_that_never_copied_the_game_takes_the_copy_without_asking() {
    let fx = setup();
    let a = make_pc(&fx, "PC-A");
    let b = make_pc(&fx, "PC-B");
    write(&a.saves, "s.dat", "A1");
    a.set_folder(&a.saves).await.unwrap();
    b.set_folder(&b.saves).await.unwrap();
    assert_eq!(b.view().await.conflict, None);
    assert_eq!(read(&b.saves, "s.dat"), "A1");
}
