use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;

use super::pcsx2_game_list::{
    cached_modified, ensure_pcsx2_game_listed, folder_covered, list_pcsx2_games,
    pcsx2_games_needing_work, pcsx2_scannable, restore_after_scan, FileStamp, GameListResult,
    GamesNeedingWork, IsRunning, ListPcsx2GamesOptions, NowFn, Pcsx2GameListDeps, ReadDeps,
    SleepFn, StartHidden, StatFn, RESTORE_MARKER, UNLISTED_FILE,
};
use super::pcsx2_memory_cards_tests::LogLines;
use super::presets::types::HiddenProcess;
use crate::logger::{create_logger, Logger};

const INI: &str =
    "[UI]\nSettingsVersion = 1\nStartBigPictureMode = true\n\n[Folders]\nCache = cache\n";

/// One test's folders (the original's `beforeEach`), and the lines logged while it runs.
struct T {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    emu: PathBuf,
    ini: PathBuf,
    cache: PathBuf,
    roms: PathBuf,
    rom: PathBuf,
    logs: LogLines,
    _capture: tracing::subscriber::DefaultGuard,
}

fn setup() -> T {
    let logs = LogLines::default();
    let capture = tracing::subscriber::set_default(logs.clone());
    let tmp = tempfile::Builder::new()
        .prefix("playout-pcsx2-list-")
        .tempdir()
        .unwrap();
    let dir = tmp.path().to_path_buf();
    let emu = dir.join("PCSX2");
    let ini = emu.join("inis").join("PCSX2.ini");
    let cache = emu.join("cache").join("gamelist.cache");
    let roms = dir.join("Emulation").join("roms").join("ps2");
    let rom = roms.join("007 - From Russia with Love (USA).chd");
    std::fs::create_dir_all(emu.join("inis")).unwrap();
    std::fs::create_dir_all(emu.join("cache")).unwrap();
    std::fs::create_dir_all(&roms).unwrap();
    std::fs::write(&rom, "disc").unwrap();
    std::fs::write(&ini, INI).unwrap();
    T {
        _tmp: tmp,
        dir,
        emu,
        ini,
        cache,
        roms,
        rom,
        logs,
        _capture: capture,
    }
}

fn log() -> Logger {
    create_logger("pcsx2-list-test")
}

fn text(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap()
}

