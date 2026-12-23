// Port of src/main/emulation/emulation-move.test.ts.
//
// PORT-NOTE: `vi.mock('../i18n', () => ({ tMain: (key) => key }))` has no counterpart: where the TypeScript compared
// a message with its translation key, these compare it with `t_main(key)`.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use self::support::*;
use super::emulation_move::{
    move_emulation_folder, staging_dir, MoveFolderMode, MoveFolderOptions, MoveOutcome, MovePhase,
    MoveProgressTick,
};
use super::emulation_move_service::JOURNAL_FILE;
use crate::i18n::t_main;
use playout_shared::api::Unsubscribe;
use playout_shared::emulation_move::{
    EmulationFolderOffer, EmulationMoveMode, EmulationMoveRequest, EmulationMoveRequestKind,
    EmulationMoveResult,
};

/// What the three test files of the Emulation folder move share: the file helpers the TypeScript tests wrote with
/// `fs`, the errors they injected, and the move service built over test settings.
pub(super) mod support {
    use std::future::Future;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, UNIX_EPOCH};

    use async_trait::async_trait;
    use futures::future::BoxFuture;
    use futures::FutureExt;
    use parking_lot::Mutex;

    use super::super::emulation_location::{ForbiddenKind, ForbiddenRoot};
    use super::super::emulation_move::{
        fs_hooks, utimes, CommitFn, CopyTotals, JournalPhase, LinkKind, MoveJournal,
    };
    use super::super::emulation_move_service::{
        create_emulation_move_service, EmulationMoveService, EmulationMoveServiceDeps,
        EmulationMoveSettings, JOURNAL_FILE,
    };
    use crate::logger::Logger;
    use crate::util::fs::{io_error_from_code, RenameFn};
    use playout_shared::defaults::default_settings;
    use playout_shared::emulation_move::EmulationMoveProgress;
    use playout_shared::types::{Settings, SettingsPatch};

    /// `Date.UTC(2024, 0, 1) / 1000`.
    pub const OLD: f64 = 1_704_067_200.0;
    /// `Date.UTC(2025, 0, 1) / 1000`.
    pub const NEW: f64 = 1_735_689_600.0;

    /// `fs.mkdtemp(join(tmpdir(), prefix))`; removed when dropped.
    pub fn temp(prefix: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(prefix)
            .tempdir()
            .expect("temp dir")
    }

    /// `fs.mkdir(path, { recursive: true })`.
    pub async fn mkdirs(path: impl AsRef<Path>) {
        tokio::fs::create_dir_all(path.as_ref())
            .await
            .expect("mkdir");
    }

    /// `fs.writeFile(path, data)`.
    pub async fn write(path: impl AsRef<Path>, data: impl AsRef<[u8]>) {
        tokio::fs::write(path.as_ref(), data.as_ref())
            .await
            .expect("write");
    }

    /// `fs.readFile(path, 'utf8').catch(() => null)`.
    pub async fn read(path: impl AsRef<Path>) -> Option<String> {
        tokio::fs::read_to_string(path.as_ref()).await.ok()
    }

    /// `fs.readFile(path, 'utf8')`.
    pub async fn read_text(path: impl AsRef<Path>) -> String {
        tokio::fs::read_to_string(path.as_ref())
            .await
            .expect("read")
    }

    /// `fs.utimes(path, secs, secs)`.
    pub async fn set_time(path: impl AsRef<Path>, secs: f64) {
        let time = UNIX_EPOCH + Duration::from_secs_f64(secs);
        utimes(path.as_ref(), time, time).await.expect("utimes");
    }

    /// The file's modified time in seconds.
    pub async fn mtime_secs(path: impl AsRef<Path>) -> f64 {
        let st = tokio::fs::metadata(path.as_ref()).await.expect("stat");
        st.modified()
            .expect("mtime")
            .duration_since(UNIX_EPOCH)
            .expect("after 1970")
            .as_secs_f64()
    }

    /// A file with its folder, its text and its time.
    pub async fn put(path: impl AsRef<Path>, text: &str, secs: f64) {
        let path = path.as_ref();
        mkdirs(path.parent().expect("parent")).await;
        write(path, text).await;
        set_time(path, secs).await;
    }

    /// `fs.symlink(target, link, 'junction')`.
    pub async fn junction(target: impl AsRef<Path>, link: impl AsRef<Path>) {
        fs_hooks::real_symlink(target.as_ref(), link.as_ref(), LinkKind::Junction)
            .await
            .expect("junction");
    }

    /// `fs.symlink(target, link, 'file')`.
    pub async fn file_link(target: impl AsRef<Path>, link: impl AsRef<Path>) {
        fs_hooks::real_symlink(target.as_ref(), link.as_ref(), LinkKind::File)
            .await
            .expect("file link");
    }

    /// `fs.lstat(path)` resolves.
    pub async fn exists(path: impl AsRef<Path>) -> bool {
        tokio::fs::symlink_metadata(path.as_ref()).await.is_ok()
    }

    /// `expect(fs.stat(path)).rejects.toThrow()`.
    pub async fn gone(path: impl AsRef<Path>) -> bool {
        tokio::fs::metadata(path.as_ref()).await.is_err()
    }

    /// `(await fs.lstat(path)).isSymbolicLink()`.
    pub async fn is_link(path: impl AsRef<Path>) -> bool {
        tokio::fs::symlink_metadata(path.as_ref())
            .await
            .expect("lstat")
            .file_type()
            .is_symlink()
    }

    /// `(await fs.stat(path)).isDirectory()`.
    pub async fn is_dir(path: impl AsRef<Path>) -> bool {
        tokio::fs::metadata(path.as_ref())
            .await
            .is_ok_and(|st| st.is_dir())
    }

    /// `fs.readdir(dir)`, sorted (NTFS lists a folder in that order; other file systems in any).
    pub async fn names(dir: impl AsRef<Path>) -> Vec<String> {
        let mut out: Vec<String> = fs_hooks::real_readdir(dir.as_ref())
            .await
            .expect("readdir")
            .into_iter()
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    /// `fs.readlink(path)` as text.
    pub async fn readlink(path: impl AsRef<Path>) -> String {
        tokio::fs::read_link(path.as_ref())
            .await
            .expect("readlink")
            .to_string_lossy()
            .into_owned()
    }

    /// Where a link points: no `\\?\` prefix, no trailing separator, lower case.
    pub async fn link_target_of(path: impl AsRef<Path>) -> String {
        let raw = readlink(path).await;
        let raw = raw
            .strip_prefix(r"\\?\")
            .or_else(|| raw.strip_prefix(r"\??\"))
            .unwrap_or(&raw);
        raw.trim_end_matches(['\\', '/']).to_lowercase()
    }

    /// `path.toLowerCase()`.
    pub fn lower(path: impl AsRef<Path>) -> String {
        path.as_ref().to_string_lossy().to_lowercase()
    }

    /// `String(path)`.
    pub fn text(path: impl AsRef<Path>) -> String {
        path.as_ref().to_string_lossy().into_owned()
    }

    /// `commit: async () => {}`.
    pub fn commit_ok() -> CommitFn {
        Arc::new(|| -> BoxFuture<'static, anyhow::Result<()>> { async { Ok(()) }.boxed() })
    }

    /// `commit: async () => { throw new Error(message) }`.
    pub fn commit_failing(message: &'static str) -> CommitFn {
        Arc::new(move || -> BoxFuture<'static, anyhow::Result<()>> {
            async move { Err(anyhow::anyhow!(message)) }.boxed()
        })
    }

    /// `vi.fn(async () => {})`: a commit and the number of times it was called.
    pub fn commit_counting() -> (CommitFn, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let commit: CommitFn = Arc::new(move || -> BoxFuture<'static, anyhow::Result<()>> {
            seen.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }.boxed()
        });
        (commit, calls)
    }

    /// A commit that runs `f`.
    pub fn commit_fn<F, Fut>(f: F) -> CommitFn
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        Arc::new(move || -> BoxFuture<'static, anyhow::Result<()>> { f().boxed() })
    }

    /// A `rename` seam that runs `f`.
    pub fn rename_fn<F, Fut>(f: F) -> RenameFn
    where
        F: Fn(PathBuf, PathBuf) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = io::Result<()>> + Send + 'static,
    {
        Arc::new(
            move |a: &Path, b: &Path| -> BoxFuture<'static, io::Result<()>> {
                f(a.to_path_buf(), b.to_path_buf()).boxed()
            },
        )
    }

    /// `(a, b) => fs.rename(a, b)` (the `fs.rename` a test may have replaced).
    pub fn plain_rename() -> RenameFn {
        rename_fn(|a, b| async move { fs_hooks::rename(&a, &b).await })
    }

    /// `/Old[\\/]?$/.test(path)`.
    pub fn is_the_old_folder(path: &Path) -> bool {
        let text = path.to_string_lossy();
        text.trim_end_matches(['\\', '/']).ends_with("Old")
            && text.len() - text.trim_end_matches(['\\', '/']).len() <= 1
    }

    /// Acts out another drive: the rename of the folder itself (named ...Old) fails as across volumes.
    pub fn exdev() -> RenameFn {
        rename_fn(|a, b| async move {
            if is_the_old_folder(&a) {
                return Err(io_error_from_code("EXDEV"));
            }
            fs_hooks::rename(&a, &b).await
        })
    }

    /// Acts out another drive for the folder `from` itself (`if (a === from) throw EXDEV`).
    pub fn exdev_for(from: &Path) -> RenameFn {
        let from = from.to_path_buf();
        rename_fn(move |a, b| {
            let from = from.clone();
            async move {
                if a == from {
                    return Err(io_error_from_code("EXDEV"));
                }
                fs_hooks::rename(&a, &b).await
            }
        })
    }

    // PORT-NOTE: the injected errors carry their Node text but no system error code: `rename_retry` then does not
    // wait and try again on them (with the code it would, twenty times, for the same outcome).

    /// `Object.assign(new Error('EBUSY: resource busy or locked, rename'), { code: 'EBUSY' })`.
    pub fn busy_error() -> io::Error {
        io::Error::other("EBUSY: resource busy or locked, rename")
    }

    /// `Object.assign(new Error('EPERM: operation not permitted, symlink'), { code: 'EPERM' })`.
    pub fn eperm_error() -> io::Error {
        io::Error::other("EPERM: operation not permitted, symlink")
    }

    /// `Object.assign(new Error(`EIO: injected, ${what}`), { code: 'EIO' })`.
    pub fn eio(what: &str) -> io::Error {
        io::Error::other(format!("EIO: injected, {what}"))
    }

    /// `journal: { write: async (p) => void phases.push(p) }`.
    #[derive(Default)]
    pub struct PhaseJournal {
        pub phases: Mutex<Vec<JournalPhase>>,
    }

    #[async_trait]
    impl MoveJournal for PhaseJournal {
        async fn write(
            &self,
            phase: JournalPhase,
            _copy: Option<CopyTotals>,
        ) -> anyhow::Result<()> {
            self.phases.lock().push(phase);
            Ok(())
        }
    }

    /// The message of a call that must fail (`expect(...).rejects.toThrow(...)`).
    pub fn failure<T>(result: anyhow::Result<T>) -> String {
        match result {
            Ok(_) => panic!("the call should have failed"),
            Err(err) => err.to_string(),
        }
    }

    /// A promise that never settles (`new Promise(() => undefined)`: "the process dies here").
    pub async fn never<T>() -> T {
        futures::future::pending::<T>().await
    }

    /// `new Promise((r) => setTimeout(r, ms))`.
    pub async fn pause(ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }

    /// The settings the service reads and switches: `settingsWith(emulationDir, saves)`.
    pub struct TestSettings {
        settings: Mutex<Settings>,
        /// What `tryFlush` answers (false: settings.json cannot be written).
        saves: bool,
        /// `tryFlush` calls.
        pub flushes: AtomicUsize,
    }

    impl TestSettings {
        /// `settings.get().library.emulationDir`.
        pub fn emulation_dir(&self) -> Option<PathBuf> {
            self.settings
                .lock()
                .library
                .emulation_dir
                .clone()
                .map(PathBuf::from)
        }
    }

    #[async_trait]
    impl EmulationMoveSettings for TestSettings {
        fn get(&self) -> Settings {
            self.settings.lock().clone()
        }

        fn update(&self, patch: SettingsPatch) {
            if let Some(library) = &patch.library {
                library.apply_to(&mut self.settings.lock().library);
            }
        }

        async fn try_flush(&self) -> bool {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            self.saves
        }
    }

    /// `settingsWith(emulationDir)`.
    pub fn settings_with(emulation_dir: impl AsRef<Path>) -> Arc<TestSettings> {
        settings_saving(emulation_dir, true)
    }

    /// `settingsWith(emulationDir, saves)`.
    pub fn settings_saving(emulation_dir: impl AsRef<Path>, saves: bool) -> Arc<TestSettings> {
        let mut settings = default_settings();
        settings.library.emulation_dir = Some(text(emulation_dir));
        Arc::new(TestSettings {
            settings: Mutex::new(settings),
            saves,
            flushes: AtomicUsize::new(0),
        })
    }

    /// `busy: async () => null`.
    pub fn never_busy() -> BusyFn {
        Arc::new(|_from: &Path| -> BoxFuture<'static, Option<String>> { async { None }.boxed() })
    }

    /// The service's `busy` seam.
    pub type BusyFn = Arc<dyn Fn(&Path) -> BoxFuture<'static, Option<String>> + Send + Sync>;
    /// The service's `beforeSwitch` and `afterSwitch` seams.
    pub type SwitchFn =
        Arc<dyn Fn(&Path, &Path) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

    /// A `busy` seam that runs `f`.
    pub fn busy_fn<F, Fut>(f: F) -> BusyFn
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Option<String>> + Send + 'static,
    {
        Arc::new(move |_from: &Path| -> BoxFuture<'static, Option<String>> { f().boxed() })
    }

    /// `vi.fn(async () => undefined)` for `beforeSwitch` / `afterSwitch`: the seam and the calls it saw.
    pub fn switch_recording() -> (SwitchFn, Arc<Mutex<Vec<(PathBuf, PathBuf)>>>) {
        let calls: Arc<Mutex<Vec<(PathBuf, PathBuf)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let seam: SwitchFn = Arc::new(
            move |from: &Path, to: &Path| -> BoxFuture<'static, anyhow::Result<()>> {
                seen.lock().push((from.to_path_buf(), to.to_path_buf()));
                async { Ok(()) }.boxed()
            },
        );
        (seam, calls)
    }

    /// A `beforeSwitch` / `afterSwitch` seam that runs `f`.
    pub fn switch_fn<F, Fut>(f: F) -> SwitchFn
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        Arc::new(
            move |_from: &Path, _to: &Path| -> BoxFuture<'static, anyhow::Result<()>> {
                f().boxed()
            },
        )
    }

    /// The deps every test's service starts from: data in `<dir>\appdata`, Documents in `<dir>\Documents`, never
    /// busy, a silent log, every progress event. `install`: `<dir>\PlayOut` is refused as the install folder too
    /// (emulation-move.test.ts and the safety tests; the regressions refuse only the data folder).
    pub fn service_deps(
        dir: &Path,
        settings: Arc<TestSettings>,
        install: bool,
    ) -> EmulationMoveServiceDeps {
        let mut roots = Vec::new();
        if install {
            roots.push(ForbiddenRoot {
                path: dir.join("PlayOut"),
                kind: ForbiddenKind::Install,
            });
        }
        roots.push(ForbiddenRoot {
            path: dir.join("appdata"),
            kind: ForbiddenKind::Data,
        });
        EmulationMoveServiceDeps {
            settings,
            user_data: dir.join("appdata"),
            documents: dir.join("Documents"),
            forbidden: Arc::new(move || roots.clone()),
            busy: never_busy(),
            hold_sync: None,
            before_switch: None,
            after_switch: None,
            emit: Arc::new(|_progress: EmulationMoveProgress| {}),
            log: Logger::silent(),
            rename: None,
            free_bytes: None,
            same_drive: None,
            progress_every_ms: Some(0),
        }
    }

    /// `createEmulationMoveService(deps)`.
    pub fn service(deps: EmulationMoveServiceDeps) -> Arc<EmulationMoveService> {
        Arc::new(create_emulation_move_service(deps))
    }

    /// `<dir>\appdata\emulation-move.json`.
    pub fn journal_path(dir: &Path) -> PathBuf {
        dir.join("appdata").join(JOURNAL_FILE)
    }

    /// The journal's text, 'none' when there is no journal.
    pub async fn journal_text(dir: &Path) -> String {
        read(journal_path(dir))
            .await
            .unwrap_or_else(|| "none".to_string())
    }

    /// `JSON.parse(await journalText())`.
    pub async fn journal_json(dir: &Path) -> serde_json::Value {
        serde_json::from_str(&journal_text(dir).await).expect("the journal is JSON")
    }

    /// Writes the journal a closed PlayOut left (`JSON.stringify(record)`).
    pub async fn journal(dir: &Path, record: serde_json::Value) {
        mkdirs(dir.join("appdata")).await;
        write(journal_path(dir), record.to_string()).await;
    }
}

