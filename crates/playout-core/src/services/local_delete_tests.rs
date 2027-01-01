use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::i18n::core::Translate;
use playout_shared::types::{
    ClientInfo, Game, GameRomRemoved, LocalDeleteOptions, LocalDeletePlan, LocalDeletePlanKind,
    LocalDeletePlanOpens, LocalDeletePlanUpdatesDlc, SourceId, StoreSourceId,
};
use playout_shared::upgrades::upgrade_running_message;
use regex::Regex;
use serde_json::{json, Value};
use tempfile::TempDir;

use super::held_files::{HeldEntry, HeldFileIo, HeldIo, DEFAULT_HELD_IO, HELD_DIR};
use super::local_delete::{
    create_local_delete_service, folder_delete_refusal, image_trash_order, match_uninstall_entry,
    parse_uninstall_command, same_product, store_uninstall_refusal, DefaultLocalDeleteIo,
    FolderDeleteRefusalOptions, FoldersFn, HoldResult, LocalDeleteDeps, LocalDeleteImageCache,
    LocalDeleteIo, LocalDeleteLibrary, LocalDeleteService, LocalDeleteStat, UninstallCommand,
    STORE_RESCAN_DELAYS_MS,
};
use crate::i18n::t_main;
use crate::installs::install_uri::{
    gog_uninstall_args, is_allowed_uninstall_uri, uninstall_uri_for,
};
use crate::launcher::launcher::{SpawnError, SpawnOptions};
use crate::launcher::types::{ChildProcess, RunningGame};
use crate::logger::Logger;
use crate::recomp::service::{
    BeforeMove, HoldFolderOptions, HoldImageOptions, ImageActionResult, ImagePlan,
    ImagePlanOptions, RestoreCard, UnpackedFolderPlan,
};
use crate::system::uninstall::{ReadUninstallEntriesOptions, UninstallEntry};
use crate::util::fs::io_error_from_code;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// A library card with the given fields over a plain one.
fn game(partial: Value) -> Game {
    let id = partial["id"].as_str().unwrap().to_string();
    let mut full = json!({
        "externalId": id.split_once(':').map_or("", |(_, rest)| rest),
        "platformId": "pc",
        "title": id,
        "sortTitle": id,
        "installed": true,
        "launch": { "kind": "uri", "uri": "x" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    for (key, value) in partial.as_object().unwrap() {
        full[key] = value.clone();
    }
    serde_json::from_value(full).unwrap()
}

fn manual(id: &str, dir: impl AsRef<Path>, exe: impl AsRef<Path>) -> Game {
    game(json!({
        "id": id, "source": "manual", "installDir": text(dir), "exePath": text(exe)
    }))
}

fn steam(id: &str, app_id: i64) -> Game {
    game(json!({ "id": id, "source": "steam", "extra": { "steamAppId": app_id } }))
}

fn entry(install_location: &str, uninstall_string: &str) -> UninstallEntry {
    serde_json::from_value(json!({
        "keyName": "k",
        "hive": "HKLM",
        "view": "x64",
        "displayName": "",
        "installLocation": install_location,
        "uninstallString": uninstall_string,
        "publisher": "",
        "displayIcon": "",
        "displayVersion": ""
    }))
    .unwrap()
}

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn there(path: impl AsRef<Path>) -> bool {
    path.as_ref().exists()
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// `expect(text).toMatch(/pattern/)`.
#[track_caller]
fn assert_matches(text: &str, pattern: &str) {
    assert!(
        Regex::new(pattern).unwrap().is_match(text),
        "{text:?} does not match /{pattern}/"
    );
}

/// `expect(plan).toMatchObject({ kind, reason: /pattern/ })`.
#[track_caller]
fn assert_reason(plan: &LocalDeletePlan, kind: LocalDeletePlanKind, pattern: &str) {
    assert_eq!(plan.kind, kind, "{plan:?}");
    assert_matches(plan.reason.as_deref().unwrap_or_default(), pattern);
}

#[track_caller]
fn assert_image_refused(plan: ImagePlan, pattern: &str) {
    match plan {
        ImagePlan::Refusal { refusal } => assert_matches(&refusal, pattern),
        ImagePlan::Plan { .. } => panic!("not refused: {plan:?}"),
    }
}

#[track_caller]
fn assert_folder_refused(plan: UnpackedFolderPlan, pattern: &str) {
    match plan {
        UnpackedFolderPlan::Refusal { refusal } => assert_matches(&refusal, pattern),
        UnpackedFolderPlan::Plan { .. } => panic!("not refused: {plan:?}"),
    }
}

fn lower_sorted(paths: impl IntoIterator<Item = impl AsRef<Path>>) -> Vec<String> {
    let mut out: Vec<String> = paths.into_iter().map(|p| text(p).to_lowercase()).collect();
    out.sort();
    out
}

/// The file names of these paths, sorted.
fn names(paths: &[String]) -> Vec<String> {
    let mut out: Vec<String> = paths
        .iter()
        .map(|p| text(Path::new(p).file_name().unwrap()))
        .collect();
    out.sort();
    out
}

#[derive(Default)]
struct FakeLibrary {
    games: Mutex<IndexMap<String, Game>>,
    removed: Mutex<Vec<String>>,
    marked: Mutex<Vec<(String, String)>>,
    restored: Mutex<Vec<String>>,
}

impl FakeLibrary {
    fn set(&self, game: Game) {
        self.games.lock().insert(game.id.clone(), game);
    }
}

impl LocalDeleteLibrary for FakeLibrary {
    fn get_game(&self, id: &str) -> Option<Game> {
        self.games.lock().get(id).cloned()
    }
    fn games(&self) -> Vec<Game> {
        self.games.lock().values().cloned().collect()
    }
    fn remove_game(&self, id: &str) {
        self.removed.lock().push(id.to_string());
        self.games.lock().shift_remove(id);
    }
    fn mark_rom_removed(&self, id: &str, recomp_id: &str) {
        self.marked
            .lock()
            .push((id.to_string(), recomp_id.to_string()));
        let mut games = self.games.lock();
        let game = games.get_mut(id).unwrap();
        game.rom_removed = Some(GameRomRemoved {
            at: "now".to_string(),
            recomp_id: recomp_id.to_string(),
            rom_path: game.rom_path.take().unwrap(),
            ..Default::default()
        });
    }
    fn restore_rom_removed(&self, id: &str) {
        self.restored.lock().push(id.to_string());
        let mut games = self.games.lock();
        let game = games.get_mut(id).unwrap();
        game.rom_path = Some(game.rom_removed.take().unwrap().rom_path);
    }
}

#[derive(Default)]
struct FakeImageCache {
    removed: Mutex<Vec<String>>,
}

#[async_trait]
impl LocalDeleteImageCache for FakeImageCache {
    async fn remove(&self, game_id: &str) -> anyhow::Result<()> {
        self.removed.lock().push(game_id.to_string());
        Ok(())
    }
}

/// Given the number of the call (from 1) and the path: whether it fails.
type Failure = Box<dyn Fn(usize, &str) -> bool + Send + Sync>;
type StatFn = Box<dyn Fn(&str) -> Option<LocalDeleteStat> + Send + Sync>;
type EntriesFn = Box<dyn Fn() -> anyhow::Result<Vec<UninstallEntry>> + Send + Sync>;
type Timer = (Option<Box<dyn FnOnce() + Send>>, u64);

/// The real file system, except for what a test sets; a Recycle Bin that only records.
#[derive(Default)]
struct FakeIo {
    trash_fails: Option<Failure>,
    /// Overrides `rename`: no retries, a cross-device error when this says so.
    rename_fails: Option<Failure>,
    stat: Option<StatFn>,
    entries: Option<EntriesFn>,
    folder_size: Option<i64>,

    trashed: Mutex<Vec<String>>,
    /// What other fakes note here comes in order with `trash <name>`.
    order: Arc<Mutex<Vec<String>>>,
    renames: AtomicUsize,
    opened: Mutex<Vec<String>>,
    spawned: Mutex<Vec<(String, Vec<String>, SpawnOptions)>>,
    /// The options of every `uninstall_entries` call.
    entries_asked: Mutex<Vec<Option<bool>>>,
    timers: Mutex<Vec<Timer>>,
}

impl FakeIo {
    /// `stat` finds every path (a file).
    fn all_there() -> Self {
        FakeIo {
            stat: Some(Box::new(|_| Some(FILE))),
            ..Default::default()
        }
    }

    fn with_entries(self, entries: Vec<UninstallEntry>) -> Self {
        FakeIo {
            entries: Some(Box::new(move || Ok(entries.clone()))),
            ..self
        }
    }

    fn trash_failing(fails: impl Fn(usize, &str) -> bool + Send + Sync + 'static) -> Self {
        FakeIo {
            trash_fails: Some(Box::new(fails)),
            ..Default::default()
        }
    }

    fn trashed(&self) -> Vec<String> {
        self.trashed.lock().clone()
    }

    fn opened(&self) -> Vec<String> {
        self.opened.lock().clone()
    }

    fn spawned(&self) -> Vec<(String, Vec<String>)> {
        let spawned = self.spawned.lock();
        spawned
            .iter()
            .map(|(file, args, _)| (file.clone(), args.clone()))
            .collect()
    }

    fn delays(&self) -> Vec<u64> {
        self.timers.lock().iter().map(|(_, ms)| *ms).collect()
    }

    fn fire(&self, index: usize) {
        let f = self.timers.lock()[index].0.take().unwrap();
        f();
    }

    fn fire_all(&self) {
        for index in 0..self.delays().len() {
            self.fire(index);
        }
    }
}

const FILE: LocalDeleteStat = LocalDeleteStat {
    size: 1,
    dir: false,
};

#[async_trait]
impl HeldFileIo for FakeIo {
    async fn rename(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        let Some(fails) = &self.rename_fails else {
            return DEFAULT_HELD_IO.rename(from, to).await;
        };
        let n = self.renames.fetch_add(1, Ordering::SeqCst) + 1;
        if fails(n, &text(from)) {
            return Err(io_error_from_code("EXDEV").into());
        }
        tokio::fs::rename(from, to).await?;
        Ok(())
    }
    async fn mkdir(&self, dir: &Path) -> anyhow::Result<()> {
        DEFAULT_HELD_IO.mkdir(dir).await
    }
    async fn rmdir(&self, dir: &Path) -> anyhow::Result<()> {
        DEFAULT_HELD_IO.rmdir(dir).await
    }
    async fn exists(&self, path: &Path) -> bool {
        DEFAULT_HELD_IO.exists(path).await
    }
}

#[async_trait]
impl HeldIo for FakeIo {
    async fn trash(&self, path: &Path) -> anyhow::Result<()> {
        let n = {
            let mut trashed = self.trashed.lock();
            trashed.push(text(path));
            trashed.len()
        };
        let name = text(path.file_name().unwrap_or_default());
        self.order.lock().push(format!("trash {name}"));
        if self.trash_fails.as_ref().is_some_and(|f| f(n, &text(path))) {
            anyhow::bail!("no recycle bin");
        }
        Ok(())
    }
}

#[async_trait]
impl LocalDeleteIo for FakeIo {
    async fn open_external(&self, uri: &str) -> anyhow::Result<()> {
        self.opened.lock().push(uri.to_string());
        Ok(())
    }
    fn spawn(
        &self,
        file: &str,
        args: &[String],
        options: &SpawnOptions,
    ) -> Result<ChildProcess, SpawnError> {
        self.spawned
            .lock()
            .push((file.to_string(), args.to_vec(), options.clone()));
        Ok(ChildProcess::new(Some(1)))
    }
    async fn run_elevated(&self, _file: &str, _args: &[String]) -> anyhow::Result<Option<i32>> {
        Ok(Some(0))
    }
    async fn uninstall_entries(
        &self,
        options: ReadUninstallEntriesOptions,
    ) -> anyhow::Result<Vec<UninstallEntry>> {
        self.entries_asked.lock().push(options.complete);
        self.entries.as_ref().map_or(Ok(Vec::new()), |f| f())
    }
    async fn folder_size(&self, dir: &Path) -> Option<i64> {
        match self.folder_size {
            Some(size) => Some(size),
            None => DefaultLocalDeleteIo.folder_size(dir).await,
        }
    }
    async fn stat(&self, path: &Path) -> Option<LocalDeleteStat> {
        match &self.stat {
            Some(stat) => stat(&text(path)),
            None => DefaultLocalDeleteIo.stat(path).await,
        }
    }
    fn set_timeout(&self, f: Box<dyn FnOnce() + Send>, ms: u64) {
        self.timers.lock().push((Some(f), ms));
    }
}

fn folders(list: Vec<PathBuf>) -> FoldersFn {
    Arc::new(move || list.clone())
}

/// `beforeMove: async () => {}`.
fn no_note() -> BeforeMove {
    Arc::new(|_| async { Ok(()) }.boxed())
}

fn hold_options() -> HoldImageOptions {
    HoldImageOptions {
        recomp_running: false,
        before_move: no_note(),
    }
}

fn hold_folder_options() -> HoldFolderOptions {
    HoldFolderOptions {
        before_move: no_note(),
    }
}

fn converting() -> Option<Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>> {
    Some(Arc::new(|| async { true }.boxed()))
}

#[track_caller]
fn held_entries(held: HoldResult) -> Vec<HeldEntry> {
    match held {
        HoldResult::Ok { entries, .. } => entries,
        HoldResult::Failed { .. } => panic!("not held: {held:?}"),
    }
}

/// A temp folder with a ROM folder in it, and the library, cached art and rescans every service here shares.
struct Fixture {
    tmp: TempDir,
    root: PathBuf,
    library: Arc<FakeLibrary>,
    image_cache: Arc<FakeImageCache>,
    rescans: Arc<Mutex<Vec<SourceId>>>,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("playout-del-")
            .tempdir()
            .unwrap();
        let root = tmp.path().join("roms");
        std::fs::create_dir_all(root.join("psx")).unwrap();
        Fixture {
            tmp,
            root,
            library: Arc::default(),
            image_cache: Arc::default(),
            rescans: Arc::default(),
        }
    }

    /// A folder beside the ROM folder (`join(root, '..', name)`).
    fn beside(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn write(&self, rel: &str, content: &str) -> PathBuf {
        write_file(
            rel.split('/')
                .fold(self.root.clone(), |p, part| p.join(part)),
            content,
        )
    }

    fn rom(&self, id: &str, rel: &str, extra: Value) -> Game {
        let rom_path = rel
            .split('/')
            .fold(self.root.clone(), |p, part| p.join(part));
        let platform = rel.split('/').next().unwrap();
        let mut rom = json!({
            "id": id, "source": "rom", "platformId": platform, "externalId": rel, "romPath": text(rom_path)
        });
        if !extra.is_null() {
            rom["extra"] = extra;
        }
        game(rom)
    }

    /// Adds the ROM game to the library.
    fn add_rom(&self, id: &str, rel: &str) {
        self.library.set(self.rom(id, rel, Value::Null));
    }

    fn service_with(
        &self,
        io: FakeIo,
        change: impl FnOnce(&mut LocalDeleteDeps),
    ) -> (LocalDeleteService, Arc<FakeIo>) {
        let io = Arc::new(io);
        let root = self.root.clone();
        let rescans = self.rescans.clone();
        let mut deps = LocalDeleteDeps {
            library: self.library.clone(),
            image_cache: self.image_cache.clone(),
            roms_root: Arc::new(move || Some(root.clone())),
            app_folders: folders(vec![]),
            keep_folders: folders(vec![self.beside("saves")]),
            protected_folders: Some(folders(vec![])),
            running: Arc::new(|| None),
            busy_ids: Arc::new(Vec::new),
            convert_running: None,
            upgrade_running: None,
            files_being_sent: None,
            store_name: Arc::new(|store| {
                match store {
                    StoreSourceId::Steam => "Steam",
                    StoreSourceId::Ea => "EA app",
                    StoreSourceId::Battlenet => "Battle.net",
                    StoreSourceId::Gog => "GOG Galaxy",
                    other => other.as_str(),
                }
                .to_string()
            }),
            client: Arc::new(|_| {
                async {
                    ClientInfo {
                        installed: true,
                        path: Some("C:\\GOG\\GalaxyClient.exe".to_string()),
                        ..Default::default()
                    }
                }
                .boxed()
            }),
            rescan: Arc::new(move |source| {
                rescans.lock().push(source);
                async { Ok(()) }.boxed()
            }),
            forget_rom_set: None,
            emulation_dir: None,
            stop_updates_fetch: None,
            log: Logger::silent(),
            io: Some(io.clone()),
        };
        change(&mut deps);
        (create_local_delete_service(deps), io)
    }

    fn service(&self) -> LocalDeleteService {
        self.service_with(FakeIo::default(), |_| {}).0
    }

    async fn plan(&self, id: &str) -> LocalDeletePlan {
        self.service().plan(id).await
    }

    fn removed(&self) -> Vec<String> {
        self.library.removed.lock().clone()
    }

    fn marked(&self) -> Vec<(String, String)> {
        self.library.marked.lock().clone()
    }
}

fn write_file(path: PathBuf, content: &str) -> PathBuf {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    path
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(10)).await;
}

/// `vi.waitFor`.
async fn wait_for(condition: impl Fn() -> bool) {
    for _ in 0..200 {
        if condition() {
            return;
        }
        settle().await;
    }
    panic!("timed out");
}

// ---------------------------------------------------------------------------
// store uninstall specs
// ---------------------------------------------------------------------------

#[test]
fn builds_each_store_uninstall_uri_from_the_provider_ids() {
    let uri = |source: StoreSourceId, external_id: &str, extra: Value| {
        let g = game(json!({
            "id": "x:x", "source": source.as_str(), "externalId": external_id, "extra": extra
        }));
        uninstall_uri_for(source, &g)
    };
    let some = |uri: &str| Some(uri.to_string());
    assert_eq!(
        uri(StoreSourceId::Steam, "620", json!({ "steamAppId": 620 })),
        some("steam://uninstall/620")
    );
    assert_eq!(
        uri(
            StoreSourceId::Epic,
            "x",
            json!({ "epicAppName": "Alan Wake" })
        ),
        some("com.epicgames.launcher://apps/Alan%20Wake?action=uninstall")
    );
    assert_eq!(
        uri(StoreSourceId::Ubisoft, "4", json!({ "ubisoftId": "4" })),
        some("uplay://uninstall/4")
    );
    assert_eq!(
        uri(StoreSourceId::Xbox, "Microsoft.Conker", Value::Null),
        some("ms-settings:appsfeatures")
    );
    for source in [
        StoreSourceId::Gog,
        StoreSourceId::Ea,
        StoreSourceId::Battlenet,
    ] {
        assert_eq!(uri(source, "1", Value::Null), None);
    }
    assert_eq!(uri(StoreSourceId::Steam, "62a0", Value::Null), None);
    let gog = |external_id: &str| {
        gog_uninstall_args(&game(json!({
            "id": "gog:x", "source": "gog", "externalId": external_id
        })))
    };
    assert_eq!(
        gog("1207658924"),
        Some(strings(&["/command=uninstall", "/gameId=1207658924"]))
    );
    assert_eq!(gog("12; calc"), None);
}

#[test]
fn allow_lists_the_uninstall_uris() {
    assert!(is_allowed_uninstall_uri("steam://uninstall/620"));
    assert!(is_allowed_uninstall_uri("ms-settings:appsfeatures"));
    for refused in [
        "ms-settings:privacy-webcam",
        "file:///C:/Windows/System32/cmd.exe",
        "javascript:alert(1)",
        "C:\\x.exe",
    ] {
        assert!(!is_allowed_uninstall_uri(refused), "{refused}");
    }
}

// ---------------------------------------------------------------------------
// parse_uninstall_command
// ---------------------------------------------------------------------------

fn command(file: &str, args: &[&str]) -> Option<UninstallCommand> {
    Some(UninstallCommand {
        file: file.to_string(),
        args: strings(args),
    })
}

#[test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
fn splits_quoted_and_unquoted_programs_from_their_arguments() {
    assert_eq!(
        parse_uninstall_command("\"C:\\Games\\Foo\\unins000.exe\" /SILENT", None),
        command("C:\\Games\\Foo\\unins000.exe", &["/SILENT"])
    );
    assert_eq!(
        parse_uninstall_command(
            "C:\\ProgramData\\Battle.net\\Agent\\Blizzard Uninstaller.exe --lang=enUS --uid=d3 --displayname=\"Diablo III\"",
            None
        ),
        command(
            "C:\\ProgramData\\Battle.net\\Agent\\Blizzard Uninstaller.exe",
            &["--lang=enUS", "--uid=d3", "--displayname=Diablo III"]
        )
    );
}

#[test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
fn runs_msi_entries_as_an_uninstall_of_their_product_code() {
    assert_eq!(
        parse_uninstall_command(
            "MsiExec.exe /I{12345678-1234-1234-1234-123456789ABC}",
            Some("C:\\Windows")
        ),
        command(
            "C:\\Windows\\System32\\msiexec.exe",
            &["/X{12345678-1234-1234-1234-123456789ABC}"]
        )
    );
    assert_eq!(parse_uninstall_command("MsiExec.exe /qn", None), None);
}

#[test]
fn refuses_shells_script_hosts_relative_programs_and_junk() {
    for refused in [
        "C:\\Windows\\System32\\cmd.exe /c del C:\\",
        "\"C:\\Windows\\System32\\rundll32.exe\" x.dll,Uninstall",
        "powershell.exe -c x",
        "uninstall.exe /S",
        "\"C:\\x\\uninstall.bat\"",
        "",
    ] {
        assert_eq!(parse_uninstall_command(refused, None), None, "{refused}");
    }
}

// ---------------------------------------------------------------------------
// match_uninstall_entry
// ---------------------------------------------------------------------------

fn match_entries() -> Vec<UninstallEntry> {
    vec![
        entry("C:\\Games\\Foo\\", "\"C:\\Games\\Foo\\unins000.exe\""),
        entry(
            "D:\\BNet\\Diablo III",
            "\"C:\\ProgramData\\Battle.net\\Agent\\Blizzard Uninstaller.exe\" --uid=diablo3_enus",
        ),
        entry("C:\\Games\\Bad", "cmd.exe /c rd /s /q C:\\"),
    ]
}

/// The index of the entry that matches a game with these fields.
fn matched(entries: &[UninstallEntry], mut fields: Value) -> Option<usize> {
    fields["id"] = json!("manual:x");
    fields["source"] = json!("manual");
    let found = match_uninstall_entry(entries, &game(fields))?;
    entries.iter().position(|e| std::ptr::eq(e, found))
}

#[test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
fn matches_on_the_install_folder_then_on_the_battle_net_uid() {
    let entries = match_entries();
    assert_eq!(
        matched(&entries, json!({ "installDir": "c:\\games\\foo" })),
        Some(0)
    );
    assert_eq!(
        matched(&entries, json!({ "exePath": "C:\\Games\\Foo\\foo.exe" })),
        Some(0)
    );
    assert_eq!(
        matched(
            &entries,
            json!({ "installDir": "E:\\moved", "extra": { "uid": "diablo3_enus" } })
        ),
        Some(1)
    );
    assert_eq!(
        matched(
            &entries,
            json!({ "installDir": "E:\\other", "extra": { "uid": "diablo3" } })
        ),
        None
    );
}

#[test]
fn never_matches_an_entry_whose_command_cannot_run_safely() {
    assert_eq!(
        matched(&match_entries(), json!({ "installDir": "C:\\Games\\Bad" })),
        None
    );
}

// ---------------------------------------------------------------------------
// store_uninstall_refusal
// ---------------------------------------------------------------------------

fn store_refusal(install_location: &str, program: &str) -> Option<String> {
    store_uninstall_refusal(&entry(install_location, ""), program)
}

#[test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
fn refuses_store_clients_programs_and_entries_in_a_stores_library() {
    for exe in [
        "C:\\Program Files (x86)\\Steam\\steam.exe",
        "C:\\X\\EpicGamesLauncher.exe",
        "C:\\X\\GalaxyClient.exe",
        "C:\\X\\EADesktop.exe",
        "C:\\X\\upc.exe",
        "C:\\X\\Battle.net.exe",
    ] {
        assert_matches(
            &store_refusal("D:\\Games\\A", exe).unwrap(),
            "store's program",
        );
    }
    assert_matches(
        &store_refusal(
            "D:\\Lib\\steamapps\\common\\A",
            "D:\\Lib\\steamapps\\common\\A\\unins000.exe",
        )
        .unwrap(),
        "steamapps",
    );
    assert_matches(
        &store_refusal("\"C:\\XboxGames\\Halo\"", "D:\\Games\\Halo\\unins000.exe").unwrap(),
        "XboxGames",
    );
    assert_eq!(
        store_refusal("D:\\Games\\A", "D:\\Games\\A\\unins000.exe"),
        None
    );
    assert_eq!(store_refusal("", "D:\\Games\\A\\unins000.exe"), None);
}

#[test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
fn allows_standalone_games_own_uninstallers_in_gog_games_ea_games_and_ubisoft_folders() {
    for dir in [
        "C:\\GOG Games\\The Witcher 3",
        "C:\\Program Files (x86)\\EA Games\\Crysis",
        "C:\\Program Files (x86)\\Ubisoft\\Rayman Origins",
    ] {
        assert_eq!(store_refusal(dir, &format!("{dir}\\unins000.exe")), None);
    }
    let ubi = "C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game Launcher\\games\\AC";
    assert_matches(
        &store_refusal(ubi, &format!("{ubi}\\unins000.exe")).unwrap(),
        "Ubisoft Game Launcher",
    );
}

// ---------------------------------------------------------------------------
// folder_delete_refusal
// ---------------------------------------------------------------------------

fn folder_refusal(dir: &str, exe: Option<&str>) -> Option<String> {
    let guards = FolderDeleteRefusalOptions {
        protected_folders: vec![
            "C:\\Users\\me".into(),
            "C:\\Users\\me\\Desktop".into(),
            "C:\\Program Files (x86)".into(),
        ],
        app_folders: vec!["C:\\Apps\\PlayOut".into(), "D:\\Emulation".into()],
        windows_dir: Some("C:\\Windows".into()),
    };
    folder_delete_refusal(dir, exe, &guards)
}

#[track_caller]
fn assert_folder(dir: &str, exe: &str, pattern: &str) {
    assert_matches(&folder_refusal(dir, Some(exe)).unwrap(), pattern);
}

#[test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
fn allows_a_game_folder_that_holds_the_game_and_nothing_else_of_note() {
    assert_eq!(
        folder_refusal("D:\\Games\\Foo", Some("D:\\Games\\Foo\\bin\\foo.exe")),
        None
    );
    assert_eq!(
        folder_refusal(
            "C:\\Program Files (x86)\\Foo",
            Some("C:\\Program Files (x86)\\Foo\\foo.exe")
        ),
        None
    );
}

#[test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
fn refuses_drive_roots_known_folders_their_parents_and_windows() {
    assert_folder("D:\\", "D:\\foo.exe", "top of a drive");
    assert_folder(
        "C:\\Users\\me\\Desktop",
        "C:\\Users\\me\\Desktop\\a.exe",
        "system or user folder",
    );
    assert_folder("C:\\Users", "C:\\Users\\a.exe", "system or user");
    assert_folder("C:\\Windows\\Foo", "C:\\Windows\\Foo\\a.exe", "Windows");
}

#[test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
fn refuses_folders_that_hold_playout_or_the_emulation_folder_or_sit_in_them() {
    assert_folder("C:\\Apps", "C:\\Apps\\x.exe", "PlayOut");
    assert_folder(
        "D:\\Emulation\\tools\\x",
        "D:\\Emulation\\tools\\x\\x.exe",
        "PlayOut",
    );
}

#[test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
fn refuses_when_the_exe_is_not_inside_the_folder() {
    assert_folder("D:\\Games\\Foo", "D:\\Games\\Bar\\bar.exe", "not inside");
    assert_matches(
        &folder_refusal("D:\\Games\\Foo", None).unwrap(),
        "not inside",
    );
}

#[test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
fn refuses_a_folder_right_below_the_top_of_a_drive_a_games_library() {
    assert_folder(
        "D:\\Games",
        "D:\\Games\\Foo\\foo.exe",
        "right below the top of its drive",
    );
}

#[test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
fn refuses_a_stores_library_folder_and_a_game_inside_steamapps_or_xboxgames() {
    assert_folder(
        "D:\\Stuff\\SteamLibrary",
        "D:\\Stuff\\SteamLibrary\\x.exe",
        "store's game library or a store's own folder",
    );
    assert_folder(
        "D:\\SteamLibrary\\steamapps\\common\\Foo",
        "D:\\SteamLibrary\\steamapps\\common\\Foo\\foo.exe",
        "uninstall it from that store",
    );
    assert_folder(
        "E:\\XboxGames\\Halo",
        "E:\\XboxGames\\Halo\\Content\\h.exe",
        "XboxGames",
    );
}

// ---------------------------------------------------------------------------
// same_product
// ---------------------------------------------------------------------------

#[test]
fn pairs_the_programs_of_one_game_and_tells_different_games_apart() {
    assert!(same_product("Hades.exe", "Hades-Win64-Shipping.exe"));
    assert!(same_product("Game_x64.exe", "Game.exe"));
    assert!(!same_product("Hades.exe", "Celeste.exe"));
}

// ---------------------------------------------------------------------------
// create_local_delete_service
// ---------------------------------------------------------------------------

const CUE: &str = "FILE \"Game.bin\" BINARY\n";

#[tokio::test]
async fn bins_a_roms_whole_file_set_then_forgets_the_game() {
    let f = Fixture::new();
    let cue = f.write("psx/Game.cue", CUE);
    let bin = f.write("psx/Game.bin", "0123456789");
    f.add_rom("rom:a", "psx/Game.cue");
    let (service, io) = f.service_with(FakeIo::default(), |_| {});
    let plan = service.plan("rom:a").await;
    assert_eq!(plan.kind, LocalDeletePlanKind::Files);
    assert_eq!(lower_sorted(&plan.paths), lower_sorted([&cue, &bin]));
    assert_eq!(plan.total_bytes, Some(10 + CUE.len() as i64));
    let result = service.run("rom:a", None).await;
    assert!(result.ok);
    assert_eq!(result.removed, Some(true));
    assert_eq!(io.trashed().len(), 2);
    assert_eq!(*f.image_cache.removed.lock(), strings(&["rom:a"]));
    assert_eq!(f.removed(), strings(&["rom:a"]));
}

#[tokio::test]
async fn keeps_files_another_game_of_the_library_also_uses() {
    let f = Fixture::new();
    f.write("psx/Multi.m3u", "D1.cue\nD2.cue\n");
    f.write("psx/D1.cue", "FILE \"D1.bin\" BINARY\n");
    f.write("psx/D1.bin", "x");
    f.write("psx/D2.cue", "FILE \"D2.bin\" BINARY\n");
    f.write("psx/D2.bin", "y");
    f.add_rom("rom:m", "psx/Multi.m3u");
    f.add_rom("rom:d1", "psx/D1.cue");
    let plan = f.plan("rom:m").await;
    assert_eq!(plan.kind, LocalDeletePlanKind::Files);
    assert_eq!(names(&plan.paths), ["D2.bin", "D2.cue", "Multi.m3u"]);
    assert_eq!(names(&plan.kept.unwrap()), ["D1.bin", "D1.cue"]);
    // The disc on its own: every file is the playlist's too.
    assert_eq!(f.plan("rom:d1").await.kind, LocalDeletePlanKind::RemoveOnly);
}

#[tokio::test]
async fn bins_a_ps4_dump_folder_whole_but_never_a_system_folder_of_the_rom_folder() {
    let f = Fixture::new();
    let system = f.root.join("ps4");
    let dump = system.join("Dump");
    f.write("ps4/Dump/eboot.bin", "e");
    f.library.set(f.rom(
        "rom:p",
        "ps4/Dump/eboot.bin",
        json!({ "gameFolder": text(&dump) }),
    ));
    let plan = f.plan("rom:p").await;
    assert_eq!(plan.kind, LocalDeletePlanKind::Files);
    assert_eq!(plan.paths, [text(&dump)]);
    f.library.set(f.rom(
        "rom:q",
        "ps4/eboot.bin",
        json!({ "gameFolder": text(&system) }),
    ));
    f.write("ps4/eboot.bin", "e");
    assert_eq!(f.plan("rom:q").await.kind, LocalDeletePlanKind::RemoveOnly);
}

#[tokio::test]
async fn refuses_a_rom_outside_the_rom_folder() {
    let f = Fixture::new();
    let outside = write_file(f.beside("elsewhere.iso"), "x");
    f.library.set(game(json!({
        "id": "rom:o", "source": "rom", "externalId": "x", "romPath": text(outside)
    })));
    let (service, io) = f.service_with(FakeIo::default(), |_| {});
    assert_eq!(
        service.plan("rom:o").await.kind,
        LocalDeletePlanKind::RemoveOnly
    );
    assert!(io.trashed().is_empty());
}

// --- a recompilation's original disc image ---

const NOT_RUNNING: ImagePlanOptions = ImagePlanOptions {
    recomp_running: false,
};

fn solo(f: &Fixture) -> PathBuf {
    let iso = f.write("psx/Solo.iso", "x");
    f.add_rom("rom:s", "psx/Solo.iso");
    iso
}

#[tokio::test]
async fn bins_the_whole_file_set_through_the_injected_trash_and_keeps_the_card() {
    let f = Fixture::new();
    let cue = f.write("psx/Game.cue", CUE);
    let bin = f.write("psx/Game.bin", "0123456789");
    f.add_rom("rom:a", "psx/Game.cue");
    let forgotten: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = forgotten.clone();
    let (service, io) = f.service_with(FakeIo::default(), |d| {
        d.forget_rom_set = Some(Arc::new(move |id: &str| log.lock().push(id.to_string())));
    });
    match service.image_plan("rom:a", NOT_RUNNING).await.unwrap() {
        ImagePlan::Plan { paths, .. } => {
            assert_eq!(lower_sorted(&paths), lower_sorted([&cue, &bin]))
        }
        ImagePlan::Refusal { refusal } => panic!("{refusal}"),
    }
    assert_eq!(
        service
            .trash_image("rom:a", "github:a/b", NOT_RUNNING)
            .await
            .unwrap(),
        ImageActionResult {
            ok: true,
            message: "Moved Game.cue to the Recycle Bin".to_string()
        }
    );
    assert_eq!(io.trashed().len(), 2);
    assert_eq!(
        f.marked(),
        [("rom:a".to_string(), "github:a/b".to_string())]
    );
    assert!(f.removed().is_empty());
    assert!(forgotten.lock().contains(&"rom:a".to_string()));
    let kept = f.library.get_game("rom:a").unwrap();
    assert_eq!(kept.rom_removed.unwrap().recomp_id, "github:a/b");
    // The kept card: Delete from this PC only offers to remove it, and there is no image left to offer.
    assert_reason(
        &service.plan("rom:a").await,
        LocalDeletePlanKind::RemoveOnly,
        "already in the Recycle Bin",
    );
    assert_image_refused(
        service.image_plan("rom:a", NOT_RUNNING).await.unwrap(),
        "no disc image",
    );
}

#[tokio::test]
async fn never_moves_an_image_in_use_a_conversion_a_download_by_a_paired_pc_an_emulator() {
    let f = Fixture::new();
    let iso = solo(&f);
    let (service, converting_io) =
        f.service_with(FakeIo::default(), |d| d.convert_running = converting());
    let refused = service
        .trash_image("rom:s", "r", NOT_RUNNING)
        .await
        .unwrap();
    assert!(!refused.ok);
    assert_matches(&refused.message, "conversion");
    let sent = iso.clone();
    let (sending, sending_io) = f.service_with(FakeIo::default(), |d| {
        d.files_being_sent = Some(folders(vec![sent]));
    });
    assert_image_refused(
        sending.image_plan("rom:s", NOT_RUNNING).await.unwrap(),
        "downloading",
    );
    let (running, running_io) =
        f.service_with(FakeIo::default(), |d| d.running = running_game("rom:s"));
    assert_image_refused(
        running.image_plan("rom:s", NOT_RUNNING).await.unwrap(),
        "running",
    );
    // The game running is its recompilation (which does not read the image): it may go.
    let recomp = ImagePlanOptions {
        recomp_running: true,
    };
    match running.image_plan("rom:s", recomp).await.unwrap() {
        ImagePlan::Plan { paths, .. } => assert_eq!(paths, [text(&iso)]),
        ImagePlan::Refusal { refusal } => panic!("{refusal}"),
    }
    for io in [converting_io, sending_io, running_io] {
        assert!(io.trashed().is_empty());
    }
    assert!(f.marked().is_empty());
}

fn running_game(id: &str) -> Arc<dyn Fn() -> Option<RunningGame> + Send + Sync> {
    let running = RunningGame {
        game_id: id.to_string(),
        ..Default::default()
    };
    Arc::new(move || Some(running.clone()))
}

#[tokio::test]
async fn changes_nothing_when_the_recycle_bin_refuses_the_first_file() {
    let f = Fixture::new();
    solo(&f);
    let (service, _) = f.service_with(FakeIo::trash_failing(|n, _| n == 1), |_| {});
    let result = service
        .trash_image("rom:s", "r", NOT_RUNNING)
        .await
        .unwrap();
    assert!(!result.ok);
    assert_matches(&result.message, "Nothing was deleted");
    assert!(f.marked().is_empty());
    assert!(f.library.get_game("rom:s").unwrap().rom_path.is_some());
}

#[tokio::test]
async fn moves_the_tracks_first_and_the_sheet_last_a_set_moved_only_in_part_keeps_its_sheet_and_its_rom_card(
) {
    let f = Fixture::new();
    let cue = f.write(
        "psx/Multi.cue",
        "FILE \"Multi (Track 1).bin\" BINARY\nFILE \"Multi (Track 2).bin\" BINARY\n",
    );
    let t1 = f.write("psx/Multi (Track 1).bin", "1");
    let t2 = f.write("psx/Multi (Track 2).bin", "2");
    f.add_rom("rom:m", "psx/Multi.cue");
    let order = image_trash_order(&[text(&cue), text(t2), text(t1)], &text(&cue));
    assert_eq!(order.last(), Some(&text(&cue)));
    assert_eq!(
        image_trash_order(
            &strings(&["D:\\g.m3u", "D:\\d1.cue", "D:\\d1.bin"]),
            "D:\\g.m3u"
        ),
        ["D:\\d1.bin", "D:\\d1.cue", "D:\\g.m3u"]
    );
    // The second track is locked: the first went, the sheet stays and still lists what is left.
    let (service, io) = f.service_with(FakeIo::trash_failing(|n, _| n == 2), |_| {});
    let result = service
        .trash_image("rom:m", "r", NOT_RUNNING)
        .await
        .unwrap();
    assert!(!result.ok);
    assert_matches(&result.message, "Only 1 of 3 files");
    assert!(!lower_sorted(io.trashed()).contains(&text(&cue).to_lowercase()));
    assert!(f.marked().is_empty());
    assert!(f.library.get_game("rom:m").unwrap().rom_path.is_some());
}

// --- a recompilation's disc image moved aside for its test run ---

const ID: &str = "m3x9k2-4f7a1c";

#[tokio::test]
async fn records_then_moves_the_whole_set_aside_beside_it_no_recycle_bin_and_keeps_the_card() {
    let f = Fixture::new();
    let cue = f.write("psx/Game.cue", CUE);
    let bin = f.write("psx/Game.bin", "0123456789");
    f.add_rom("rom:a", "psx/Game.cue");
    let recorded: Arc<Mutex<Vec<Vec<HeldEntry>>>> = Arc::default();
    let (service, io) = f.service_with(FakeIo::default(), |_| {});
    let (notes, sheet) = (recorded.clone(), cue.clone());
    let options = HoldImageOptions {
        recomp_running: false,
        before_move: Arc::new(move |entries| {
            // Recorded before anything moves.
            assert!(there(&sheet));
            notes.lock().push(entries);
            async { Ok(()) }.boxed()
        }),
    };
    let held = service
        .hold_image("rom:a", "github:a/b", ID, options)
        .await
        .unwrap();
    assert_eq!(held.message(), "Moved Game.cue aside");
    let entries = held_entries(held);
    assert_eq!(*recorded.lock(), vec![entries.clone()]);
    // The data file first, the card's own file last; each beside itself in .playout-held\<id>.
    let originals: Vec<String> = entries.iter().map(|e| e.original.to_lowercase()).collect();
    assert_eq!(
        originals,
        [text(&bin).to_lowercase(), text(&cue).to_lowercase()]
    );
    let holding = f.root.join("psx").join(HELD_DIR);
    assert_eq!(entries[1].held, text(holding.join(ID).join("Game.cue")));
    assert!(!there(&cue));
    assert!(read(&entries[1].held).contains("Game.bin"));
    assert!(io.trashed().is_empty());
    assert_eq!(
        f.marked(),
        [("rom:a".to_string(), "github:a/b".to_string())]
    );

    // Restore: back exactly, an ordinary ROM card again.
    let card = RestoreCard {
        game_id: "rom:a".to_string(),
        image: text(&cue),
    };
    let back = service
        .restore_held(&entries, ID, Some(card))
        .await
        .unwrap();
    assert!(back.ok, "{}", back.message);
    assert_eq!(back.left, []);
    assert!(read(&cue).contains("Game.bin"));
    assert_eq!(read(&bin), "0123456789");
    assert_eq!(*f.library.restored.lock(), strings(&["rom:a"]));
    assert_eq!(
        f.library.get_game("rom:a").unwrap().rom_path,
        Some(text(f.root.join("psx").join("Game.cue")))
    );
    assert!(!there(holding));
}

#[tokio::test]
async fn delete_anyway_a_passed_test_trashes_the_held_files_through_the_injected_trash_only() {
    let f = Fixture::new();
    solo(&f);
    let (service, io) = f.service_with(FakeIo::default(), |_| {});
    let held = service
        .hold_image("rom:s", "r", ID, hold_options())
        .await
        .unwrap();
    let released = service.release_held(&held_entries(held), ID).await.unwrap();
    assert!(released.ok, "{}", released.message);
    assert_eq!(released.left, []);
    let waiting = f.root.join("psx").join(HELD_DIR).join(ID).join("Solo.iso");
    assert!(io.trashed().contains(&text(waiting)));
}

#[tokio::test]
async fn keeps_every_guard_of_the_image_a_conversion_running_and_moves_nothing_then() {
    let f = Fixture::new();
    let iso = solo(&f);
    let (service, _) = f.service_with(FakeIo::default(), |d| d.convert_running = converting());
    let noted = Arc::new(AtomicBool::new(false));
    let before = noted.clone();
    let options = HoldImageOptions {
        recomp_running: false,
        before_move: Arc::new(move |_| {
            before.store(true, Ordering::SeqCst);
            async { Ok(()) }.boxed()
        }),
    };
    match service.hold_image("rom:s", "r", ID, options).await.unwrap() {
        HoldResult::Failed { message, stuck } => {
            assert_matches(&message, "conversion");
            assert_eq!(stuck, []);
        }
        held => panic!("{held:?}"),
    }
    assert!(!noted.load(Ordering::SeqCst));
    assert!(there(iso));
    assert!(f.marked().is_empty());
}

#[tokio::test]
async fn a_rename_that_fails_puts_back_what_moved_and_the_card_stays_a_rom_card() {
    let f = Fixture::new();
    let cue = f.write("psx/Game.cue", CUE);
    let bin = f.write("psx/Game.bin", "0");
    f.add_rom("rom:a", "psx/Game.cue");
    let io = FakeIo {
        rename_fails: Some(Box::new(|n, _| n == 2)),
        ..Default::default()
    };
    let (service, _) = f.service_with(io, |_| {});
    let held = service
        .hold_image("rom:a", "r", ID, hold_options())
        .await
        .unwrap();
    assert!(!held.ok());
    assert_matches(held.message(), "Nothing was deleted: .*own drive");
    assert!(there(cue));
    assert!(there(bin));
    assert!(f.marked().is_empty());
}

/// A folder like %USERPROFILE%\Games\Burnout Revenge\game in the test's temp folder: (home, folder).
fn unpacked(f: &Fixture) -> (PathBuf, PathBuf) {
    let home = f.beside("home");
    let dir = home.join("Games").join("Burnout Revenge").join("game");
    write_file(dir.join("default.xex"), "xex");
    (home, dir)
}

/// A service whose known folders are these.
fn protecting(f: &Fixture, io: FakeIo, known: &[&Path]) -> (LocalDeleteService, Arc<FakeIo>) {
    let known = known.iter().map(|p| p.to_path_buf()).collect();
    f.service_with(io, |d| d.protected_folders = Some(folders(known)))
}

#[tokio::test]
async fn holds_an_unpacked_game_folder_behind_the_folder_guards() {
    let f = Fixture::new();
    let (home, dir) = unpacked(&f);
    let (service, _) = protecting(&f, FakeIo::default(), &[&home]);
    let held = service
        .hold_unpacked_folder(&dir, ID, hold_folder_options())
        .await
        .unwrap();
    let entries = held_entries(held);
    let parent = home.join("Games").join("Burnout Revenge");
    assert!(there(parent.join(HELD_DIR).join(ID).join("game")));
    assert!(service.restore_held(&entries, ID, None).await.unwrap().ok);
    assert_eq!(read(dir.join("default.xex")), "xex");
    // A known folder is never held.
    let known = service
        .hold_unpacked_folder(&home, ID, hold_folder_options())
        .await
        .unwrap();
    assert!(!known.ok());
}

#[tokio::test]
async fn delete_from_this_pc_refuses_a_game_folder_that_holds_a_recompilations_held_image() {
    let f = Fixture::new();
    f.write("psx/Folder Game/Game.cue", "x");
    let dir = f.root.join("psx").join("Folder Game");
    std::fs::create_dir_all(dir.join(HELD_DIR).join(ID)).unwrap();
    f.library.set(f.rom(
        "rom:f",
        "psx/Folder Game",
        json!({ "gameFolder": text(&dir) }),
    ));
    assert_reason(
        &f.plan("rom:f").await,
        LocalDeletePlanKind::Refused,
        "keeps aside",
    );
}

// --- a recompilation's unpacked game folder ---

#[tokio::test]
async fn moves_the_folder_to_the_recycle_bin_through_the_injected_trash_only() {
    let f = Fixture::new();
    let (home, dir) = unpacked(&f);
    let (service, io) = protecting(&f, FakeIo::default(), &[&home]);
    assert_eq!(
        service.unpacked_folder_plan(&dir).await.unwrap(),
        UnpackedFolderPlan::Plan {
            total_bytes: Some(3)
        }
    );
    assert_eq!(
        service.trash_unpacked_folder(&dir).await.unwrap(),
        ImageActionResult {
            ok: true,
            message: format!("Moved {} to the Recycle Bin", dir.display())
        }
    );
    assert_eq!(io.trashed(), [text(&dir)]);
    assert!(dir.is_dir());
}

#[tokio::test]
async fn never_moves_a_known_folder_a_folder_right_in_one_a_drive_top_or_playouts_own_folders() {
    let f = Fixture::new();
    let (home, dir) = unpacked(&f);
    let games = home.join("Games");
    let known = vec![home.clone(), games.clone()];
    let own = vec![dir.join("Emulation")];
    let (service, io) = f.service_with(FakeIo::default(), |d| {
        d.protected_folders = Some(folders(known));
        d.app_folders = folders(own);
    });
    let in_known = games.join("Burnout Revenge");
    let top = dir.ancestors().last().unwrap().to_path_buf();
    for (folder, why) in [
        (home.clone(), "system or user"),
        (games.clone(), "system or user"),
        // PORT-NOTE: the original names the "right in a system or user folder" message here, but its
        // `toMatchObject({ refusal: /.../ })` compares a RegExp's own keys (none), so it takes any refusal. PlayOut's
        // own folder is in this one too, and that guard comes first in both versions; the other message is checked
        // below, without PlayOut's folder.
        (in_known.clone(), "holds PlayOut"),
        (dir.clone(), "PlayOut"),
        (top, "top of a drive"),
    ] {
        assert_folder_refused(service.unpacked_folder_plan(&folder).await.unwrap(), why);
    }
    let result = service.trash_unpacked_folder(&dir).await.unwrap();
    assert!(!result.ok);
    assert_matches(&result.message, "Nothing was deleted");
    assert!(io.trashed().is_empty());

    let (service, io) = protecting(&f, FakeIo::default(), &[&home, &games]);
    assert_folder_refused(
        service.unpacked_folder_plan(&in_known).await.unwrap(),
        "right in a system or user folder",
    );
    assert!(!service.trash_unpacked_folder(&in_known).await.unwrap().ok);
    assert!(io.trashed().is_empty());
}

#[tokio::test]
async fn never_moves_a_folder_a_paired_pc_downloads_from_a_missing_one_or_a_file() {
    let f = Fixture::new();
    let (home, dir) = unpacked(&f);
    let (known, sent) = (vec![home.clone()], vec![dir.join("default.xex")]);
    let (sending, sending_io) = f.service_with(FakeIo::default(), |d| {
        d.protected_folders = Some(folders(known));
        d.files_being_sent = Some(folders(sent));
    });
    assert_folder_refused(
        sending.unpacked_folder_plan(&dir).await.unwrap(),
        "downloading",
    );
    let (service, io) = protecting(&f, FakeIo::default(), &[&home]);
    for (name, why) in [("gone", "not there"), ("default.xex", "not a folder")] {
        assert_folder_refused(
            service.unpacked_folder_plan(&dir.join(name)).await.unwrap(),
            why,
        );
    }
    assert!(sending_io.trashed().is_empty());
    assert!(io.trashed().is_empty());
}

#[tokio::test]
async fn reports_a_recycle_bin_refusal_and_deletes_nothing() {
    let f = Fixture::new();
    let (home, dir) = unpacked(&f);
    let (service, _) = protecting(&f, FakeIo::trash_failing(|n, _| n == 1), &[&home]);
    let result = service.trash_unpacked_folder(&dir).await.unwrap();
    assert!(!result.ok);
    assert_matches(&result.message, "Nothing was deleted");
    assert!(dir.is_dir());
}

// --- guards, stores, uninstallers ---

#[tokio::test]
async fn keeps_the_record_when_the_recycle_bin_refuses_never_deletes_for_good() {
    let f = Fixture::new();
    solo(&f);
    let (service, _) = f.service_with(FakeIo::trash_failing(|n, _| n == 1), |_| {});
    let result = service.run("rom:s", None).await;
    assert!(!result.ok);
    assert_matches(&result.message, "Nothing was deleted");
    assert!(f.removed().is_empty());
    assert!(f.library.get_game("rom:s").is_some());
}

#[tokio::test]
async fn refuses_running_queued_host_only_and_uninstalled_games() {
    let f = Fixture::new();
    solo(&f);
    f.library.set(game(
        json!({ "id": "steam:1", "source": "steam", "installed": false }),
    ));
    f.library.set(game(json!({
        "id": "remote:h:rom:x",
        "source": "rom",
        "remote": {
            "hostId": "h", "hostName": "Host", "hostGameId": "rom:x", "streamable": true, "downloadable": true
        }
    })));
    let (running, running_io) =
        f.service_with(FakeIo::default(), |d| d.running = running_game("rom:s"));
    assert_reason(
        &running.plan("rom:s").await,
        LocalDeletePlanKind::Refused,
        "running",
    );
    let (queued, _) = f.service_with(FakeIo::default(), |d| {
        d.busy_ids = Arc::new(|| strings(&["remote:host1:rom:s"]));
    });
    assert_reason(
        &queued.plan("rom:s").await,
        LocalDeletePlanKind::Refused,
        "queue",
    );
    for id in ["steam:1", "remote:h:rom:x", "nope"] {
        assert_eq!(f.plan(id).await.kind, LocalDeletePlanKind::Refused, "{id}");
    }
    assert!(!running.run("rom:s", None).await.ok);
    assert!(running_io.trashed().is_empty());
}

#[tokio::test]
async fn refuses_a_game_an_upgrade_is_changing_and_starts_no_uninstall() {
    let f = Fixture::new();
    f.library.set(steam("steam:620", 620));
    let (service, io) = f.service_with(FakeIo::default(), |d| {
        d.upgrade_running = Some(Arc::new(|id: &str| id == "steam:620"));
    });
    let translate: Translate = Arc::new(t_main);
    let plan = service.plan("steam:620").await;
    assert_eq!(plan.kind, LocalDeletePlanKind::Refused);
    assert_eq!(plan.reason, Some(upgrade_running_message(&translate)));
    assert!(!service.run("steam:620", None).await.ok);
    assert!(io.opened().is_empty());
    assert!(f.removed().is_empty());
}

#[tokio::test]
async fn starts_steams_uninstall_keeps_the_record_and_rescans_steam_later() {
    let f = Fixture::new();
    f.library.set(steam("steam:620", 620));
    let (service, io) = f.service_with(FakeIo::default(), |_| {});
    let plan = service.plan("steam:620").await;
    assert_eq!(plan.kind, LocalDeletePlanKind::Store);
    assert_eq!(plan.store_name.as_deref(), Some("Steam"));
    let result = service.run("steam:620", None).await;
    assert!(result.ok);
    assert_eq!(result.removed, Some(false));
    assert_eq!(result.message, "Steam is uninstalling steam:620");
    assert_eq!(io.opened(), ["steam://uninstall/620"]);
    assert!(f.removed().is_empty());
    assert_eq!(io.delays(), STORE_RESCAN_DELAYS_MS);
    io.fire_all();
    assert_eq!(*f.rescans.lock(), [SourceId::Steam; 3]);
}

#[tokio::test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
async fn runs_gog_galaxys_uninstall_command_with_an_argv_array() {
    let f = Fixture::new();
    f.library
        .set(game(json!({ "id": "gog:1207658924", "source": "gog" })));
    let (service, io) = f.service_with(FakeIo::all_there(), |_| {});
    service.run("gog:1207658924", None).await;
    // SpawnOptions has no shell to ask for: the arguments go to the program as they are.
    let spawned = io.spawned.lock().clone();
    assert_eq!(spawned.len(), 1);
    let (file, args, options) = &spawned[0];
    assert_eq!(file, "C:\\GOG\\GalaxyClient.exe");
    assert_eq!(
        *args,
        strings(&["/command=uninstall", "/gameId=1207658924"])
    );
    assert!(!options.windows_verbatim_arguments);
}

#[tokio::test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
async fn runs_the_ea_games_registry_uninstaller_else_opens_the_store_library() {
    let f = Fixture::new();
    f.library.set(game(json!({
        "id": "ea:1", "source": "ea", "installDir": "D:\\EA Games\\Foo"
    })));
    let entries = vec![entry(
        "D:\\EA Games\\Foo",
        "\"C:\\EA\\EAUninstall.exe\" /id 1",
    )];
    let (service, io) = f.service_with(FakeIo::all_there().with_entries(entries), |_| {});
    assert!(service.run("ea:1", None).await.ok);
    assert_eq!(
        io.spawned(),
        [(
            "C:\\EA\\EAUninstall.exe".to_string(),
            strings(&["/id", "1"])
        )]
    );

    f.library.set(game(json!({
        "id": "battlenet:d3", "source": "battlenet", "installDir": "D:\\D3"
    })));
    let (none, none_io) = f.service_with(FakeIo::default(), |_| {});
    let fallback = none.run("battlenet:d3", None).await;
    assert_matches(&fallback.message, "Battle.net is open");
    assert_eq!(none_io.opened(), ["battlenet://"]);
    assert!(none_io.spawned().is_empty());
}

const A_DIR: &str = "D:\\Games\\A";
const A_EXE: &str = "D:\\Games\\A\\a.exe";
const A_UNINSTALLER: &str = "D:\\Games\\A\\unins000.exe";

fn a_entry() -> UninstallEntry {
    entry(A_DIR, &format!("\"{A_UNINSTALLER}\""))
}

#[tokio::test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
async fn runs_a_manual_games_uninstaller_keeps_the_record_and_removes_it_once_the_game_is_gone() {
    let f = Fixture::new();
    f.library.set(manual("manual:a", A_DIR, A_EXE));
    let gone = Arc::new(AtomicBool::new(false));
    let is_gone = gone.clone();
    let io = FakeIo {
        stat: Some(Box::new(move |p| {
            let gone = is_gone.load(Ordering::SeqCst);
            (!gone || p == "D:\\").then_some(LocalDeleteStat { size: 1, dir: gone })
        })),
        ..Default::default()
    };
    let (service, io) = f.service_with(io.with_entries(vec![a_entry()]), |_| {});
    let plan = service.plan("manual:a").await;
    assert_eq!(plan.kind, LocalDeletePlanKind::Uninstaller);
    assert_eq!(plan.paths, [A_UNINSTALLER]);
    let result = service.run("manual:a", None).await;
    assert!(result.ok);
    assert_eq!(result.removed, Some(false));
    assert_eq!(result.message, "manual:a's uninstaller is open");
    // Started, not finished (it may be cancelled): the record stays.
    assert!(f.removed().is_empty());
    assert_eq!(io.delays(), STORE_RESCAN_DELAYS_MS);
    // 1 minute: the game is still there.
    io.fire(0);
    settle().await;
    assert!(f.removed().is_empty());
    // 3 minutes: its program is gone (the drive is there): the record leaves.
    gone.store(true, Ordering::SeqCst);
    io.fire(1);
    wait_for(|| f.removed() == ["manual:a"]).await;
    io.fire(2);
    settle().await;
    assert_eq!(f.removed().len(), 1);
}

#[tokio::test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
async fn never_runs_an_uninstaller_whose_folder_holds_another_library_game_skse_in_steams_skyrim_folder(
) {
    let f = Fixture::new();
    let skyrim = "C:\\Steam\\steamapps\\common\\Skyrim Special Edition";
    f.library.set(game(json!({
        "id": "steam:489830", "source": "steam", "installDir": skyrim, "extra": { "steamAppId": 489830 }
    })));
    f.library.set(manual(
        "manual:skse",
        skyrim,
        format!("{skyrim}\\skse64_loader.exe"),
    ));
    let entries = vec![entry(
        skyrim,
        "\"C:\\Program Files (x86)\\Steam\\steam.exe\" steam://uninstall/489830",
    )];
    let (service, io) = f.service_with(FakeIo::all_there().with_entries(entries), |_| {});
    assert_reason(
        &service.plan("manual:skse").await,
        LocalDeletePlanKind::RemoveOnly,
        "also holds steam:489830",
    );
    assert!(!service.run("manual:skse", None).await.ok);
    assert!(io.spawned().is_empty());

    // Even its own uninstaller in its own subfolder: that folder is inside steamapps, a store's library.
    let skse = format!("{skyrim}\\SKSE");
    f.library.set(manual(
        "manual:skse",
        &skse,
        format!("{skse}\\skse64_loader.exe"),
    ));
    let nested = vec![entry(&skse, &format!("\"{skse}\\unins000.exe\""))];
    let (service, _) = f.service_with(FakeIo::all_there().with_entries(nested), |_| {});
    assert_reason(
        &service.plan("manual:skse").await,
        LocalDeletePlanKind::RemoveOnly,
        "steamapps",
    );

    // Outside a store library, a mod's own uninstaller in its own subfolder only removes that subfolder: it may run.
    f.library.games.lock().clear();
    let game1 = "D:\\Games\\Game1";
    let own_dir = format!("{game1}\\Mod");
    f.library
        .set(manual("manual:game1", game1, format!("{game1}\\game1.exe")));
    f.library.set(manual(
        "manual:mod",
        &own_dir,
        format!("{own_dir}\\mod_loader.exe"),
    ));
    let own = vec![entry(&own_dir, &format!("\"{own_dir}\\unins000.exe\""))];
    let (service, _) = f.service_with(FakeIo::all_there().with_entries(own), |_| {});
    assert_eq!(
        service.plan("manual:mod").await.kind,
        LocalDeletePlanKind::Uninstaller
    );
}

#[tokio::test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
async fn keeps_an_uninstalled_manual_game_while_its_program_or_folder_exists_whatever_the_registry_says(
) {
    let f = Fixture::new();
    f.library.set(manual("manual:a", A_DIR, A_EXE));
    let entries = Arc::new(Mutex::new(Some(vec![a_entry()])));
    // What exists on disk: the drive, the folder, the program, the uninstaller.
    let present: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(
        strings(&["D:\\", A_DIR, A_EXE, A_UNINSTALLER])
            .into_iter()
            .collect(),
    ));
    let (registry, disk) = (entries.clone(), present.clone());
    let io = FakeIo {
        entries: Some(Box::new(move || {
            registry
                .lock()
                .clone()
                .ok_or_else(|| anyhow::anyhow!("registry unreadable"))
        })),
        stat: Some(Box::new(move |p| {
            disk.lock().contains(p).then(|| LocalDeleteStat {
                size: 1,
                dir: !p.ends_with(".exe"),
            })
        })),
        ..Default::default()
    };
    let (service, io) = f.service_with(io, |_| {});
    service.run("manual:a", None).await;
    // The entry is gone (or the list is partial / unreadable) but the game is still on disk: the record stays.
    *entries.lock() = Some(vec![entry("D:\\Other", "\"D:\\Other\\u.exe\"")]);
    io.fire(0);
    settle().await;
    assert!(f.removed().is_empty());
    // Still kept at the next check while the program is there (a cancelled uninstall leaves it in place).
    *entries.lock() = None;
    io.fire(1);
    settle().await;
    assert!(f.removed().is_empty());
    // The program is gone while the drive is there: uninstalled, even though the uninstaller left the folder (saves,
    // settings): the record leaves (registry unreadable or not).
    present.lock().remove(A_EXE);
    io.fire(2);
    wait_for(|| f.removed() == ["manual:a"]).await;
}

#[tokio::test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
async fn keeps_an_uninstalled_manual_game_whose_drive_is_missing_unplugged_not_uninstalled() {
    let f = Fixture::new();
    f.library.set(manual("manual:a", A_DIR, A_EXE));
    let unplugged = Arc::new(AtomicBool::new(false));
    let (registry, disk) = (unplugged.clone(), unplugged.clone());
    let io = FakeIo {
        entries: Some(Box::new(move || {
            Ok(if registry.load(Ordering::SeqCst) {
                vec![]
            } else {
                vec![a_entry()]
            })
        })),
        stat: Some(Box::new(move |_| {
            (!disk.load(Ordering::SeqCst)).then_some(FILE)
        })),
        ..Default::default()
    };
    let (service, io) = f.service_with(io, |_| {});
    service.run("manual:a", None).await;
    assert_eq!(io.delays().len(), 3);
    unplugged.store(true, Ordering::SeqCst);
    io.fire_all();
    settle().await;
    assert!(f.removed().is_empty());
}

#[tokio::test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
async fn keeps_a_manual_game_whose_uninstaller_ran_when_one_registry_hive_could_not_be_read() {
    let f = Fixture::new();
    f.library.set(manual("manual:a", A_DIR, A_EXE));
    let partial = Arc::new(AtomicBool::new(false));
    let missing = partial.clone();
    let io = FakeIo {
        // The WOW6432Node hive holding the game's entry timed out: the merged list is non-empty but lacks it.
        entries: Some(Box::new(move || {
            let other = entry("D:\\Other", "\"D:\\Other\\u.exe\"");
            Ok(if missing.load(Ordering::SeqCst) {
                vec![other]
            } else {
                vec![a_entry(), other]
            })
        })),
        ..FakeIo::all_there()
    };
    let (service, io) = f.service_with(io, |_| {});
    service.run("manual:a", None).await;
    assert_eq!(io.delays().len(), 3);
    partial.store(true, Ordering::SeqCst);
    io.fire_all();
    settle().await;
    // The registry is never what decides the game is gone.
    assert!(!io.entries_asked.lock().contains(&Some(true)));
    assert!(f.removed().is_empty());
}

#[tokio::test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
async fn checks_for_another_library_game_in_the_folder_before_looking_for_an_uninstaller() {
    let f = Fixture::new();
    let pack = "D:\\Games\\Pack";
    f.library
        .set(manual("manual:pack", pack, "D:\\Games\\Pack\\pack.exe"));
    f.library.set(game(json!({
        "id": "manual:inner", "source": "manual", "exePath": "D:\\Games\\Pack\\Inner\\inner.exe"
    })));
    let entries = vec![entry(pack, "\"D:\\Games\\Pack\\unins000.exe\"")];
    let (service, io) = f.service_with(FakeIo::all_there().with_entries(entries), |_| {});
    assert_eq!(
        serde_json::to_value(service.plan("manual:pack").await).unwrap(),
        json!({
            "gameId": "manual:pack",
            "kind": "remove-only",
            "reason": "D:\\Games\\Pack also holds manual:inner",
            "paths": []
        })
    );
    assert!(io.entries_asked.lock().is_empty());
    assert!(!service.run("manual:pack", None).await.ok);
    assert!(io.spawned().is_empty());
}

#[tokio::test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
async fn never_runs_a_stores_uninstall_entry_for_a_manual_game() {
    let f = Fixture::new();
    for (dir, uninstall_string, reason) in [
        // A store game also added by hand: its entry runs the store client.
        (
            "D:\\Games\\Portal",
            "\"C:\\Program Files (x86)\\Steam\\steam.exe\" steam://uninstall/400",
            r"store's program \(steam\.exe\)",
        ),
        (
            "E:\\SteamLibrary\\steamapps\\common\\Portal",
            "\"E:\\SteamLibrary\\steamapps\\common\\Portal\\unins000.exe\"",
            r"(?i)store's library or folder \(steamlibrary\)",
        ),
        (
            "D:\\Games\\AC",
            "\"C:\\Program Files (x86)\\Ubisoft\\Ubisoft Game Launcher\\upc.exe\" uplay://uninstall/1",
            r"store's program \(upc\.exe\)",
        ),
    ] {
        f.library.games.lock().clear();
        f.library
            .set(manual("manual:g", dir, format!("{dir}\\g.exe")));
        let entries = vec![entry(dir, uninstall_string)];
        let (service, io) = f.service_with(FakeIo::all_there().with_entries(entries), |_| {});
        assert_reason(
            &service.plan("manual:g").await,
            LocalDeletePlanKind::RemoveOnly,
            reason,
        );
        assert!(!service.run("manual:g", None).await.ok);
        assert!(io.spawned().is_empty());
    }
}

#[tokio::test]
#[cfg_attr(not(windows), ignore = "drive-letter paths")]
async fn runs_a_gog_offline_installs_own_uninstaller_from_gog_games_for_a_manual_game() {
    let f = Fixture::new();
    let dir = "C:\\GOG Games\\The Witcher 3";
    let uninstaller = format!("{dir}\\unins000.exe");
    f.library
        .set(manual("manual:w3", dir, format!("{dir}\\w3.exe")));
    let entries = vec![entry(dir, &format!("\"{uninstaller}\""))];
    let (service, _) = f.service_with(FakeIo::all_there().with_entries(entries), |_| {});
    assert_eq!(
        serde_json::to_value(service.plan("manual:w3").await).unwrap(),
        json!({ "gameId": "manual:w3", "kind": "uninstaller", "paths": [uninstaller] })
    );
}

#[tokio::test]
async fn says_only_windows_settings_opens_for_an_xbox_game() {
    let f = Fixture::new();
    f.library
        .set(game(json!({ "id": "xbox:halo", "source": "xbox" })));
    let (service, io) = f.service_with(FakeIo::default(), |_| {});
    let plan = service.plan("xbox:halo").await;
    assert_eq!(plan.kind, LocalDeletePlanKind::Store);
    assert_eq!(plan.opens, Some(LocalDeletePlanOpens::Settings));
    let result = service.run("xbox:halo", None).await;
    assert!(result.ok);
    assert_eq!(result.removed, Some(false));
    assert_eq!(
        result.message,
        "Windows Settings is open: uninstall xbox:halo from Apps there"
    );
    assert_eq!(io.opened(), ["ms-settings:appsfeatures"]);
    f.library.set(steam("steam:1", 1));
    assert_eq!(service.plan("steam:1").await.opens, None);
}

// --- a manual game's folder that may hold more than one game ---

/// A folder of games beside the ROM folder, with these (one-byte) files.
fn library_folder(f: &Fixture, files: &[&str]) -> PathBuf {
    let lib = f.beside("Library");
    for file in files {
        write_file(
            file.split('/').fold(lib.clone(), |p, part| p.join(part)),
            "x",
        );
    }
    lib
}

#[tokio::test]
async fn bins_a_game_folder_with_its_own_helpers() {
    let f = Fixture::new();
    let lib = library_folder(
        &f,
        &[
            "Hades/Hades.exe",
            "Hades/x64/Hades-Win64.exe",
            "Hades/_CommonRedist/vcredist_x64.exe",
            "Hades/unins000.exe",
        ],
    );
    let dir = lib.join("Hades");
    f.library
        .set(manual("manual:m", &dir, dir.join("Hades.exe")));
    let plan = f.plan("manual:m").await;
    assert_eq!(plan.kind, LocalDeletePlanKind::Files, "{plan:?}");
    assert_eq!(plan.paths, [text(dir)]);
    assert_eq!(plan.folder, Some(true));
}

#[tokio::test]
async fn refuses_a_folder_another_library_game_is_in() {
    let f = Fixture::new();
    let lib = library_folder(&f, &["Hades/Hades.exe"]);
    f.library.set(manual(
        "manual:m",
        &lib,
        lib.join("Hades").join("Hades.exe"),
    ));
    f.library.set(game(json!({
        "id": "steam:9", "source": "steam", "title": "Celeste", "installDir": text(lib.join("Celeste"))
    })));
    assert_reason(
        &f.plan("manual:m").await,
        LocalDeletePlanKind::RemoveOnly,
        "also holds Celeste",
    );
}

#[tokio::test]
async fn refuses_a_folder_holding_a_stores_library_or_a_launcher() {
    let f = Fixture::new();
    let lib = library_folder(&f, &["Hades/Hades.exe", "steamapps/libraryfolder.vdf"]);
    f.library.set(manual(
        "manual:m",
        &lib,
        lib.join("Hades").join("Hades.exe"),
    ));
    assert_reason(
        &f.plan("manual:m").await,
        LocalDeletePlanKind::RemoveOnly,
        "holds steamapps",
    );
    std::fs::remove_dir_all(lib.join("steamapps")).unwrap();
    library_folder(&f, &["Hades/steam.exe"]);
    assert_reason(
        &f.plan("manual:m").await,
        LocalDeletePlanKind::RemoveOnly,
        r"steam\.exe",
    );
}

#[tokio::test]
async fn refuses_a_folder_with_programs_of_different_games_side_by_side_or_in_subfolders() {
    let f = Fixture::new();
    let lib = library_folder(&f, &["Hades.exe", "Celeste.exe"]);
    f.library
        .set(manual("manual:m", &lib, lib.join("Hades.exe")));
    assert_reason(
        &f.plan("manual:m").await,
        LocalDeletePlanKind::RemoveOnly,
        r"different games \(Hades\.exe, Celeste\.exe\)",
    );
    std::fs::remove_dir_all(&lib).unwrap();
    library_folder(&f, &["Hades/Hades.exe", "Celeste/Celeste.exe"]);
    f.library.set(manual(
        "manual:m",
        &lib,
        lib.join("Hades").join("Hades.exe"),
    ));
    assert_reason(
        &f.plan("manual:m").await,
        LocalDeletePlanKind::RemoveOnly,
        r"Celeste\.exe, which looks like another game",
    );
}

#[tokio::test]
async fn bins_a_manual_games_folder_only_when_the_guards_pass() {
    let f = Fixture::new();
    let dir = f.beside("Games").join("B");
    let exe = write_file(dir.join("b.exe"), "abc");
    f.library.set(game(json!({
        "id": "manual:b", "source": "manual", "exePath": text(exe)
    })));
    let plan = f.plan("manual:b").await;
    assert_eq!(plan.kind, LocalDeletePlanKind::Files, "{plan:?}");
    assert_eq!(plan.paths, [text(&dir)]);
    assert_eq!(plan.total_bytes, Some(3));
    // The folder holds PlayOut's data: only Remove from library.
    let data = vec![dir.join("PlayOutData")];
    let (guarded, _) = f.service_with(FakeIo::default(), |d| d.app_folders = folders(data));
    assert_eq!(
        guarded.plan("manual:b").await.kind,
        LocalDeletePlanKind::RemoveOnly
    );
    // Too large.
    let io = FakeIo {
        folder_size: Some(300 * 1024 * 1024 * 1024),
        ..Default::default()
    };
    let (huge, _) = f.service_with(io, |_| {});
    assert_reason(
        &huge.plan("manual:b").await,
        LocalDeletePlanKind::RemoveOnly,
        "200 GB",
    );
}

// --- a PS3 game's updates and DLC ---

/// The game folders of the test's Emulation folder.
fn ps3_game_dir(f: &Fixture) -> PathBuf {
    ["Updates and DLC", "PS3", "dev_hdd0", "game"]
        .iter()
        .fold(f.beside("Emulation"), |p, part| p.join(part))
}

/// A PS3 game with an update and DLC, and another game's; its file.
fn ps3(f: &Fixture) -> PathBuf {
    let file = f.write("ps3/Game.ps3", "BLUS30443\n");
    f.library.set(game(json!({
        "id": "rom:ps3",
        "source": "rom",
        "platformId": "ps3",
        "externalId": "ps3/Game.ps3",
        "romPath": text(&file),
        "launch": { "kind": "emulator", "systemId": "ps3", "romPath": text(&file) }
    })));
    for name in ["BLUS30443", "BLUS30443DATA", "BLUS30444"] {
        write_file(ps3_game_dir(f).join(name).join("PARAM.SFO"), "1234");
    }
    file
}

/// A service that knows the Emulation folder.
fn emulating(f: &Fixture, io: FakeIo) -> (LocalDeleteService, Arc<FakeIo>) {
    let dir = f.beside("Emulation");
    f.service_with(io, |d| {
        d.emulation_dir = Some(Arc::new(move || dir.clone()));
    })
}

fn with_updates_dlc() -> Option<LocalDeleteOptions> {
    Some(LocalDeleteOptions {
        updates_dlc: Some(true),
    })
}

#[tokio::test]
async fn lists_them_in_the_plan_when_the_emulation_folder_is_known() {
    let f = Fixture::new();
    let file = ps3(&f);
    let (service, _) = emulating(&f, FakeIo::default());
    let plan = service.plan("rom:ps3").await;
    assert_eq!(plan.kind, LocalDeletePlanKind::Files);
    assert_eq!(plan.paths, [text(file)]);
    let dir = ps3_game_dir(&f);
    assert_eq!(
        plan.updates_dlc,
        Some(LocalDeletePlanUpdatesDlc {
            paths: vec![text(dir.join("BLUS30443")), text(dir.join("BLUS30443DATA"))],
            total_bytes: Some(8)
        })
    );
    let without = f.plan("rom:ps3").await;
    assert_eq!(without.kind, LocalDeletePlanKind::Files);
    assert_eq!(without.updates_dlc, None);
}

#[tokio::test]
async fn bins_them_after_the_game_when_asked_and_only_then() {
    let f = Fixture::new();
    let file = ps3(&f);
    let (service, io) = emulating(&f, FakeIo::default());
    let result = service.run("rom:ps3", with_updates_dlc()).await;
    assert!(result.ok);
    assert_eq!(result.removed, Some(true));
    assert_matches(&result.message, "and its updates and DLC");
    let dir = ps3_game_dir(&f);
    assert_eq!(
        io.trashed(),
        [
            text(&file),
            text(dir.join("BLUS30443")),
            text(dir.join("BLUS30443DATA"))
        ]
    );
    assert_eq!(f.removed(), ["rom:ps3"]);

    // A background fetch of its missing updates and DLC stops first (nothing comes back once it is deleted).
    ps3(&f);
    let order: Arc<Mutex<Vec<String>>> = Arc::default();
    let io = FakeIo {
        order: order.clone(),
        ..Default::default()
    };
    let (stops, emulation) = (order.clone(), f.beside("Emulation"));
    let (service, _) = f.service_with(io, |d| {
        d.emulation_dir = Some(Arc::new(move || emulation.clone()));
        d.stop_updates_fetch = Some(Arc::new(move |id: &str| {
            let (stops, id) = (stops.clone(), id.to_string());
            async move { stops.lock().push(format!("stop {id}")) }.boxed()
        }));
    });
    service.run("rom:ps3", with_updates_dlc()).await;
    assert_eq!(order.lock()[0], "stop rom:ps3");
    assert_eq!(order.lock().len(), 4);

    ps3(&f);
    let (service, io) = emulating(&f, FakeIo::default());
    let plain = service.run("rom:ps3", None).await;
    assert!(plain.ok);
    assert_eq!(plain.removed, Some(true));
    assert!(!plain.message.contains("updates and DLC"));
    assert_eq!(io.trashed(), [text(file)]);
}

#[tokio::test]
async fn removes_the_game_even_when_an_update_cannot_be_binned_and_says_so() {
    let f = Fixture::new();
    ps3(&f);
    let io = FakeIo::trash_failing(|_, path| path.ends_with("BLUS30443DATA"));
    let (service, _) = emulating(&f, io);
    let result = service.run("rom:ps3", with_updates_dlc()).await;
    assert!(result.ok);
    assert_eq!(result.removed, Some(true));
    assert_matches(
        &result.message,
        r"1 of its updates and DLC could not be moved \(BLUS30443DATA\)",
    );
    assert_eq!(f.removed(), ["rom:ps3"]);
    assert!(f.library.get_game("rom:ps3").is_none());
}

// --- a PS3 game installed in RPCS3's hard drive ---

/// An installed game with its DLC folder beside it; its folder.
fn installed_ps3(f: &Fixture, category: &str) -> PathBuf {
    let dir = ps3_game_dir(f).join("NPUA80088");
    std::fs::create_dir_all(&dir).unwrap();
    // A PARAM.SFO with this category alone.
    let mut sfo = b"\0PSF\x01\x01\0\0".to_vec();
    for number in [36u32, 45, 1] {
        sfo.extend(number.to_le_bytes());
    }
    sfo.extend([0, 0, 4, 2, 3, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0]);
    sfo.extend(b"CATEGORY\0");
    sfo.extend(category.as_bytes());
    sfo.push(0);
    std::fs::write(dir.join("PARAM.SFO"), sfo).unwrap();
    write_file(dir.join("USRDIR").join("EBOOT.BIN"), "SCE");
    write_file(
        ps3_game_dir(f).join("NPUA80088DLC").join("PARAM.SFO"),
        "1234",
    );
    f.library.set(game(json!({
        "id": "rom:hdd",
        "source": "rom",
        "platformId": "ps3",
        "externalId": "PS3 HDD/dev_hdd0/game/NPUA80088",
        "romPath": text(&dir),
        "launch": { "kind": "emulator", "systemId": "ps3", "romPath": text(&dir) },
        "extra": { "directory": true, "ps3Kind": "psn", "ps3Hdd": true }
    })));
    dir
}

#[tokio::test]
async fn bins_an_installed_ps3_game_s_own_folder_and_its_dlc_only_when_asked() {
    let f = Fixture::new();
    let dir = installed_ps3(&f, "HG");
    let (service, io) = emulating(&f, FakeIo::default());
    let plan = service.plan("rom:hdd").await;
    assert_eq!(plan.kind, LocalDeletePlanKind::Files, "{:?}", plan.reason);
    assert_eq!(plan.paths, [text(&dir)]);
    assert_eq!(
        plan.updates_dlc.map(|extras| extras.paths),
        Some(vec![text(ps3_game_dir(&f).join("NPUA80088DLC"))])
    );
    // It is no disc image a recompilation could do without.
    assert!(matches!(
        service.image_plan("rom:hdd", NOT_RUNNING).await,
        Ok(ImagePlan::Refusal { .. })
    ));
    assert!(service.run("rom:hdd", None).await.ok);
    assert_eq!(io.trashed(), [text(&dir)]);
}

#[tokio::test]
async fn leaves_a_folder_of_the_hard_drive_that_is_no_game_any_more() {
    let f = Fixture::new();
    installed_ps3(&f, "GD");
    let (service, io) = emulating(&f, FakeIo::default());
    assert_eq!(
        service.plan("rom:hdd").await.kind,
        LocalDeletePlanKind::RemoveOnly
    );
    assert!(io.trashed().is_empty());
    // Nor one when the Emulation folder is not known.
    installed_ps3(&f, "HG");
    assert_eq!(
        f.plan("rom:hdd").await.kind,
        LocalDeletePlanKind::RemoveOnly
    );
}