fn str_bytes(s: &str) -> Vec<u8> {
    let mut out = (s.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(s.as_bytes());
    out
}

/// One cache record as PCSX2 2.8.2 writes it (GameList.cpp WriteEntryToCache).
fn record(path: &str, modified: i64) -> Vec<u8> {
    let mut tail = vec![0u8; 2 + 8 + 8 + 4 + 1];
    tail[0] = 0; // type: PS2 disc
    tail[1] = 1; // region
    tail[2..10].copy_from_slice(&2_000_000_000u64.to_le_bytes()); // size
    tail[10..18].copy_from_slice(&(modified as u64).to_le_bytes());
    tail[18..22].copy_from_slice(&0x1234abcdu32.to_le_bytes()); // CRC
    tail[22] = 5;
    let mut out = str_bytes(path);
    out.extend(str_bytes("SLUS-21282"));
    out.extend(str_bytes("007 - From Russia with Love"));
    out.extend(str_bytes(""));
    out.extend(str_bytes(""));
    out.extend(tail);
    out
}

/// A whole cache: signature and version 34, then the records.
fn cache_of(records: &[Vec<u8>]) -> Vec<u8> {
    let mut out = 0x45434c47u32.to_le_bytes().to_vec();
    out.extend(34u32.to_le_bytes());
    for r in records {
        out.extend_from_slice(r);
    }
    out
}

fn mtime_of(file: &Path) -> i64 {
    std::fs::metadata(file)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// `utimes(file, later, later)` with later = a minute from now.
fn touch_a_minute_later(file: &Path) {
    std::fs::OpenOptions::new()
        .write(true)
        .open(file)
        .unwrap()
        .set_modified(SystemTime::now() + Duration::from_secs(60))
        .unwrap();
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

// --- a fake hidden process -----------------------------------------------------------------------------------

struct FakeProcess {
    pid: Option<u32>,
    exited: Shared<BoxFuture<'static, Option<i32>>>,
    on_stop: Box<dyn Fn() + Send + Sync>,
    on_close: Box<dyn Fn() + Send + Sync>,
}

#[async_trait]
impl HiddenProcess for FakeProcess {
    async fn exited(&self) -> Option<i32> {
        self.exited.clone().await
    }

    fn pid(&self) -> Option<u32> {
        self.pid
    }

    async fn stop(&self) {
        (self.on_stop)()
    }

    async fn close(&self) {
        (self.on_close)()
    }
}

/// The original's `{ pid, exited, stop, close }` object literal.
fn hidden(
    pid: Option<u32>,
    exited: BoxFuture<'static, Option<i32>>,
    on_stop: impl Fn() + Send + Sync + 'static,
    on_close: impl Fn() + Send + Sync + 'static,
) -> Box<dyn HiddenProcess> {
    Box::new(FakeProcess {
        pid,
        exited: exited.shared(),
        on_stop: Box::new(on_stop),
        on_close: Box::new(on_close),
    })
}

/// A promise of the exit code and what resolves it (once).
fn exit_promise() -> (
    BoxFuture<'static, Option<i32>>,
    Arc<dyn Fn(Option<i32>) + Send + Sync>,
) {
    let (tx, rx) = futures::channel::oneshot::channel::<Option<i32>>();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let resolve = move |code: Option<i32>| {
        if let Some(tx) = tx.lock().take() {
            let _ = tx.send(code);
        }
    };
    (
        async move {
            match rx.await {
                Ok(code) => code,
                Err(_) => futures::future::pending().await,
            }
        }
        .boxed(),
        Arc::new(resolve),
    )
}

struct FakePcsx2 {
    start: StartHidden,
    started: Arc<Mutex<Vec<Vec<String>>>>,
    ini_while_running: Arc<Mutex<Vec<String>>>,
}

/// A hidden PCSX2: scans (writes a cache with a current record of each of `listing`) after `scan_ms`, and exits when
/// asked to close.
fn fake_pcsx2_listing(t: &T, scan_ms: Option<u64>, listing: Vec<PathBuf>) -> FakePcsx2 {
    let started: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let ini_while_running: Arc<Mutex<Vec<String>>> = Arc::default();
    let (ini, cache) = (t.ini.clone(), t.cache.clone());
    let (started_in, ini_in) = (started.clone(), ini_while_running.clone());
    let start: StartHidden = Arc::new(move |file, args, _options| {
        let mut call = vec![text(file)];
        call.extend(args.iter().cloned());
        started_in.lock().push(call);
        let (exited, resolve_exit) = exit_promise();
        if let Ok(t) = std::fs::read_to_string(&ini) {
            ini_in.lock().push(t);
        }
        let timer = scan_ms.map(|ms| {
            let (cache, listing) = (cache.clone(), listing.clone());
            tokio::spawn(async move {
                if ms > 0 {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
                let records: Vec<Vec<u8>> = listing
                    .iter()
                    .map(|rom| record(&text(rom), mtime_of(rom)))
                    .collect();
                std::fs::write(&cache, cache_of(&records)).unwrap();
            })
            .abort_handle()
        });
        let (timer_stop, resolve_stop) = (timer.clone(), resolve_exit.clone());
        hidden(
            None,
            exited,
            move || {
                if let Some(timer) = &timer_stop {
                    timer.abort();
                }
                resolve_stop(None);
            },
            move || {
                if let Some(timer) = &timer {
                    timer.abort();
                }
                resolve_exit(Some(0));
            },
        )
    });
    FakePcsx2 {
        start,
        started,
        ini_while_running,
    }
}

fn fake_pcsx2(t: &T, scan_ms: Option<u64>) -> FakePcsx2 {
    fake_pcsx2_listing(t, scan_ms, vec![t.rom.clone()])
}

fn running(value: bool) -> IsRunning {
    Arc::new(move || Box::pin(async move { value }))
}

/// `vi.fn(async () => value)`: counts its calls.
fn counted_running(calls: &Arc<AtomicUsize>, value: &Arc<AtomicBool>) -> IsRunning {
    let (calls, value) = (calls.clone(), value.clone());
    Arc::new(move || {
        calls.fetch_add(1, Ordering::SeqCst);
        let value = value.load(Ordering::SeqCst);
        Box::pin(async move { value })
    })
}

fn deps(t: &T) -> Pcsx2GameListDeps {
    Pcsx2GameListDeps {
        emu_dir: t.emu.clone(),
        exe: t.emu.join("pcsx2-qt.exe"),
        rom: t.rom.clone(),
        log: log(),
        start_hidden: fake_pcsx2(t, Some(10)).start,
        is_running: running(false),
        scan: None,
        should_stop: None,
        others_running: None,
        timeout_ms: None,
        sleep: None,
        now: None,
        wall_now: None,
        stat: None,
        stat_timeout_ms: None,
    }
}

fn read_deps(t: &T, roms: Vec<PathBuf>) -> ReadDeps {
    ReadDeps {
        emu_dir: t.emu.clone(),
        exe: t.emu.join("pcsx2-qt.exe"),
        log: log(),
        should_stop: None,
        wall_now: None,
        stat: None,
        stat_timeout_ms: None,
        roms,
    }
}

/// A fake clock: `now: () => t`.
fn clock_now(clock: &Arc<Mutex<f64>>) -> NowFn {
    let clock = clock.clone();
    Arc::new(move || *clock.lock())
}

/// `sleep: async (ms) => void (t += ms)`.
fn clock_sleep(clock: &Arc<Mutex<f64>>) -> SleepFn {
    let clock = clock.clone();
    Arc::new(move |ms| {
        *clock.lock() += ms as f64;
        Box::pin(async {})
    })
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn count_lines_starting(text: &str, prefix: &str) -> usize {
    text.lines().filter(|l| l.starts_with(prefix)).count()
}

// --- PCSX2 game list helpers ---------------------------------------------------------------------------------

#[test]
fn knows_when_a_folder_is_listed_directly_or_under_a_recursive_folder() {
    assert!(folder_covered(
        "C:\\Games\\PS2",
        &strings(&["c:\\games\\ps2\\"]),
        &[]
    ));
    assert!(folder_covered(
        "C:\\Games\\PS2",
        &strings(&["C:/Games/PS2"]),
        &[]
    ));
    assert!(!folder_covered(
        "C:\\Games\\PS2\\Sub",
        &strings(&["C:\\Games\\PS2"]),
        &[]
    ));
    assert!(folder_covered(
        "C:\\Games\\PS2\\Sub",
        &[],
        &strings(&["C:\\Games"])
    ));
    assert!(!folder_covered(
        "C:\\GamesOther",
        &[],
        &strings(&["C:\\Games"])
    ));
}

#[test]
fn reads_the_newest_record_of_a_path_however_pcsx2_spelled_the_separators() {
    let path = "E:\\Game.iso";
    assert_eq!(
        cached_modified(Some(&cache_of(&[record("E:\\\\Game.iso", 5)])), path),
        Some(5)
    );
    assert_eq!(
        cached_modified(
            Some(&cache_of(&[
                record("e:/game.ISO", 5),
                record("E:\\Game.iso", 9)
            ])),
            path
        ),
        Some(9)
    );
    // Only the whole path: a longer name that starts the same is another game.
    assert_eq!(
        cached_modified(Some(&cache_of(&[record("E:\\Game.iso.bak", 5)])), path),
        None
    );
    assert_eq!(cached_modified(Some(&cache_of(&[])), path), None);
    assert_eq!(cached_modified(None, path), None);
    // A record cut short (PCSX2 still writing) is not read.
    let full = cache_of(&[record(path, 5), record("E:\\Other.iso", 6)]);
    assert_eq!(
        cached_modified(Some(&full[..full.len() - 3]), path),
        Some(5)
    );
}

#[test]
fn knows_the_files_pcsx2_lists() {
    assert!(pcsx2_scannable("C:\\g\\Game.CHD"));
    assert!(pcsx2_scannable("C:\\g\\Game.iso.gz"));
    assert!(!pcsx2_scannable("C:\\g\\Game.m3u"));
    assert!(!pcsx2_scannable("C:\\g\\Game.dump"));
}

// --- ensure_pcsx2_game_listed --------------------------------------------------------------------------------

#[tokio::test]
async fn adds_the_folder_scans_hidden_with_big_picture_and_the_update_check_off_then_puts_both_back(
) {
    let t = setup();
    let pcsx2 = fake_pcsx2(&t, Some(10));
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            start_hidden: pcsx2.start.clone(),
            ..deps(&t)
        })
        .await,
        GameListResult::Scanned
    );
    // Started without -batch (it scans its folders then) and without arguments.
    assert_eq!(
        *pcsx2.started.lock(),
        vec![vec![text(&t.emu.join("pcsx2-qt.exe"))]]
    );
    let while_running = pcsx2.ini_while_running.lock()[0].clone();
    assert!(while_running.contains("StartBigPictureMode = false"));
    assert!(while_running.contains("[AutoUpdater]\nCheckAtStartup = false"));
    let ini = read(&t.ini);
    assert!(ini.contains("StartBigPictureMode = true"));
    assert!(ini.contains("CheckAtStartup = true"));
    // The file keeps PCSX2's own LF line endings.
    assert!(ini.contains(&format!("[GameList]\nPaths = {}\n", text(&t.roms))));
    assert!(std::fs::metadata(t.emu.join(RESTORE_MARKER)).is_err());

    // Listed now: no second scan, no second Paths line.
    let again = fake_pcsx2(&t, Some(10));
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            start_hidden: again.start.clone(),
            ..deps(&t)
        })
        .await,
        GameListResult::Listed
    );
    assert!(again.started.lock().is_empty());
    assert_eq!(count_lines_starting(&read(&t.ini), "Paths = "), 1);
}