/// An Emulation folder: saves, a ROM, and RPCS3's savedata junction into its own saves folder.
async fn make_emulation(root: &Path, outside: &Path) {
    mkdirs(root.join("saves").join("rpcs3").join("saves")).await;
    mkdirs(root.join("roms").join("snes")).await;
    mkdirs(root.join("Updates and DLC").join("PS3").join("home")).await;
    let slot = root
        .join("saves")
        .join("rpcs3")
        .join("saves")
        .join("slot1.dat");
    write(&slot, "save-data").await;
    write(root.join("roms").join("snes").join("game.sfc"), "rom-bytes").await;
    write(root.join(".playout-sync-id"), "abc").await;
    set_time(&slot, OLD).await;
    junction(
        root.join("saves").join("rpcs3").join("saves"),
        root.join("Updates and DLC")
            .join("PS3")
            .join("home")
            .join("savedata"),
    )
    .await;
    // A link to a folder outside (roms of another drive): kept pointing there, never followed.
    mkdirs(outside).await;
    write(outside.join("big.iso"), "outside").await;
    junction(outside, root.join("roms").join("ps2")).await;
}

fn plain(renamed: bool, left_in_old: i64, kept_older: i64) -> MoveOutcome {
    MoveOutcome {
        renamed,
        left_in_old,
        kept_older,
        cleanup_unfinished: None,
    }
}