#[tokio::test]
async fn scans_again_when_the_game_file_changed_since_pcsx2_cached_it_batch_mode_skips_a_stale_record(
) {
    let t = setup();
    std::fs::write(
        &t.cache,
        cache_of(&[record(&text(&t.rom), mtime_of(&t.rom) - 100)]),
    )
    .unwrap();
    let pcsx2 = fake_pcsx2(&t, Some(10));
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            start_hidden: pcsx2.start.clone(),
            ..deps(&t)
        })
        .await,
        GameListResult::Scanned
    );
    assert_eq!(pcsx2.started.lock().len(), 1);
}

#[tokio::test]
async fn keeps_a_recursive_folder_that_covers_the_game_big_picture_the_user_turned_off_and_their_update_choice(
) {
    let t = setup();
    std::fs::write(
        &t.ini,
        format!(
            "[UI]\nStartBigPictureMode = false\n\n[AutoUpdater]\nCheckAtStartup = false\n\n[GameList]\nRecursivePaths = {}\n",
            text(&t.dir.join("Emulation"))
        ),
    )
    .unwrap();
    assert_eq!(
        ensure_pcsx2_game_listed(deps(&t)).await,
        GameListResult::Scanned
    );
    let ini = read(&t.ini);
    assert_eq!(count_lines_starting(&ini, "Paths = "), 0);
    assert!(ini.contains("StartBigPictureMode = false"));
    assert!(ini.contains("CheckAtStartup = false"));
}

#[tokio::test]
async fn does_nothing_while_pcsx2_runs_for_a_file_pcsx2_never_lists_or_under_an_excluded_path() {
    let t = setup();
    let pcsx2 = fake_pcsx2(&t, Some(10));
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            start_hidden: pcsx2.start.clone(),
            is_running: running(true),
            ..deps(&t)
        })
        .await,
        GameListResult::Skipped
    );
    let m3u = t.roms.join("Game.m3u");
    std::fs::write(&m3u, "Game.chd").unwrap();
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            start_hidden: pcsx2.start.clone(),
            rom: m3u,
            ..deps(&t)
        })
        .await,
        GameListResult::Skipped
    );
    std::fs::write(
        &t.ini,
        format!("{INI}\n[GameList]\nExcludedPaths = {}\n", text(&t.roms)),
    )
    .unwrap();
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            start_hidden: pcsx2.start.clone(),
            ..deps(&t)
        })
        .await,
        GameListResult::Skipped
    );
    assert!(pcsx2.started.lock().is_empty());
    assert_eq!(count_lines_starting(&read(&t.ini), "Paths = "), 0);
}

#[tokio::test]
async fn gives_up_within_its_time_closes_pcsx2_and_puts_the_settings_back() {
    let t = setup();
    let clock = Arc::new(Mutex::new(0.0));
    let pcsx2 = fake_pcsx2(&t, None);
    let result = ensure_pcsx2_game_listed(Pcsx2GameListDeps {
        start_hidden: pcsx2.start.clone(),
        timeout_ms: Some(12_000),
        now: Some(clock_now(&clock)),
        sleep: Some(clock_sleep(&clock)),
        ..deps(&t)
    })
    .await;
    assert_eq!(result, GameListResult::Timeout);
    let ini = read(&t.ini);
    assert!(ini.contains("StartBigPictureMode = true"));
    assert!(ini.contains("CheckAtStartup = true"));
}

#[tokio::test]
async fn puts_the_settings_back_after_a_scan_that_was_cut_short() {
    let t = setup();
    std::fs::write(
        &t.ini,
        "[UI]\nStartBigPictureMode = false\n\n[AutoUpdater]\nCheckAtStartup = false\n",
    )
    .unwrap();
    std::fs::write(
        t.emu.join(RESTORE_MARKER),
        r#"{"bigPicture":true,"checkAtStartup":null}"#,
    )
    .unwrap();
    restore_after_scan(&t.emu, &log()).await.unwrap();
    let ini = read(&t.ini);
    assert!(ini.contains("StartBigPictureMode = true"));
    assert!(ini.contains("CheckAtStartup = true"));
    assert!(std::fs::metadata(t.emu.join(RESTORE_MARKER)).is_err());
    // Nothing to put back: the file stays as it is.
    restore_after_scan(&t.emu, &log()).await.unwrap();
    assert_eq!(read(&t.ini), ini);
}

#[tokio::test]
async fn takes_no_process_list_in_the_steady_state_folder_covered_record_current() {
    let t = setup();
    std::fs::write(
        &t.ini,
        format!("{INI}\n[GameList]\nPaths = {}\n", text(&t.roms)),
    )
    .unwrap();
    std::fs::write(
        &t.cache,
        cache_of(&[record(&text(&t.rom), mtime_of(&t.rom))]),
    )
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let is_running = counted_running(&calls, &Arc::new(AtomicBool::new(true)));
    let before = read(&t.ini);
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            is_running: is_running.clone(),
            ..deps(&t)
        })
        .await,
        GameListResult::Listed
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(read(&t.ini), before);
    // Neither when a scan is needed but not asked for (a launch): only a write asks.
    std::fs::write(&t.cache, cache_of(&[])).unwrap();
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            is_running: is_running.clone(),
            scan: Some(false),
            ..deps(&t)
        })
        .await,
        GameListResult::Pending
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    // A marker left by a cut-short scan is put back only while PCSX2 is closed: that asks.
    std::fs::write(t.emu.join(RESTORE_MARKER), r#"{"bigPicture":true}"#).unwrap();
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            is_running: is_running.clone(),
            scan: Some(false),
            ..deps(&t)
        })
        .await,
        GameListResult::Skipped
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn at_a_launch_scan_off_adds_the_folder_but_never_starts_pcsx2() {
    let t = setup();
    let pcsx2 = fake_pcsx2(&t, Some(10));
    let calls = Arc::new(AtomicUsize::new(0));
    let is_running = counted_running(&calls, &Arc::new(AtomicBool::new(false)));
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            start_hidden: pcsx2.start.clone(),
            is_running,
            scan: Some(false),
            ..deps(&t)
        })
        .await,
        GameListResult::Pending
    );
    assert!(pcsx2.started.lock().is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(read(&t.ini).contains(&format!("Paths = {}", text(&t.roms))));
    // Not even the folder while PCSX2 runs.
    std::fs::write(&t.ini, INI).unwrap();
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            start_hidden: pcsx2.start.clone(),
            is_running: running(true),
            scan: Some(false),
            ..deps(&t)
        })
        .await,
        GameListResult::Skipped
    );
    assert_eq!(read(&t.ini), INI);
}

#[tokio::test]
async fn stops_a_scan_when_asked_a_launch_puts_the_settings_back_and_counts_no_attempt() {
    let t = setup();
    let stop = Arc::new(AtomicBool::new(false));
    let pcsx2 = fake_pcsx2(&t, None);
    let (stop_read, stop_set) = (stop.clone(), stop.clone());
    let result = ensure_pcsx2_game_listed(Pcsx2GameListDeps {
        start_hidden: pcsx2.start.clone(),
        should_stop: Some(Arc::new(move || stop_read.load(Ordering::SeqCst))),
        sleep: Some(Arc::new(move |_ms| {
            stop_set.store(true, Ordering::SeqCst);
            Box::pin(async {})
        })),
        ..deps(&t)
    })
    .await;
    assert_eq!(result, GameListResult::Aborted);
    let ini = read(&t.ini);
    assert!(ini.contains("StartBigPictureMode = true"));
    assert!(ini.contains("CheckAtStartup = true"));
    assert!(std::fs::metadata(t.emu.join(RESTORE_MARKER)).is_err());
    assert!(std::fs::metadata(t.emu.join(UNLISTED_FILE)).is_err());
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            scan: Some(false),
            ..deps(&t)
        })
        .await,
        GameListResult::Pending
    );
}