// describe('moving the Emulation folder')

#[tokio::test]
async fn same_drive_renames_and_re_points_the_links_inside_it() {
    let tmp = temp("playout-move-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    make_emulation(&from, &dir.join("Other")).await;
    let (commit, calls) = commit_counting();
    let out = move_emulation_folder(
        &from,
        &to,
        MoveFolderOptions {
            mode: MoveFolderMode::Move,
            commit,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(out, plain(true, 0, 0));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(gone(&from).await);
    assert_eq!(
        read_text(
            to.join("saves")
                .join("rpcs3")
                .join("saves")
                .join("slot1.dat")
        )
        .await,
        "save-data"
    );
    let savedata = to
        .join("Updates and DLC")
        .join("PS3")
        .join("home")
        .join("savedata");
    assert!(is_link(&savedata).await);
    assert_eq!(
        link_target_of(&savedata).await,
        lower(to.join("saves").join("rpcs3").join("saves"))
    );
    assert_eq!(
        link_target_of(to.join("roms").join("ps2")).await,
        lower(dir.join("Other"))
    );
}

#[tokio::test]
async fn other_drive_copies_with_file_times_makes_the_links_again_then_removes_the_old_folder() {
    let tmp = temp("playout-move-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    make_emulation(&from, &dir.join("Other")).await;
    let journal = Arc::new(PhaseJournal::default());
    let (from_seen, to_seen) = (from.clone(), to.clone());
    let out = move_emulation_folder(
        &from,
        &to,
        MoveFolderOptions {
            mode: MoveFolderMode::Move,
            commit: commit_fn(move || {
                let (from, to) = (from_seen.clone(), to_seen.clone());
                async move {
                    // The switch happens with the copy complete and the old folder still whole.
                    assert_eq!(
                        read_text(to.join("roms").join("snes").join("game.sfc")).await,
                        "rom-bytes"
                    );
                    assert_eq!(
                        read_text(from.join("roms").join("snes").join("game.sfc")).await,
                        "rom-bytes"
                    );
                    Ok(())
                }
            }),
            rename: Some(exdev()),
            journal: Some(journal.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(out, plain(false, 0, 0));
    let phases: Vec<&str> = journal.phases.lock().iter().map(|p| p.as_str()).collect();
    assert_eq!(phases, ["renamed", "copying", "copied", "cleaning"]);
    assert!(gone(&from).await);
    assert!(gone(staging_dir(&to)).await);
    let slot = to
        .join("saves")
        .join("rpcs3")
        .join("saves")
        .join("slot1.dat");
    assert_eq!(mtime_secs(&slot).await.round(), OLD);
    let savedata = to
        .join("Updates and DLC")
        .join("PS3")
        .join("home")
        .join("savedata");
    assert!(is_link(&savedata).await);
    assert_eq!(
        link_target_of(&savedata).await,
        lower(to.join("saves").join("rpcs3").join("saves"))
    );
    // The outside link was made again, not followed: its files were neither copied nor deleted.
    assert!(is_link(to.join("roms").join("ps2")).await);
    assert_eq!(
        read_text(dir.join("Other").join("big.iso")).await,
        "outside"
    );
    assert_eq!(read_text(to.join(".playout-sync-id")).await, "abc");
}

#[tokio::test]
async fn a_failed_switch_puts_everything_back_other_drive_the_old_folder_stays_the_copy_goes() {
    let tmp = temp("playout-move-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    make_emulation(&from, &dir.join("Other")).await;
    let message = failure(
        move_emulation_folder(
            &from,
            &to,
            MoveFolderOptions {
                mode: MoveFolderMode::Move,
                commit: commit_failing("settings could not be saved"),
                rename: Some(exdev()),
                ..Default::default()
            },
        )
        .await,
    );
    assert!(message.contains("settings could not be saved"), "{message}");
    assert_eq!(
        read_text(from.join("roms").join("snes").join("game.sfc")).await,
        "rom-bytes"
    );
    assert!(gone(&to).await);
    assert!(gone(staging_dir(&to)).await);
    assert_eq!(
        read_text(dir.join("Other").join("big.iso")).await,
        "outside"
    );
}

#[tokio::test]
async fn a_failed_switch_puts_everything_back_same_drive_links_included() {
    let tmp = temp("playout-move-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    make_emulation(&from, &dir.join("Other")).await;
    let message = failure(
        move_emulation_folder(
            &from,
            &to,
            MoveFolderOptions {
                mode: MoveFolderMode::Move,
                commit: commit_failing("no"),
                ..Default::default()
            },
        )
        .await,
    );
    assert!(message.contains("no"), "{message}");
    assert!(gone(&to).await);
    let savedata = from
        .join("Updates and DLC")
        .join("PS3")
        .join("home")
        .join("savedata");
    assert_eq!(
        link_target_of(&savedata).await,
        lower(from.join("saves").join("rpcs3").join("saves"))
    );
}

#[tokio::test]
async fn cancel_mid_copy_nothing_moved_no_partial_copy() {
    let tmp = temp("playout-move-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    make_emulation(&from, &dir.join("Other")).await;
    let abort = CancellationToken::new();
    let signal = abort.clone();
    let result = move_emulation_folder(
        &from,
        &to,
        MoveFolderOptions {
            mode: MoveFolderMode::Move,
            signal: Some(abort.clone()),
            commit: commit_ok(),
            rename: Some(exdev()),
            on_progress: Some(Arc::new(move |tick: MoveProgressTick| {
                if tick.phase == MovePhase::Copying && tick.files_done >= 1 {
                    signal.cancel();
                }
            })),
            ..Default::default()
        },
    )
    .await;
    assert!(result.is_err());
    assert!(gone(staging_dir(&to)).await);
    assert!(gone(&to).await);
    assert_eq!(
        read_text(from.join("roms").join("snes").join("game.sfc")).await,
        "rom-bytes"
    );
}

#[tokio::test]
async fn merge_into_a_non_empty_folder_adds_what_is_missing_never_overwrites_a_newer_file() {
    let tmp = temp("playout-move-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("Target");
    mkdirs(from.join("saves")).await;
    mkdirs(to.join("saves")).await;
    write(from.join("saves").join("a.sav"), "old-a").await;
    write(to.join("saves").join("a.sav"), "new-a").await;
    set_time(from.join("saves").join("a.sav"), OLD).await;
    set_time(to.join("saves").join("a.sav"), NEW).await;
    write(from.join("saves").join("b.sav"), "newer-b").await;
    write(to.join("saves").join("b.sav"), "older-b").await;
    set_time(from.join("saves").join("b.sav"), NEW).await;
    set_time(to.join("saves").join("b.sav"), OLD).await;
    write(from.join("saves").join("c.sav"), "only-old").await;
    let out = move_emulation_folder(
        &from,
        &to,
        MoveFolderOptions {
            mode: MoveFolderMode::Merge,
            commit: commit_ok(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(read_text(to.join("saves").join("a.sav")).await, "new-a");
    assert_eq!(read_text(to.join("saves").join("b.sav")).await, "newer-b");
    assert_eq!(
        read_text(to.join("saves").join("b.sav.playout-old")).await,
        "older-b"
    );
    assert_eq!(read_text(to.join("saves").join("c.sav")).await, "only-old");
    // The older a.sav stays in the old folder; everything else left it.
    assert_eq!(out, plain(false, 1, 1));
    assert_eq!(names(from.join("saves")).await, ["a.sav"]);
}

#[tokio::test]
async fn merge_a_failed_switch_undoes_every_change_in_the_target() {
    let tmp = temp("playout-move-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("Target");
    mkdirs(from.join("saves")).await;
    mkdirs(to.join("saves")).await;
    write(from.join("saves").join("b.sav"), "newer-b").await;
    write(to.join("saves").join("b.sav"), "older-b").await;
    set_time(from.join("saves").join("b.sav"), NEW).await;
    set_time(to.join("saves").join("b.sav"), OLD).await;
    write(from.join("saves").join("c.sav"), "only-old").await;
    let message = failure(
        move_emulation_folder(
            &from,
            &to,
            MoveFolderOptions {
                mode: MoveFolderMode::Merge,
                commit: commit_failing("no"),
                ..Default::default()
            },
        )
        .await,
    );
    assert!(message.contains("no"), "{message}");
    assert_eq!(names(to.join("saves")).await, ["b.sav"]);
    assert_eq!(read_text(to.join("saves").join("b.sav")).await, "older-b");
    assert_eq!(names(from.join("saves")).await, ["b.sav", "c.sav"]);
}

// describe('the move service')

struct Fixture {
    svc: Arc<super::emulation_move_service::EmulationMoveService>,
    settings: Arc<TestSettings>,
    events: Arc<Mutex<Vec<String>>>,
}

/// The service over `emulation_dir`, its deps changed by `extra`.
fn fixture(
    dir: &Path,
    emulation_dir: &Path,
    extra: impl FnOnce(&mut super::emulation_move_service::EmulationMoveServiceDeps),
) -> Fixture {
    let settings = settings_with(emulation_dir);
    let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let mut deps = service_deps(dir, settings.clone(), true);
    let seen = events.clone();
    deps.emit = Arc::new(move |progress| seen.lock().push(progress.phase.as_str().to_string()));
    extra(&mut deps);
    Fixture {
        svc: service(deps),
        settings,
        events,
    }
}

fn request(kind: EmulationMoveRequestKind, picked: Option<&Path>) -> EmulationMoveRequest {
    EmulationMoveRequest {
        kind,
        picked: picked.map(text),
    }
}

#[tokio::test]
async fn refuses_the_install_and_data_folders() {
    let tmp = temp("playout-move-");
    let dir = tmp.path();
    let from = dir.join("Documents").join("Emulation");
    mkdirs(&from).await;
    let Fixture { svc, .. } = fixture(dir, &from, |_| {});
    let plan = svc
        .plan(request(
            EmulationMoveRequestKind::Generate,
            Some(&dir.join("PlayOut").join("Stuff")),
        ))
        .await
        .unwrap();
    assert_eq!(
        plan.blocked,
        Some(t_main("mainEmulationMove.blocked.install", None))
    );
    let data = svc
        .plan(request(
            EmulationMoveRequestKind::Choose,
            Some(&dir.join("APPDATA").join("Emulation")),
        ))
        .await
        .unwrap();
    assert_eq!(
        data.blocked,
        Some(t_main("mainEmulationMove.blocked.data", None))
    );
    let refused = format!("{}\\", text(dir.join("playout").join("Emulation")));
    let message = failure(svc.validate(Some(refused.as_str())));
    assert!(
        message.contains(&t_main("mainEmulationMove.blocked.install", None)),
        "{message}"
    );
    assert!(svc
        .validate(Some(text(dir.join("Elsewhere")).as_str()))
        .is_ok());
}

#[tokio::test]
async fn refuses_while_a_game_or_an_emulator_runs_and_moves_nothing() {
    let tmp = temp("playout-move-");
    let dir = tmp.path();
    let from = dir.join("Documents").join("Emulation");
    mkdirs(from.join("saves")).await;
    write(from.join("saves").join("x.sav"), "x").await;
    let Fixture { svc, settings, .. } = fixture(dir, &from, |deps| {
        deps.busy = busy_fn(|| async { Some("busy: RPCS3 is running".to_string()) });
    });
    let plan = svc
        .plan(request(
            EmulationMoveRequestKind::Generate,
            Some(&dir.join("D")),
        ))
        .await
        .unwrap();
    assert_eq!(plan.blocked.as_deref(), Some("busy: RPCS3 is running"));
    let message = failure(svc.start(&plan.to, EmulationMoveMode::Move).await);
    assert!(message.contains("busy: RPCS3 is running"), "{message}");
    assert_eq!(settings.emulation_dir(), Some(from.clone()));
    assert_eq!(read_text(from.join("saves").join("x.sav")).await, "x");
}

#[tokio::test]
async fn moves_switches_the_setting_holds_the_sync_meanwhile_and_reports_the_size() {
    let tmp = temp("playout-move-");
    let dir = tmp.path();
    let from = dir.join("Documents").join("Emulation");
    mkdirs(from.join("saves")).await;
    write(from.join("saves").join("x.sav"), "12345").await;
    let holds = Arc::new(AtomicUsize::new(0));
    let releases = Arc::new(AtomicUsize::new(0));
    let (before, before_calls) = switch_recording();
    let (after, after_calls) = switch_recording();
    let (held, released) = (holds.clone(), releases.clone());
    let Fixture {
        svc,
        settings,
        events,
    } = fixture(dir, &from, move |deps| {
        deps.hold_sync = Some(Arc::new(move || -> Unsubscribe {
            held.fetch_add(1, Ordering::SeqCst);
            let released = released.clone();
            Box::new(move || {
                released.fetch_add(1, Ordering::SeqCst);
            })
        }));
        deps.before_switch = Some(before);
        deps.after_switch = Some(after);
    });
    let plan = svc
        .plan(request(
            EmulationMoveRequestKind::Generate,
            Some(&dir.join("Games")),
        ))
        .await
        .unwrap();
    assert_eq!(plan.to, text(dir.join("Games").join("Emulation")));
    assert_eq!(plan.blocked, None);
    assert!(plan.has_content);
    assert_eq!(plan.bytes, 5);
    assert_eq!(plan.files, 1);
    assert!(plan.same_drive);
    assert!(!plan.target_has_content);
    let result = svc.start(&plan.to, EmulationMoveMode::Move).await.unwrap();
    assert_eq!(
        result,
        EmulationMoveResult {
            dir: plan.to.clone(),
            moved: true,
            left_in_old: 0,
            kept_older: 0,
        }
    );
    let to = Path::new(&plan.to).to_path_buf();
    assert_eq!(settings.emulation_dir(), Some(to.clone()));
    assert!(settings.flushes.load(Ordering::SeqCst) > 0);
    assert!(before_calls.lock().contains(&(from.clone(), to.clone())));
    assert!(after_calls.lock().contains(&(from.clone(), to.clone())));
    assert_eq!(holds.load(Ordering::SeqCst), 1);
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    assert_eq!(events.lock().last().map(String::as_str), Some("done"));
    assert_eq!(read_text(to.join("saves").join("x.sav")).await, "12345");
    assert!(gone(dir.join("appdata").join(JOURNAL_FILE)).await);
}

// PORT-NOTE: added. TS `finally`: a move that throws half-way is over, and the sync goes on.
#[tokio::test]
async fn a_move_that_panics_fails_and_does_not_count_as_under_way() {
    let tmp = temp("playout-move-");
    let dir = tmp.path();
    let from = dir.join("Documents").join("Emulation");
    mkdirs(from.join("saves")).await;
    let caught = Arc::new(AtomicUsize::new(0));
    let releases = Arc::new(AtomicUsize::new(0));
    let (seen, released) = (caught.clone(), releases.clone());
    let Fixture { svc, settings, .. } = fixture(dir, &from, move |deps| {
        deps.hold_sync = Some(Arc::new(move || -> Unsubscribe {
            let released = released.clone();
            Box::new(move || {
                released.fetch_add(1, Ordering::SeqCst);
            })
        }));
        deps.before_switch = Some(switch_fn(move || {
            let seen = seen.clone();
            async move {
                // What the panic hook asks: this one must not end PlayOut.
                if playout_shared::panics::is_caught() {
                    seen.fetch_add(1, Ordering::SeqCst);
                    panic!("a dependency broke");
                }
                Ok(())
            }
        }));
    });
    let to = text(dir.join("Games").join("Emulation"));
    let message = failure(svc.start(&to, EmulationMoveMode::Switch).await);
    assert_eq!(message, "the Emulation folder move stopped unexpectedly");
    assert_eq!(caught.load(Ordering::SeqCst), 1);
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    assert!(!svc.moving());
    assert_eq!(settings.emulation_dir(), Some(from));
}

#[tokio::test]
async fn a_non_empty_target_use_as_it_is_switches_without_moving_anything() {
    let tmp = temp("playout-move-");
    let dir = tmp.path();
    let from = dir.join("Documents").join("Emulation");
    let target = dir.join("D").join("Emulation");
    mkdirs(from.join("saves")).await;
    write(from.join("saves").join("x.sav"), "x").await;
    mkdirs(target.join("roms")).await;
    let Fixture { svc, settings, .. } = fixture(dir, &from, |_| {});
    let plan = svc
        .plan(request(EmulationMoveRequestKind::Choose, Some(&target)))
        .await
        .unwrap();
    assert_eq!(plan.to, text(&target));
    assert!(plan.target_has_content);
    assert!(plan.target_is_emulation);
    let result = svc
        .start(&plan.to, EmulationMoveMode::Switch)
        .await
        .unwrap();
    assert!(!result.moved);
    assert_eq!(settings.emulation_dir(), Some(target.clone()));
    assert_eq!(read_text(from.join("saves").join("x.sav")).await, "x");
}

#[tokio::test]
async fn the_default_is_documents_emulation() {
    let tmp = temp("playout-move-");
    let dir = tmp.path();
    let from = dir.join("appdata").join("Emulation");
    mkdirs(&from).await;
    let Fixture { svc, .. } = fixture(dir, &from, |_| {});
    let plan = svc
        .plan(request(EmulationMoveRequestKind::Default, None))
        .await
        .unwrap();
    assert_eq!(plan.to, text(dir.join("Documents").join("Emulation")));
}

#[tokio::test]
async fn startup_recovery_a_copy_cut_short_is_removed_a_checked_copy_is_finished() {
    let tmp = temp("playout-move-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New");
    mkdirs(staging_dir(&to).join("saves")).await;
    mkdirs(dir.join("appdata")).await;
    mkdirs(from.join("saves")).await;
    let journal_file = journal_path(dir);
    journal(
        dir,
        serde_json::json!({ "from": text(&from), "to": text(&to), "mode": "move", "phase": "copying" }),
    )
    .await;
    let a = fixture(dir, &from, |_| {});
    a.svc.recover().await.unwrap();
    assert!(gone(staging_dir(&to)).await);
    assert_eq!(a.settings.emulation_dir(), Some(from.clone()));
    assert!(gone(&journal_file).await);

    mkdirs(to.join("saves")).await;
    journal(
        dir,
        serde_json::json!({ "from": text(&from), "to": text(&to), "mode": "move", "phase": "copied" }),
    )
    .await;
    let b = fixture(dir, &from, |_| {});
    b.svc.recover().await.unwrap();
    assert_eq!(b.settings.emulation_dir(), Some(to.clone()));
    assert!(gone(&from).await);
    assert!(is_dir(to.join("saves")).await);
}

#[tokio::test]
async fn offers_once_to_move_an_emulation_folder_that_is_inside_the_install_folder() {
    let tmp = temp("playout-move-");
    let dir = tmp.path();
    let inside = dir.join("PlayOut").join("Emulation");
    mkdirs(&inside).await;
    let Fixture { svc, .. } = fixture(dir, &inside, |_| {});
    assert_eq!(
        svc.offer().await,
        Some(EmulationFolderOffer {
            current: text(&inside),
            suggested: text(dir.join("Documents").join("Emulation")),
        })
    );
    // The folder in use may stay where it is until it is moved.
    assert!(svc.validate(Some(text(&inside).as_str())).is_ok());
    svc.answer_offer().await.unwrap();
    assert_eq!(svc.offer().await, None);
    let outside = fixture(dir, &dir.join("Documents").join("Emulation"), |_| {});
    assert_eq!(outside.svc.offer().await, None);
}