#[tokio::test]
async fn lists_several_folders_with_one_hidden_scan() {
    let t = setup();
    let other = t.dir.join("Emulation").join("roms").join("ps2b");
    std::fs::create_dir_all(&other).unwrap();
    let second = other.join("Game Two.iso");
    std::fs::write(&second, "disc").unwrap();
    let pcsx2 = fake_pcsx2_listing(&t, Some(10), vec![t.rom.clone(), second.clone()]);
    let base = Pcsx2GameListDeps {
        start_hidden: pcsx2.start.clone(),
        ..deps(&t)
    };
    assert_eq!(
        list_pcsx2_games(ListPcsx2GamesOptions::from_deps(
            base.clone(),
            vec![t.rom.clone(), second.clone(), t.roms.join("x.m3u")]
        ))
        .await,
        GameListResult::Scanned
    );
    assert_eq!(pcsx2.started.lock().len(), 1);
    let ini = read(&t.ini);
    assert!(ini.contains(&format!(
        "Paths = {}\nPaths = {}\n",
        text(&t.roms),
        text(&other)
    )));
    assert_eq!(
        list_pcsx2_games(ListPcsx2GamesOptions::from_deps(
            base,
            vec![t.rom.clone(), second]
        ))
        .await,
        GameListResult::Listed
    );
}

#[tokio::test]
async fn treats_a_cached_game_as_listed_only_while_the_file_is_unchanged() {
    let t = setup();
    std::fs::write(
        &t.cache,
        cache_of(&[record(&text(&t.rom), mtime_of(&t.rom))]),
    )
    .unwrap();
    assert_eq!(
        ensure_pcsx2_game_listed(deps(&t)).await,
        GameListResult::Listed
    );
    touch_a_minute_later(&t.rom);
    let pcsx2 = fake_pcsx2(&t, Some(10));
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            start_hidden: pcsx2.start.clone(),
            ..deps(&t)
        })
        .await,
        GameListResult::Scanned
    );
}

// --- the attempt counter (images PCSX2 does not list) --------------------------------------------------------

/// What the n-th poll's sleep took instead of the time asked (`None`: the time asked).
type SleepAt = Arc<dyn Fn(u32) -> Option<u64> + Send + Sync>;

/// A hidden scan that runs to its time limit (60 s on a fake clock) and lists nothing: PCSX2 cannot read the images,
/// or it stalled (an offline share, a dialog it waits on) - the same from outside. `sleep_at(n)` may change the time
/// the n-th poll's sleep took.
async fn timed_out(
    t: &T,
    over: impl FnOnce(&mut ListPcsx2GamesOptions),
    sleep_at: Option<SleepAt>,
) -> GameListResult {
    let clock = Arc::new(Mutex::new(0.0));
    let n = Arc::new(AtomicUsize::new(0));
    let sleep_clock = clock.clone();
    let mut options = ListPcsx2GamesOptions::from_deps(
        Pcsx2GameListDeps {
            start_hidden: fake_pcsx2(t, None).start,
            timeout_ms: Some(60_000),
            now: Some(clock_now(&clock)),
            sleep: Some(Arc::new(move |ms| {
                let n = n.fetch_add(1, Ordering::SeqCst) as u32 + 1;
                let took = sleep_at.as_ref().and_then(|f| f(n)).unwrap_or(ms);
                *sleep_clock.lock() += took as f64;
                Box::pin(async {})
            })),
            ..deps(t)
        },
        vec![t.rom.clone()],
    );
    over(&mut options);
    list_pcsx2_games(options).await
}

/// The remembered attempts by file name (lower case), from .playout-unlisted.json; empty when there is no file.
fn attempts(t: &T) -> HashMap<String, i64> {
    let Ok(text) = std::fs::read_to_string(t.emu.join(UNLISTED_FILE)) else {
        return HashMap::new();
    };
    let Ok(file) = serde_json::from_str::<serde_json::Value>(&text) else {
        return HashMap::new();
    };
    file["images"]
        .as_array()
        .map(|images| {
            images
                .iter()
                .map(|e| {
                    let path = e["path"].as_str().unwrap();
                    (
                        path.rsplit(['\\', '/']).next().unwrap().to_string(),
                        e["attempts"].as_i64().unwrap(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn rom_key(t: &T) -> String {
    t.rom.file_name().unwrap().to_string_lossy().to_lowercase()
}

fn counts(items: &[(&str, i64)]) -> HashMap<String, i64> {
    items.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}

#[tokio::test]
async fn counts_one_attempt_for_a_scan_that_ran_to_its_end_a_game_listed_later_is_never_given_up_on_and_is_forgotten(
) {
    let t = setup();
    assert_eq!(timed_out(&t, |_| {}, None).await, GameListResult::Timeout);
    assert_eq!(attempts(&t), counts(&[(&rom_key(&t), 1)]));
    // One run proves nothing (PCSX2 may have stalled): still scanned.
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            scan: Some(false),
            ..deps(&t)
        })
        .await,
        GameListResult::Pending
    );
    // The next scan lists it: its entry goes.
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            start_hidden: fake_pcsx2(&t, Some(10)).start,
            ..deps(&t)
        })
        .await,
        GameListResult::Scanned
    );
    assert_eq!(attempts(&t), counts(&[]));
}

#[tokio::test]
async fn gives_up_on_a_batch_of_unreadable_images_after_two_runs_and_does_not_scan_it_a_third_time()
{
    let t = setup();
    let bad = t.roms.join("Bad.iso");
    std::fs::write(&bad, "not a disc").unwrap();
    let batch = vec![t.rom.clone(), bad.clone()];
    assert_eq!(
        timed_out(&t, |o| o.roms = batch.clone(), None).await,
        GameListResult::Timeout
    );
    assert_eq!(
        timed_out(&t, |o| o.roms = batch.clone(), None).await,
        GameListResult::Timeout
    );
    assert_eq!(attempts(&t), counts(&[(&rom_key(&t), 2), ("bad.iso", 2)]));
    assert!(t.logs.has(
        tracing::Level::INFO,
        "not scanned again until the file or PCSX2 changes"
    ));
    let pcsx2 = fake_pcsx2(&t, None);
    let calls = Arc::new(AtomicUsize::new(0));
    let is_running = counted_running(&calls, &Arc::new(AtomicBool::new(false)));
    assert_eq!(
        list_pcsx2_games(ListPcsx2GamesOptions::from_deps(
            Pcsx2GameListDeps {
                start_hidden: pcsx2.start.clone(),
                is_running,
                ..deps(&t)
            },
            batch.clone()
        ))
        .await,
        GameListResult::Unlisted
    );
    assert_eq!(pcsx2.started.lock().len(), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        pcsx2_games_needing_work(read_deps(&t, batch.clone())).await,
        GamesNeedingWork::Roms(vec![])
    );
    // A changed file is scanned again, from one attempt.
    touch_a_minute_later(&bad);
    assert_eq!(
        list_pcsx2_games(ListPcsx2GamesOptions::from_deps(
            Pcsx2GameListDeps {
                scan: Some(false),
                ..deps(&t)
            },
            batch.clone()
        ))
        .await,
        GameListResult::Pending
    );
    assert_eq!(
        timed_out(&t, |o| o.roms = vec![bad.clone()], None).await,
        GameListResult::Timeout
    );
    assert_eq!(attempts(&t), counts(&[(&rom_key(&t), 2), ("bad.iso", 1)]));
}

#[tokio::test]
async fn counts_nothing_for_a_run_that_was_stopped_asked_the_pc_slept_another_pcsx2() {
    let t = setup();
    assert_eq!(timed_out(&t, |_| {}, None).await, GameListResult::Timeout);
    // Asked (a launch, setup, quitting).
    let stop = Arc::new(AtomicBool::new(false));
    let (stop_read, stop_set) = (stop.clone(), stop.clone());
    assert_eq!(
        timed_out(
            &t,
            |o| o.should_stop = Some(Arc::new(move || stop_read.load(Ordering::SeqCst))),
            Some(Arc::new(move |_n| {
                stop_set.store(true, Ordering::SeqCst);
                None
            }))
        )
        .await,
        GameListResult::Aborted
    );
    // The 4th poll's sleep took a minute: suspended.
    assert_eq!(
        timed_out(
            &t,
            |_| {},
            Some(Arc::new(|n| if n == 4 { Some(60_000) } else { None }))
        )
        .await,
        GameListResult::Aborted
    );
    // Another PCSX2 started (and closed again before the settings went back).
    assert_eq!(
        timed_out(
            &t,
            |o| o.others_running = Some(Arc::new(|_pid| Box::pin(async { true }))),
            None
        )
        .await,
        GameListResult::Aborted
    );
    assert_eq!(attempts(&t), counts(&[(&rom_key(&t), 1)]));
    let ini = read(&t.ini);
    assert!(ini.contains("StartBigPictureMode = true"));
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            scan: Some(false),
            ..deps(&t)
        })
        .await,
        GameListResult::Pending
    );
}

#[tokio::test]
async fn counts_a_pcsx2_that_quits_by_itself_a_crash_or_blocked_but_tries_those_games_again_after_a_day(
) {
    let t = setup();
    let dead: StartHidden =
        Arc::new(|_file, _args, _options| hidden(None, async { None }.boxed(), || {}, || {}));
    let start = now_ms();
    let day: i64 = 24 * 60 * 60 * 1000;
    for _ in 0..2 {
        let dead = dead.clone();
        assert_eq!(
            timed_out(
                &t,
                move |o| {
                    o.start_hidden = dead;
                    o.wall_now = Some(Arc::new(move || start));
                },
                None
            )
            .await,
            GameListResult::Timeout
        );
    }
    // Not started again after every session...
    assert_eq!(attempts(&t), counts(&[(&rom_key(&t), 2)]));
    let at = |ms: i64| Pcsx2GameListDeps {
        scan: Some(false),
        wall_now: Some(Arc::new(move || ms)),
        ..deps(&t)
    };
    assert_eq!(
        ensure_pcsx2_game_listed(at(start + day / 2)).await,
        GameListResult::Unlisted
    );
    // ...but a day later (the cause, such as a missing runtime, may be fixed without PCSX2 changing).
    assert_eq!(
        ensure_pcsx2_game_listed(at(start + day + 1)).await,
        GameListResult::Pending
    );
    assert!(read(&t.ini).contains("StartBigPictureMode = true"));
    assert!(t.logs.has(tracing::Level::WARN, "quit by itself"));
}

/// Not in the original's tests: its `exited.then(..)` ran during the poll's sleep, which a Rust future only does when
/// the step waits for both.
#[tokio::test]
async fn times_the_exit_when_pcsx2_quits_not_when_the_polls_sleep_is_over() {
    let t = setup();
    let clock = Arc::new(Mutex::new(0.0));
    let sleep_clock = clock.clone();
    let result = ensure_pcsx2_game_listed(Pcsx2GameListDeps {
        start_hidden: Arc::new(|_file, _args, _options| {
            hidden(None, async { None }.boxed(), || {}, || {})
        }),
        timeout_ms: Some(60_000),
        now: Some(clock_now(&clock)),
        sleep: Some(Arc::new(move |_ms| {
            let clock = sleep_clock.clone();
            Box::pin(async move {
                tokio::task::yield_now().await;
                *clock.lock() += 4_000.0;
            })
        })),
        ..deps(&t)
    })
    .await;
    assert_eq!(result, GameListResult::Timeout);
    assert!(t
        .logs
        .has(tracing::Level::WARN, "quit by itself after 0 s without"));
}

#[tokio::test]
async fn counts_no_attempt_for_a_run_still_listing_games_of_its_batch_when_time_ran_out() {
    let t = setup();
    let bad = t.roms.join("Bad.iso");
    std::fs::write(&bad, "not a disc").unwrap();
    // The good game gets listed; Bad.iso may just not be reached yet (a large or slow library): not counted.
    let listing = fake_pcsx2(&t, Some(0)).start;
    assert_eq!(
        timed_out(
            &t,
            |o| {
                o.roms = vec![t.rom.clone(), bad.clone()];
                o.start_hidden = listing;
            },
            None
        )
        .await,
        GameListResult::Timeout
    );
    assert_eq!(attempts(&t), counts(&[]));
    // The next run has nothing else to list: now it counts.
    assert_eq!(
        timed_out(&t, |o| o.roms = vec![bad.clone()], None).await,
        GameListResult::Timeout
    );
    assert_eq!(attempts(&t), counts(&[("bad.iso", 1)]));
}

#[tokio::test]
async fn scans_again_14_days_after_the_last_attempt_and_when_pcsx2_itself_changed() {
    let t = setup();
    let exe = t.emu.join("pcsx2-qt.exe");
    std::fs::write(&exe, "v1").unwrap();
    let day: i64 = 24 * 60 * 60 * 1000;
    let start = now_ms();
    assert_eq!(
        timed_out(
            &t,
            |o| o.wall_now = Some(Arc::new(move || start - day)),
            None
        )
        .await,
        GameListResult::Timeout
    );
    assert_eq!(
        timed_out(&t, |o| o.wall_now = Some(Arc::new(move || start)), None).await,
        GameListResult::Timeout
    );
    let at = |ms: i64| Pcsx2GameListDeps {
        scan: Some(false),
        wall_now: Some(Arc::new(move || ms)),
        ..deps(&t)
    };
    assert_eq!(
        ensure_pcsx2_game_listed(at(start + 13 * day)).await,
        GameListResult::Unlisted
    );
    assert_eq!(
        ensure_pcsx2_game_listed(at(start + 15 * day)).await,
        GameListResult::Pending
    );
    // A PCSX2 update (another executable) may read the image: all of them are scanned again.
    assert_eq!(
        ensure_pcsx2_game_listed(at(start + day)).await,
        GameListResult::Unlisted
    );
    std::fs::write(&exe, "v2 is longer").unwrap();
    assert_eq!(
        ensure_pcsx2_game_listed(at(start + day)).await,
        GameListResult::Pending
    );
    // Its next timed-out run starts again from one attempt.
    assert_eq!(
        timed_out(
            &t,
            |o| o.wall_now = Some(Arc::new(move || start + day)),
            None
        )
        .await,
        GameListResult::Timeout
    );
    assert_eq!(attempts(&t), counts(&[(&rom_key(&t), 1)]));
}

// --- another PCSX2 during a background scan ------------------------------------------------------------------

#[tokio::test]
async fn stops_the_scan_keeps_the_marker_and_leaves_the_settings_to_be_put_back_once_that_pcsx2_is_closed(
) {
    let t = setup();
    let clock = Arc::new(Mutex::new(0.0));
    let user_pcsx2 = Arc::new(AtomicBool::new(false));
    let others_calls: Arc<Mutex<Vec<Option<u32>>>> = Arc::default();
    let (others_seen, others_user) = (others_calls.clone(), user_pcsx2.clone());
    let start: StartHidden = Arc::new(|_file, _args, _options| {
        hidden(Some(4242), futures::future::pending().boxed(), || {}, || {})
    });
    let (sleep_clock, sleep_user) = (clock.clone(), user_pcsx2.clone());
    let running_user = user_pcsx2.clone();
    let result = ensure_pcsx2_game_listed(Pcsx2GameListDeps {
        start_hidden: start,
        timeout_ms: Some(60_000),
        now: Some(clock_now(&clock)),
        sleep: Some(Arc::new(move |ms| {
            let mut t = sleep_clock.lock();
            *t += ms as f64;
            // The user opens PCSX2 3 s into the scan.
            if *t >= 3_000.0 {
                sleep_user.store(true, Ordering::SeqCst);
            }
            Box::pin(async {})
        })),
        others_running: Some(Arc::new(move |pid| {
            others_seen.lock().push(pid);
            let others = pid.is_some() && others_user.load(Ordering::SeqCst);
            Box::pin(async move { others })
        })),
        is_running: Arc::new(move || {
            let running = running_user.load(Ordering::SeqCst);
            Box::pin(async move { running })
        }),
        ..deps(&t)
    })
    .await;
    assert_eq!(result, GameListResult::Aborted);
    // Checked about every 2 s, without the hidden PCSX2.
    assert_eq!(*others_calls.lock(), vec![Some(4242), Some(4242)]);
    assert!(*clock.lock() < 5_000.0);
    // Not put back while the user's PCSX2 runs (it writes its own PCSX2.ini when it exits).
    assert!(read(&t.ini).contains("StartBigPictureMode = false"));
    assert!(std::fs::metadata(t.emu.join(RESTORE_MARKER)).is_ok());
    // Still running at the next step (a launch's): nothing written.
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            scan: Some(false),
            is_running: running(true),
            ..deps(&t)
        })
        .await,
        GameListResult::Skipped
    );
    // Closed: the next step puts them back first.
    user_pcsx2.store(false, Ordering::SeqCst);
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            scan: Some(false),
            ..deps(&t)
        })
        .await,
        GameListResult::Pending
    );
    let ini = read(&t.ini);
    assert!(ini.contains("StartBigPictureMode = true"));
    assert!(ini.contains("CheckAtStartup = true"));
    assert!(std::fs::metadata(t.emu.join(RESTORE_MARKER)).is_err());
}

// --- the read-only phase -------------------------------------------------------------------------------------

#[tokio::test]
async fn stops_between_two_games_when_asked_before_anything_is_written() {
    let t = setup();
    let second = t.roms.join("Second.iso");
    std::fs::write(&second, "disc").unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let statted: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let (stat_seen, stat_stop) = (statted.clone(), stop.clone());
    let stat_file: StatFn = Arc::new(move |file| {
        stat_seen.lock().push(file.to_path_buf());
        stat_stop.store(true, Ordering::SeqCst);
        Box::pin(async {
            Some(FileStamp {
                modified: 1,
                size: 4,
            })
        })
    });
    let should_stop = {
        let stop = stop.clone();
        Arc::new(move || stop.load(Ordering::SeqCst))
    };
    let pcsx2 = fake_pcsx2(&t, Some(10));
    assert_eq!(
        list_pcsx2_games(ListPcsx2GamesOptions::from_deps(
            Pcsx2GameListDeps {
                start_hidden: pcsx2.start.clone(),
                stat: Some(stat_file.clone()),
                should_stop: Some(should_stop.clone()),
                ..deps(&t)
            },
            vec![t.rom.clone(), second.clone()]
        ))
        .await,
        GameListResult::Aborted
    );
    assert_eq!(statted.lock().len(), 1);
    assert!(pcsx2.started.lock().is_empty());
    assert_eq!(read(&t.ini), INI);
    stop.store(false, Ordering::SeqCst);
    statted.lock().clear();
    assert_eq!(
        pcsx2_games_needing_work(ReadDeps {
            stat: Some(stat_file),
            should_stop: Some(should_stop),
            ..read_deps(&t, vec![t.rom.clone(), second])
        })
        .await,
        GamesNeedingWork::Aborted
    );
    assert_eq!(statted.lock().len(), 1);
}

#[tokio::test]
async fn skips_a_game_whose_file_does_not_answer_in_time_an_offline_share_for_this_pass() {
    let t = setup();
    let second = t.roms.join("Second.iso");
    std::fs::write(&second, "disc").unwrap();
    let rom = t.rom.clone();
    let stat_file: StatFn = Arc::new(move |file| {
        if file == rom {
            futures::future::pending().boxed()
        } else {
            Box::pin(async {
                Some(FileStamp {
                    modified: 1,
                    size: 4,
                })
            })
        }
    });
    assert_eq!(
        pcsx2_games_needing_work(ReadDeps {
            stat: Some(stat_file.clone()),
            stat_timeout_ms: Some(20),
            ..read_deps(&t, vec![t.rom.clone(), second.clone()])
        })
        .await,
        GamesNeedingWork::Roms(vec![second])
    );
    assert_eq!(
        ensure_pcsx2_game_listed(Pcsx2GameListDeps {
            stat: Some(stat_file),
            stat_timeout_ms: Some(20),
            scan: Some(false),
            ..deps(&t)
        })
        .await,
        GameListResult::Skipped
    );
    assert!(t
        .logs
        .has(tracing::Level::INFO, "did not answer within 20 ms"));
}

#[tokio::test]
async fn lists_for_the_pre_warm_only_the_games_that_need_a_folder_or_a_scan() {
    let t = setup();
    let second = t.roms.join("Second.iso");
    std::fs::write(&second, "disc").unwrap();
    let both = vec![t.rom.clone(), second.clone()];
    // The folder is missing: both.
    assert_eq!(
        pcsx2_games_needing_work(read_deps(&t, both.clone())).await,
        GamesNeedingWork::Roms(both.clone())
    );
    std::fs::write(
        &t.ini,
        format!("{INI}\n[GameList]\nPaths = {}\n", text(&t.roms)),
    )
    .unwrap();
    std::fs::write(
        &t.cache,
        cache_of(&[record(&text(&t.rom), mtime_of(&t.rom))]),
    )
    .unwrap();
    assert_eq!(
        pcsx2_games_needing_work(read_deps(&t, both)).await,
        GamesNeedingWork::Roms(vec![second])
    );
}
