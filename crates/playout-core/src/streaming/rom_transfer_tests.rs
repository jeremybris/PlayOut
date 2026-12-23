use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{anyhow, bail};
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use super::host_server::MAX_FILE_STREAMS_PER_CLIENT;
use super::rom_transfer::{
    download_rom_set, open_rom_file, parse_gdi_files, rom_file_set, rom_file_set_with, rom_target,
    write_order, DownloadRomSetOptions, FetchRomFile, OpenedRomFile, RomArea, RomDownloadCancelled,
    RomDownloadStep, RomFetchRequest, RomFile, RomFileSet, RomFileSetOptions, RomFreeBytes,
    RomGameRef,
};
use crate::emulation::ps3_hdd::ps3_hdd_dir;
use crate::emulation::rom_scanner::{scan_rom_root, RomScanOptions};
use crate::emulation::systems::{load_system_catalog, SystemCatalog};
use crate::logger::Logger;

static CATALOG: LazyLock<SystemCatalog> = LazyLock::new(|| {
    load_system_catalog(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("resources")
            .join("systems")
            .join("systems.json"),
    )
    .expect("the bundled systems.json")
});

const DAY_MS: i64 = 86_400_000;

/// A temp folder with a ROM folder in it, removed when dropped.
struct Fixture {
    tmp: TempDir,
    roms: PathBuf,
}

impl Fixture {
    fn new() -> Fixture {
        let tmp = tempfile::Builder::new()
            .prefix("playout-rom-transfer-")
            .tempdir()
            .expect("a temp dir");
        let roms = tmp.path().join("roms");
        std::fs::create_dir(&roms).expect("mkdir");
        Fixture { tmp, roms }
    }

    /// A path in the temp folder.
    fn dir(&self, rel: &str) -> PathBuf {
        at(self.tmp.path(), rel)
    }

    /// Writes a file of the ROM folder.
    fn put(&self, rel: &str, content: &str) {
        write(&at(&self.roms, rel), content);
    }

    async fn set(&self, game: &RomGameRef) -> anyhow::Result<RomFileSet> {
        rom_file_set(game, &self.roms, RomFileSetOptions::default()).await
    }
}

fn at(base: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(base.to_path_buf(), |p, s| p.join(s))
}

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
    std::fs::write(path, content).expect("write");
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).expect("a readable file")
}

fn append(path: &Path, bytes: &[u8]) {
    use std::io::Write as _;
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .and_then(|mut file| file.write_all(bytes))
        .expect("append");
}

/// `fs.utimes(path, ms, ms)`.
fn touch(path: &Path, ms: i64) {
    let time = UNIX_EPOCH + Duration::from_millis(ms as u64);
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| {
            file.set_times(
                std::fs::FileTimes::new()
                    .set_accessed(time)
                    .set_modified(time),
            )
        })
        .expect("utimes");
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("a folder")
        .map(|e| {
            e.expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

fn game(external_id: &str) -> RomGameRef {
    RomGameRef {
        external_id: external_id.to_string(),
        ..Default::default()
    }
}

fn on_platform(external_id: &str, platform_id: &str) -> RomGameRef {
    RomGameRef {
        platform_id: Some(platform_id.to_string()),
        ..game(external_id)
    }
}

fn game_folder(folder: &Path) -> Option<IndexMap<String, Value>> {
    Some(IndexMap::from([(
        "gameFolder".to_string(),
        json!(folder.to_string_lossy()),
    )]))
}

fn file(path: &str, size: i64) -> RomFile {
    RomFile {
        path: path.to_string(),
        size,
        mtime_ms: None,
    }
}

fn timed(path: &str, size: i64, mtime_ms: i64) -> RomFile {
    RomFile {
        mtime_ms: Some(mtime_ms),
        ..file(path, size)
    }
}

fn paths(files: &[RomFile]) -> Vec<&str> {
    files.iter().map(|f| f.path.as_str()).collect()
}

fn sorted<T: Ord>(mut values: Vec<T>) -> Vec<T> {
    values.sort();
    values
}

fn area(name: &str, dir: impl Into<PathBuf>) -> RomArea {
    RomArea {
        name: name.to_string(),
        dir: dir.into(),
        ..Default::default()
    }
}

/// Asserts that the result is an error whose message holds `text`.
#[track_caller]
fn assert_fails<T: std::fmt::Debug>(result: anyhow::Result<T>, text: &str) {
    let err = result.expect_err("an error");
    assert!(err.to_string().contains(text), "{err} does not say {text}");
}

fn fetcher<F, Fut>(fetch: F) -> FetchRomFile
where
    F: Fn(RomFetchRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    Arc::new(move |req| fetch(req).boxed())
}

/// A fetcher that must not be needed.
fn no_fetch() -> FetchRomFile {
    fetcher(|_| async { Ok(()) })
}

fn free(bytes: Option<i64>) -> Option<RomFreeBytes> {
    Some(Arc::new(move |_| async move { bytes }.boxed()))
}

/// The options of most downloads here: the free space unknown.
fn options(files: &[RomFile], dest: PathBuf, fetch: FetchRomFile) -> DownloadRomSetOptions {
    DownloadRomSetOptions {
        free_bytes: free(None),
        ..DownloadRomSetOptions::new(files.to_vec(), dest, fetch)
    }
}

/// What a callback gathered.
type Log<T> = Arc<Mutex<Vec<T>>>;

fn log<T>() -> Log<T> {
    Arc::new(Mutex::new(Vec::new()))
}

fn into_steps(steps: &Log<RomDownloadStep>) -> Option<Arc<dyn Fn(RomDownloadStep) + Send + Sync>> {
    let steps = steps.clone();
    Some(Arc::new(move |step| steps.lock().push(step)))
}

#[track_caller]
fn assert_last_step(steps: &Log<RomDownloadStep>, bytes: i64) {
    let steps = steps.lock();
    let last = steps.last().expect("a step");
    assert_eq!(
        (last.bytes_done, last.bytes_total, last.percent),
        (bytes, bytes, 100.0)
    );
}

/// Records the path, then writes `size` bytes and reports them.
fn filling(fetched: &Log<String>) -> FetchRomFile {
    let fetched = fetched.clone();
    fetcher(move |req| {
        let fetched = fetched.clone();
        async move {
            fetched.lock().push(req.path.clone());
            append(&req.dest, &vec![1; req.size as usize]);
            (req.on_bytes)(req.size);
            Ok(())
        }
    })
}

/// Records the path and writes nothing.
fn recording(fetched: &Log<String>) -> FetchRomFile {
    let fetched = fetched.clone();
    fetcher(move |req| {
        fetched.lock().push(req.path);
        async { Ok(()) }
    })
}

// describe('romFileSet')

#[tokio::test]
async fn lists_a_single_rom_file() {
    let t = Fixture::new();
    t.put("snes/Super Metroid (USA).sfc", "abcd");
    let set = t.set(&game("snes/Super Metroid (USA).sfc")).await;
    assert_eq!(
        set.expect("the set"),
        RomFileSet {
            files: vec![file("snes/Super Metroid (USA).sfc", 4)],
            total_bytes: 4
        }
    );
}

#[tokio::test]
async fn uses_the_absolute_rom_path_when_there_is_one() {
    let t = Fixture::new();
    t.put("snes/Game.sfc", "ab");
    let game = RomGameRef {
        rom_path: Some(at(&t.roms, "snes/Game.sfc").to_string_lossy().into_owned()),
        ..game("ignored")
    };
    let set = t.set(&game).await.expect("the set");
    assert_eq!(paths(&set.files), ["snes/Game.sfc"]);
}

#[tokio::test]
async fn includes_a_cue_sheet_and_its_tracks() {
    let t = Fixture::new();
    t.put(
        "psx/Game/Game.cue",
        "FILE \"Game (Track 1).bin\" BINARY\r\n  TRACK 01 MODE2/2352\r\nFILE Track2.bin BINARY\r\n",
    );
    t.put("psx/Game/Game (Track 1).bin", "12345");
    t.put("psx/Game/Track2.bin", "12");
    let set = t.set(&game("psx/Game/Game.cue")).await.expect("the set");
    assert_eq!(
        paths(&set.files),
        [
            "psx/Game/Game.cue",
            "psx/Game/Game (Track 1).bin",
            "psx/Game/Track2.bin"
        ]
    );
    assert_eq!(
        set.total_bytes,
        set.files.iter().map(|f| f.size).sum::<i64>()
    );
}

#[tokio::test]
async fn follows_an_m3u_to_its_discs_and_their_cue_tracks_once_each() {
    let t = Fixture::new();
    t.put(
        "psx/FF7.m3u",
        "# discs\nFF7 (Disc 1).cue\nFF7 (Disc 2).chd\nFF7 (Disc 1).cue\n",
    );
    t.put("psx/FF7 (Disc 1).cue", "FILE \"FF7 (Disc 1).bin\" BINARY\n");
    t.put("psx/FF7 (Disc 1).bin", "x");
    t.put("psx/FF7 (Disc 2).chd", "y");
    let set = t.set(&game("psx/FF7.m3u")).await.expect("the set");
    assert_eq!(
        paths(&set.files),
        [
            "psx/FF7.m3u",
            "psx/FF7 (Disc 1).cue",
            "psx/FF7 (Disc 1).bin",
            "psx/FF7 (Disc 2).chd"
        ]
    );
}

#[tokio::test]
async fn stops_at_a_playlist_that_lists_itself() {
    let t = Fixture::new();
    t.put("psx/Loop.m3u", "Loop.m3u\n");
    let set = t.set(&game("psx/Loop.m3u")).await.expect("the set");
    assert_eq!(paths(&set.files), ["psx/Loop.m3u"]);
}

#[tokio::test]
async fn reads_each_sheet_once_however_often_it_is_listed() {
    let t = Fixture::new();
    t.put(
        "psx/Loop.m3u",
        &format!("{}A.cue\nB.cue\n", "Loop.m3u\n".repeat(50)),
    );
    t.put(
        "psx/A.cue",
        "FILE \"B.cue\" BINARY\nFILE \"a.bin\" BINARY\n",
    );
    t.put(
        "psx/B.cue",
        "FILE \"A.cue\" BINARY\nFILE \"b.bin\" BINARY\n",
    );
    t.put("psx/a.bin", "a");
    t.put("psx/b.bin", "b");
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = reads.clone();
    let started = Instant::now();
    let set = rom_file_set_with(
        &game("psx/Loop.m3u"),
        t.roms.clone(),
        RomFileSetOptions::default(),
        Arc::new(move |file| {
            counted.fetch_add(1, Ordering::SeqCst);
            tokio::fs::read(file).boxed()
        }),
    )
    .await
    .expect("the set");
    assert!(started.elapsed() < Duration::from_millis(2000));
    assert_eq!(reads.load(Ordering::SeqCst), 3);
    assert_eq!(
        sorted(paths(&set.files)),
        [
            "psx/A.cue",
            "psx/B.cue",
            "psx/Loop.m3u",
            "psx/a.bin",
            "psx/b.bin"
        ]
    );
}

#[tokio::test]
async fn includes_gdi_tracks() {
    let t = Fixture::new();
    t.put(
        "dreamcast/Game.gdi",
        "2\n1 0 4 2352 track01.bin 0\n2 600 0 2352 \"track 02.raw\" 0\n",
    );
    t.put("dreamcast/track01.bin", "a");
    t.put("dreamcast/track 02.raw", "b");
    let set = t.set(&game("dreamcast/Game.gdi")).await.expect("the set");
    assert_eq!(
        paths(&set.files),
        [
            "dreamcast/Game.gdi",
            "dreamcast/track01.bin",
            "dreamcast/track 02.raw"
        ]
    );
}

#[tokio::test]
async fn lists_every_file_under_a_game_directory() {
    let t = Fixture::new();
    t.put("ps3/Game.ps3/PS3_GAME/PARAM.SFO", "p");
    t.put("ps3/Game.ps3/PS3_GAME/USRDIR/EBOOT.BIN", "ee");
    let set = t.set(&game("ps3/Game.ps3")).await.expect("the set");
    assert_eq!(
        sorted(paths(&set.files)),
        [
            "ps3/Game.ps3/PS3_GAME/PARAM.SFO",
            "ps3/Game.ps3/PS3_GAME/USRDIR/EBOOT.BIN"
        ]
    );
    assert_eq!(set.total_bytes, 3);
}

#[tokio::test]
async fn leaves_out_sheet_references_outside_the_rom_root_and_missing_files() {
    let t = Fixture::new();
    write(&t.dir("secret.bin"), "secret");
    t.put(
        "psx/Bad.cue",
        "FILE \"../../secret.bin\" BINARY\nFILE \"missing.bin\" BINARY\n",
    );
    let set = t.set(&game("psx/Bad.cue")).await.expect("the set");
    assert_eq!(paths(&set.files), ["psx/Bad.cue"]);
}

#[tokio::test]
async fn refuses_a_game_outside_the_rom_root_or_missing() {
    let t = Fixture::new();
    write(&t.dir("outside.sfc"), "x");
    assert_fails(t.set(&game("../outside.sfc")).await, "outside");
    assert_fails(t.set(&game("snes/none.sfc")).await, "no longer");
}

// describe('parseGdiFiles')

#[test]
fn skips_the_count_line_and_junk() {
    assert_eq!(
        parse_gdi_files("1\n1 0 4 2352 a.bin 0\nnot a track\n", "C:\\r").len(),
        1
    );
}

// describe('openRomFile')

#[tokio::test]
async fn returns_files_of_the_set_and_refuses_everything_else() {
    let t = Fixture::new();
    t.put("psx/Game.cue", "FILE \"Game.bin\" BINARY\n");
    t.put("psx/Game.bin", "123");
    t.put("psx/Other.bin", "1");
    let game = game("psx/Game.cue");
    let opened = open_rom_file(&game, &t.roms, "psx/game.BIN", None, &[]).await;
    assert_eq!(
        opened.expect("the file"),
        OpenedRomFile {
            path: at(&t.roms, "psx/Game.bin"),
            size: 3
        }
    );
    for other in ["psx/Other.bin", "../roms/psx/Game.bin"] {
        assert_fails(
            open_rom_file(&game, &t.roms, other, None, &[]).await,
            "Not a file",
        );
    }
}

// describe('writeOrder')

#[test]
fn writes_the_sheets_after_their_tracks_and_the_game_file_last() {
    let order = write_order(&[
        file("psx/Game.m3u", 1),
        file("psx/Disc 1.cue", 1),
        file("psx/Disc 1.bin", 1),
        file("psx/Disc 2.CUE", 1),
        file("psx/Disc 2.bin", 1),
    ]);
    assert_eq!(
        paths(&order),
        [
            "psx/Disc 1.bin",
            "psx/Disc 2.bin",
            "psx/Disc 2.CUE",
            "psx/Disc 1.cue",
            "psx/Game.m3u"
        ]
    );
    assert_eq!(
        write_order(&[file("snes/a.sfc", 1)]),
        [file("snes/a.sfc", 1)]
    );
}

// describe('downloadRomSet')

fn content(path: &str) -> &'static [u8] {
    match path {
        "snes/a.sfc" => b"0123456789",
        "snes/sub/b.bin" => b"abcdef",
        other => panic!("{other} is not one of the files"),
    }
}

fn files() -> Vec<RomFile> {
    vec![file("snes/a.sfc", 10), file("snes/sub/b.bin", 6)]
}

/// Sends the content in pieces of 4, recording each request.
fn sender(calls: &Log<RomFetchRequest>) -> FetchRomFile {
    let calls = calls.clone();
    fetcher(move |req| {
        calls.lock().push(req.clone());
        async move {
            for piece in content(&req.path)[req.from as usize..].chunks(4) {
                append(&req.dest, piece);
                (req.on_bytes)(piece.len() as i64);
            }
            Ok(())
        }
    })
}

#[tokio::test]
async fn downloads_every_file_to_the_same_relative_path() {
    let t = Fixture::new();
    let dest = t.dir("client");
    let (calls, steps) = (log(), log());
    let clock = AtomicI64::new(0);
    let written = download_rom_set(DownloadRomSetOptions {
        on_progress: into_steps(&steps),
        now: Some(Arc::new(move || clock.fetch_add(10, Ordering::SeqCst) + 10)),
        ..options(&files(), dest.clone(), sender(&calls))
    })
    .await
    .expect("the download");
    assert_eq!(
        written,
        [at(&dest, "snes/a.sfc"), at(&dest, "snes/sub/b.bin")]
    );
    assert_eq!(read(&written[0]), "0123456789");
    assert_eq!(read(&written[1]), "abcdef");
    let froms: Vec<i64> = calls.lock().iter().map(|c| c.from).collect();
    assert_eq!(froms, [0, 0]);
    assert_last_step(&steps, 16);
    // Throttled: the 10 ms clock never lets the in-between byte reports through.
    assert!(steps.lock().iter().all(|s| s.bytes_done <= 16));
    assert!(steps.lock().len() < 6);
}

#[tokio::test]
async fn resumes_from_a_part_file_and_skips_finished_files() {
    let t = Fixture::new();
    let dest = t.dir("client");
    write(&at(&dest, "snes/a.sfc"), "0123456789");
    write(&at(&dest, "snes/sub/b.bin.part"), "abc");
    let (calls, steps) = (log(), log());
    download_rom_set(DownloadRomSetOptions {
        on_progress: into_steps(&steps),
        ..options(&files(), dest.clone(), sender(&calls))
    })
    .await
    .expect("the download");
    let asked: Vec<(String, i64)> = calls
        .lock()
        .iter()
        .map(|c| (c.path.clone(), c.from))
        .collect();
    assert_eq!(asked, [("snes/sub/b.bin".to_string(), 3)]);
    assert_eq!(steps.lock()[0].bytes_done, 13);
    assert_eq!(read(&at(&dest, "snes/sub/b.bin")), "abcdef");
    assert!(!at(&dest, "snes/sub/b.bin.part").exists());
}

#[tokio::test]
async fn restarts_a_part_that_is_bigger_than_the_file() {
    let t = Fixture::new();
    let dest = t.dir("client");
    write(&at(&dest, "snes/a.sfc.part"), &"x".repeat(50));
    let calls = log();
    download_rom_set(options(&files()[..1], dest.clone(), sender(&calls)))
        .await
        .expect("the download");
    assert_eq!(calls.lock()[0].from, 0);
    assert_eq!(read(&at(&dest, "snes/a.sfc")), "0123456789");
}

#[tokio::test]
async fn refuses_paths_that_leave_the_destination_before_writing_anything() {
    let t = Fixture::new();
    let dest = t.dir("client");
    for path in [
        "../evil.bin",
        "C:/evil.bin",
        "/abs.bin",
        "a/../../b.bin",
        "bad:name.bin",
    ] {
        let set = [files()[0].clone(), file(path, 1)];
        assert_fails(
            download_rom_set(options(&set, dest.clone(), no_fetch())).await,
            "Unsafe",
        );
    }
    assert!(!dest.exists());
}

#[tokio::test]
async fn fails_when_the_host_stops_early_keeping_the_part_to_resume() {
    let t = Fixture::new();
    let dest = t.dir("client");
    let fetch = fetcher(|req| async move {
        append(&req.dest, b"0123");
        Ok(())
    });
    assert_fails(
        download_rom_set(options(&files()[..1], dest.clone(), fetch)).await,
        "stopped before the end",
    );
    assert_eq!(read(&at(&dest, "snes/a.sfc.part")), "0123");
}

#[tokio::test]
async fn stops_a_host_that_sends_more_than_the_listed_size_without_waiting_for_it_to_finish() {
    let t = Fixture::new();
    let dest = t.dir("client");
    let sent = Arc::new(AtomicI64::new(0));
    let sizes = log();
    let fetch = {
        let (sent, sizes) = (sent.clone(), sizes.clone());
        fetcher(move |req| {
            let sent = sent.clone();
            sizes.lock().push(req.size);
            async move {
                let signal = req.signal.expect("a signal");
                // An endless sender: only our abort stops it.
                while !signal.is_cancelled() {
                    append(&req.dest, b"0123");
                    let so_far = sent.fetch_add(4, Ordering::SeqCst) + 4;
                    (req.on_bytes)(4);
                    if so_far > 1000 {
                        bail!("never stopped");
                    }
                }
                bail!("aborted")
            }
        })
    };
    assert_fails(
        download_rom_set(options(&files()[..1], dest.clone(), fetch)).await,
        "more data than expected",
    );
    assert_eq!(sizes.lock()[0], 10);
    assert_eq!(sent.load(Ordering::SeqCst), 12);
    assert!(!at(&dest, "snes/a.sfc.part").exists());
}

#[tokio::test]
async fn checks_the_free_space_for_what_is_still_missing() {
    let t = Fixture::new();
    let result = download_rom_set(DownloadRomSetOptions {
        free_bytes: free(Some(5)),
        ..options(&files(), t.dir("client"), no_fetch())
    })
    .await;
    assert_fails(result, "Not enough free space");
}

#[tokio::test]
async fn cancels_keeping_or_removing_the_part_files_as_asked() {
    for remove in [false, true] {
        let t = Fixture::new();
        let dest = t.dir("client");
        let signal = CancellationToken::new();
        let fetch = {
            let signal = signal.clone();
            fetcher(move |req| {
                append(&req.dest, b"01");
                signal.cancel();
                async { bail!("aborted by fetch") }
            })
        };
        let err = download_rom_set(DownloadRomSetOptions {
            signal: Some(signal),
            remove_parts_on_cancel: Some(Arc::new(move || remove)),
            ..options(&files(), dest.clone(), fetch)
        })
        .await
        .expect_err("a cancel");
        assert!(err.is::<RomDownloadCancelled>(), "{err}");
        let part = at(&dest, "snes/a.sfc.part");
        if remove {
            assert!(!part.exists());
        } else {
            assert_eq!(std::fs::metadata(part).expect("the part").len(), 2);
        }
    }
}

// describe('the PS3 HDD area')

const PARAM_SFO: &str = "PS3 HDD/dev_hdd0/game/BLUS30443/PARAM.SFO";
const EBOOT_BIN: &str = "PS3 HDD/dev_hdd0/game/BLUS30443/EBOOT.BIN";

#[test]
fn maps_paths_under_the_area_name_to_its_folder_anywhere_the_rom_folder_is() {
    let t = Fixture::new();
    let hdd = ps3_hdd_dir(t.dir("Emulation"));
    assert_eq!(hdd, t.dir("Emulation/Updates and DLC/PS3"));
    let areas = [area("PS3 HDD", &hdd)];
    assert_eq!(
        rom_target(&t.roms, "ps3 hdd/dev_hdd0/game/BLUS30443/PARAM.SFO", &areas),
        Some(at(&hdd, "dev_hdd0/game/BLUS30443/PARAM.SFO"))
    );
    assert_eq!(
        rom_target(&t.roms, "ps3/Game.iso", &areas),
        Some(at(&t.roms, "ps3/Game.iso"))
    );
    // Without the area (an older PC) the path stays in the ROM folder.
    assert_eq!(
        rom_target(&t.roms, "PS3 HDD/dev_hdd0/x", &[]),
        Some(at(&t.roms, "PS3 HDD/dev_hdd0/x"))
    );
    for bad in ["PS3 HDD", "PS3 HDD/", "PS3 HDD/../x", "../x", "C:/x", ""] {
        assert_eq!(rom_target(&t.roms, bad, &areas), None, "{bad}");
    }
}

/// Windows reads some names its own way (PORT-NOTE in rom_target): never a device, never outside the folder.
#[cfg(windows)]
#[test]
fn refuses_names_windows_reads_as_somewhere_else() {
    let t = Fixture::new();
    for bad in [". ", "..", ".. ", "a/.. /.. /x"] {
        if let Some(target) = rom_target(&t.roms, bad, &[]) {
            let read = std::path::absolute(&target).expect("an absolute path");
            assert!(read.starts_with(&t.roms) && read != t.roms, "{bad}");
        }
    }
}

#[tokio::test]
async fn serves_and_downloads_a_ps3_hdd_file_through_the_area() {
    let t = Fixture::new();
    let host_hdd = t.dir("host/PS3 HDD");
    let host_sfo = at(&host_hdd, "dev_hdd0/game/BLUS30443/PARAM.SFO");
    write(&host_sfo, "update");
    t.put("ps3/Game.iso", "disc");
    let game = game("ps3/Game.iso");
    let set = RomFileSet {
        files: vec![file("ps3/Game.iso", 4), file(PARAM_SFO, 6)],
        total_bytes: 10,
    };
    let host_areas = [area("PS3 HDD", &host_hdd)];
    let served = open_rom_file(&game, &t.roms, PARAM_SFO, Some(&set), &host_areas)
        .await
        .expect("the file");
    assert_eq!(
        served,
        OpenedRomFile {
            path: host_sfo,
            size: 6
        }
    );
    assert_fails(
        open_rom_file(
            &game,
            &t.roms,
            "PS3 HDD/dev_hdd0/other",
            Some(&set),
            &host_areas,
        )
        .await,
        "Not a file",
    );

    let client_roms = t.dir("client/roms");
    let client_hdd = ps3_hdd_dir(t.dir("client/Emulation"));
    let iso = at(&t.roms, "ps3/Game.iso");
    let fetch = fetcher(move |req| {
        let from = if req.path.starts_with("PS3 HDD/") {
            &served.path
        } else {
            &iso
        };
        append(&req.dest, read(from).as_bytes());
        async { Ok(()) }
    });
    let written = download_rom_set(DownloadRomSetOptions {
        areas: vec![area("PS3 HDD", &client_hdd)],
        ..options(&set.files, client_roms.clone(), fetch)
    })
    .await
    .expect("the download");
    // The updates first, the game (which a ROM scan picks up) last.
    assert_eq!(
        written,
        [
            at(&client_hdd, "dev_hdd0/game/BLUS30443/PARAM.SFO"),
            at(&client_roms, "ps3/Game.iso")
        ]
    );
    assert_eq!(read(&written[0]), "update");
    assert!(!client_roms.join("PS3 HDD").exists());
}

// describe('PS3 HDD files that change in place')

#[tokio::test]
async fn replaces_a_copy_of_another_time_even_at_the_same_size_keeps_one_of_the_same_time_and_stamps_the_time(
) {
    let t = Fixture::new();
    let hdd = t.dir("client-hdd");
    // 2026-01-02T03:04:05Z
    let time = 1_767_323_045_000;
    let sfo = at(&hdd, "dev_hdd0/game/BLUS30443/PARAM.SFO");
    let eboot = at(&hdd, "dev_hdd0/game/BLUS30443/EBOOT.BIN");
    // Update 1.01 here, 1.05 on the host: same size, another time.
    write(&sfo, "0101");
    touch(&sfo, time - DAY_MS);
    // Already the host's copy: kept.
    write(&eboot, "same");
    touch(&eboot, time);
    let fetched = log();
    let fetch = {
        let fetched = fetched.clone();
        fetcher(move |req| {
            append(&req.dest, b"0105");
            fetched.lock().push(req.path);
            async { Ok(()) }
        })
    };
    let with_area = |files: &[RomFile], fetch| DownloadRomSetOptions {
        areas: vec![area("PS3 HDD", &hdd)],
        ..options(files, t.dir("client"), fetch)
    };
    download_rom_set(with_area(
        &[timed(PARAM_SFO, 4, time), timed(EBOOT_BIN, 4, time)],
        fetch,
    ))
    .await
    .expect("the download");
    assert_eq!(*fetched.lock(), [PARAM_SFO]);
    assert_eq!(read(&sfo), "0105");
    let stamped = std::fs::metadata(&sfo)
        .and_then(|st| st.modified())
        .expect("a time")
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_millis() as i64;
    assert!((stamped - time).abs() < 1000);
    assert_fails(
        download_rom_set(with_area(&[timed("PS3 HDD/x", 1, -5)], no_fetch())).await,
        "Bad file time",
    );
}

// Drive letters are Windows' own.
#[cfg(windows)]
#[tokio::test]
async fn checks_the_free_space_of_the_drive_the_ps3_hdd_is_on_too() {
    let t = Fixture::new();
    let asked = log();
    let free_bytes: RomFreeBytes = {
        let asked = asked.clone();
        Arc::new(move |dir: PathBuf| {
            let dir = dir.to_string_lossy().to_uppercase();
            let free = if dir.starts_with("Q:") {
                100
            } else {
                1_000_000
            };
            asked.lock().push(dir);
            async move { Some(free) }.boxed()
        })
    };
    let result = download_rom_set(DownloadRomSetOptions {
        areas: vec![area("PS3 HDD", "Q:/Emulation/Updates and DLC/PS3")],
        free_bytes: Some(free_bytes),
        ..options(
            &[
                file("ps3/Game.iso", 10),
                file("PS3 HDD/dev_hdd0/game/BLUS30443/big.edat", 500),
            ],
            t.dir("client"),
            fetcher(|_| async { bail!("nothing is fetched") }),
        )
    })
    .await;
    assert_fails(result, "Not enough free space in the PS3 HDD");
    assert!(asked.lock()[0].starts_with("Q:"));
}

// describe('PS3 HDD partial files and limits')

#[tokio::test]
async fn never_resumes_a_part_of_another_version_of_a_file_and_drops_it() {
    let t = Fixture::new();
    let hdd = t.dir("hdd");
    let folder = at(&hdd, "dev_hdd0/game/BLUS30443");
    let target = folder.join("EBOOT.BIN");
    let froms = log();
    let run = |mtime_ms: i64, data: &'static [u8]| {
        let froms = froms.clone();
        let fetch = fetcher(move |req| {
            froms.lock().push(req.from);
            append(&req.dest, &data[req.from as usize..]);
            async { Ok(()) }
        });
        download_rom_set(DownloadRomSetOptions {
            areas: vec![area("PS3 HDD", &hdd)],
            ..options(&[timed(EBOOT_BIN, 6, mtime_ms)], t.dir("client"), fetch)
        })
    };
    // Half of version 1 (time 1000) is there; the host now has version 2 (time 2000).
    write(&folder.join("EBOOT.BIN.t1000.part"), "OLD");
    run(2000, b"NEWNEW").await.expect("the download");
    assert_eq!(std::mem::take(&mut *froms.lock()), [0]);
    assert_eq!(read(&target), "NEWNEW");
    assert_eq!(names_in(&folder), ["EBOOT.BIN"]);

    // A part of the same version resumes.
    std::fs::remove_file(&target).expect("rm");
    write(&folder.join("EBOOT.BIN.t3000.part"), "abc");
    run(3000, b"abcdef").await.expect("the download");
    assert_eq!(*froms.lock(), [3]);
    assert_eq!(read(&target), "abcdef");
}

#[tokio::test]
async fn keeps_a_copy_an_hour_off_a_fat_drive_after_a_daylight_saving_change() {
    let t = Fixture::new();
    let hdd = t.dir("hdd");
    let target = at(&hdd, "dev_hdd0/game/BLUS30443/PARAM.SFO");
    write(&target, "same");
    // 2026-03-01
    let time = 1_772_323_200_000;
    touch(&target, time + 3_600_000);
    let fetched = log();
    download_rom_set(DownloadRomSetOptions {
        areas: vec![area("PS3 HDD", &hdd)],
        ..options(
            &[timed(PARAM_SFO, 4, time)],
            t.dir("client"),
            recording(&fetched),
        )
    })
    .await
    .expect("the download");
    assert!(fetched.lock().is_empty());
}

#[tokio::test]
async fn refuses_area_paths_the_area_does_not_take() {
    let t = Fixture::new();
    let areas = vec![RomArea {
        allows: Some(Arc::new(|segments: &[String]| segments[0] == "ok")),
        ..area("PS3 HDD", t.dir("hdd"))
    }];
    assert_eq!(
        rom_target(&t.roms, "PS3 HDD/ok/file", &areas),
        Some(t.dir("hdd/ok/file"))
    );
    assert_eq!(rom_target(&t.roms, "PS3 HDD/no/file", &areas), None);
    assert_fails(
        download_rom_set(DownloadRomSetOptions {
            areas,
            ..options(&[file("PS3 HDD/no/file", 1)], t.dir("client"), no_fetch())
        })
        .await,
        "Unsafe file path",
    );
}

// describe('a newer PS3 HDD copy on the client')

#[tokio::test]
async fn is_kept_an_update_installed_on_this_pc_itself_is_never_downgraded() {
    let t = Fixture::new();
    let hdd = t.dir("hdd");
    let target = at(&hdd, "dev_hdd0/game/BLUS30443/PARAM.SFO");
    write(&target, "0105");
    // 2026-01-01
    let host = 1_767_225_600_000;
    touch(&target, host + DAY_MS);
    let fetched = log();
    download_rom_set(DownloadRomSetOptions {
        areas: vec![area("PS3 HDD", &hdd)],
        ..options(
            // The host's older copy is another size: still not downloaded.
            &[timed(PARAM_SFO, 9, host)],
            t.dir("client"),
            recording(&fetched),
        )
    })
    .await
    .expect("the download");
    assert!(fetched.lock().is_empty());
    assert_eq!(read(&target), "0105");
}

// describe('a keep-existing area (texture packs)')

#[tokio::test]
async fn never_replaces_a_file_already_on_this_pc_whatever_its_size_and_fetches_only_what_is_missing(
) {
    let t = Fixture::new();
    let dest = t.dir("client");
    let tex = t.dir("texturepacks");
    let texture_area = |keep: bool| RomArea {
        keep_existing: Some(keep),
        ..area("Texture Packs", &tex)
    };
    // The client's own edit: another size than the host's.
    let mine = at(&tex, "pcsx2/SLUS-20777/a.png");
    write(&mine, "mine, edited");
    let (fetched, steps) = (log(), log());
    let written = download_rom_set(DownloadRomSetOptions {
        areas: vec![texture_area(true)],
        on_progress: into_steps(&steps),
        ..options(
            &[
                file("ps2/Game.iso", 3),
                file("Texture Packs/pcsx2/SLUS-20777/a.png", 2),
                file("Texture Packs/pcsx2/SLUS-20777/b.png", 2),
            ],
            dest.clone(),
            filling(&fetched),
        )
    })
    .await
    .expect("the download");
    assert_eq!(
        sorted(std::mem::take(&mut *fetched.lock())),
        ["Texture Packs/pcsx2/SLUS-20777/b.png", "ps2/Game.iso"]
    );
    assert_eq!(read(&mine), "mine, edited");
    assert!(written.contains(&mine));
    assert_last_step(&steps, 7);
    // Without the flag (the PS3 HDD), a copy of another size is replaced.
    download_rom_set(DownloadRomSetOptions {
        areas: vec![texture_area(false)],
        ..options(
            &[file("Texture Packs/pcsx2/SLUS-20777/a.png", 2)],
            dest,
            filling(&fetched),
        )
    })
    .await
    .expect("the download");
    assert_eq!(*fetched.lock(), ["Texture Packs/pcsx2/SLUS-20777/a.png"]);
}

#[tokio::test]
async fn keep_same_size_keeps_a_copy_of_the_same_size_whatever_its_time_a_newer_one_too_and_replaces_an_older_one(
) {
    let t = Fixture::new();
    let upd = t.dir("Updates and DLC");
    let sw = upd.join("Switch");
    // 2026-06-01
    let host = 1_780_272_000_000;
    // Same size, older: copied by hand. Other size, newer: installed here. Other size, older: replaced.
    for (name, content, time) in [
        ("same.nsp", "abc", host - DAY_MS),
        ("newer.nsp", "mine!", host + DAY_MS),
        ("older.nsp", "x", host - DAY_MS),
    ] {
        write(&sw.join(name), content);
        touch(&sw.join(name), time);
    }
    let fetched = log();
    let fetch = {
        let fetched = fetched.clone();
        fetcher(move |req| {
            append(&req.dest, b"new");
            (req.on_bytes)(req.size);
            fetched.lock().push(req.path);
            async { Ok(()) }
        })
    };
    let files: Vec<RomFile> = ["same", "newer", "older", "missing"]
        .iter()
        .map(|n| timed(&format!("Updates and DLC/Switch/{n}.nsp"), 3, host))
        .collect();
    download_rom_set(DownloadRomSetOptions {
        areas: vec![RomArea {
            keep_same_size: Some(true),
            ..area("Updates and DLC", &upd)
        }],
        ..options(&files, t.dir("client"), fetch)
    })
    .await
    .expect("the download");
    assert_eq!(
        sorted(fetched.lock().clone()),
        [
            "Updates and DLC/Switch/missing.nsp",
            "Updates and DLC/Switch/older.nsp"
        ]
    );
    assert_eq!(read(&sw.join("same.nsp")), "abc");
    assert_eq!(read(&sw.join("newer.nsp")), "mine!");
    assert_eq!(read(&sw.join("older.nsp")), "new");
}

// describe('an optional area (a Switch game updates)')

fn switch_files() -> [RomFile; 3] {
    [
        file("Updates and DLC/Switch/a.nsp", 3),
        file("switch/Game.xci", 4),
        file("Updates and DLC/Switch/b.nsp", 3),
    ]
}

fn switch_area(t: &Fixture) -> RomArea {
    RomArea {
        optional: Some(true),
        ..area("Updates and DLC", t.dir("Updates and DLC"))
    }
}

fn into_skipped(skipped: &Log<String>) -> Option<Arc<dyn Fn(&str, &str) + Send + Sync>> {
    let skipped = skipped.clone();
    Some(Arc::new(move |path, reason| {
        skipped.lock().push(format!("{path}: {reason}"))
    }))
}

#[tokio::test]
async fn comes_after_the_game_and_a_file_that_fails_is_skipped_never_the_game() {
    let t = Fixture::new();
    let (order, skipped) = (log(), log());
    let fetch = {
        let order = order.clone();
        fetcher(move |req| {
            order.lock().push(req.path.clone());
            async move {
                if req.path.ends_with("a.nsp") {
                    bail!("the host is still writing it");
                }
                append(&req.dest, &vec![0; req.size as usize]);
                (req.on_bytes)(req.size);
                Ok(())
            }
        })
    };
    let written = download_rom_set(DownloadRomSetOptions {
        areas: vec![switch_area(&t)],
        concurrency: Some(1),
        on_skipped: into_skipped(&skipped),
        ..options(&switch_files(), t.dir("client"), fetch)
    })
    .await
    .expect("the download");
    assert_eq!(order.lock()[0], "switch/Game.xci");
    assert_eq!(
        *skipped.lock(),
        ["Updates and DLC/Switch/a.nsp: the host is still writing it"]
    );
    let names: Vec<String> = written
        .iter()
        .filter_map(|p| Some(p.file_name()?.to_string_lossy().into_owned()))
        .collect();
    assert_eq!(sorted(names), ["Game.xci", "b.nsp"]);
    assert!(!t.dir("Updates and DLC/Switch/a.nsp").exists());
}

#[tokio::test]
async fn is_left_out_when_there_is_room_for_the_game_but_not_for_it_too() {
    let t = Fixture::new();
    let (fetched, skipped) = (log(), log::<String>());
    download_rom_set(DownloadRomSetOptions {
        areas: vec![switch_area(&t)],
        on_skipped: {
            let skipped = skipped.clone();
            Some(Arc::new(move |path, _| {
                skipped.lock().push(path.to_string())
            }))
        },
        free_bytes: free(Some(6)),
        ..options(&switch_files(), t.dir("client"), filling(&fetched))
    })
    .await
    .expect("the download");
    assert_eq!(*fetched.lock(), ["switch/Game.xci"]);
    assert_eq!(
        sorted(skipped.lock().clone()),
        [
            "Updates and DLC/Switch/a.nsp",
            "Updates and DLC/Switch/b.nsp"
        ]
    );
}

#[tokio::test]
async fn a_cancel_still_cancels() {
    let t = Fixture::new();
    let signal = CancellationToken::new();
    let fetch = {
        let signal = signal.clone();
        fetcher(move |req| {
            if req.path.ends_with(".nsp") {
                signal.cancel();
            }
            append(&req.dest, &vec![0; req.size as usize]);
            (req.on_bytes)(req.size);
            async { Ok(()) }
        })
    };
    let err = download_rom_set(DownloadRomSetOptions {
        areas: vec![switch_area(&t)],
        signal: Some(signal),
        ..options(&switch_files(), t.dir("client"), fetch)
    })
    .await
    .expect_err("a cancel");
    assert!(err.is::<RomDownloadCancelled>(), "{err}");
}

// describe('many small files')

#[tokio::test]
async fn fetches_a_few_at_once_an_area_all_before_the_game_and_the_sheets_last() {
    let t = Fixture::new();
    let tex = t.dir("texturepacks");
    let mut files = vec![
        file("psx/Game.cue", 2),
        file("psx/Game.bin", 3),
        file("psx/extra1.bin", 1),
        file("psx/extra2.bin", 1),
    ];
    files.extend(
        (0..12).map(|i| file(&format!("Texture Packs/duckstation/SCUS-99998/t{i}.png"), 4)),
    );
    // (running, most)
    let running = Arc::new(Mutex::new((0usize, 0usize)));
    let (started, finished) = (log::<String>(), log::<String>());
    let fetch = {
        let (running, started, finished) = (running.clone(), started.clone(), finished.clone());
        fetcher(move |req| {
            let (running, started, finished) = (running.clone(), started.clone(), finished.clone());
            async move {
                started.lock().push(req.path.clone());
                {
                    let mut running = running.lock();
                    running.0 += 1;
                    running.1 = running.1.max(running.0);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
                append(&req.dest, &vec![1; req.size as usize]);
                (req.on_bytes)(req.size);
                running.lock().0 -= 1;
                finished.lock().push(req.path);
                Ok(())
            }
        })
    };
    let written = download_rom_set(DownloadRomSetOptions {
        areas: vec![RomArea {
            keep_existing: Some(true),
            ..area("Texture Packs", &tex)
        }],
        ..options(&files, t.dir("client"), fetch)
    })
    .await
    .expect("the download");
    assert_eq!(written.len(), files.len());
    let most = running.lock().1;
    assert!(most > 1);
    // One short of the host's per-client stream limit, so Emulation sync still gets a turn.
    assert!(most <= MAX_FILE_STREAMS_PER_CLIENT - 1);
    let is_tex = |p: &String| p.starts_with("Texture Packs/");
    let (started, finished) = (started.lock().clone(), finished.lock().clone());
    // Every texture file is in place before a file of the game starts.
    assert!(finished[..12].iter().all(is_tex));
    assert_eq!(started.iter().position(|p| !is_tex(p)), Some(12));
    // The sheet starts only once everything else is done.
    assert_eq!(started.last().map(String::as_str), Some("psx/Game.cue"));
    assert!(!finished[..finished.len() - 1].contains(&"psx/Game.cue".to_string()));
    for i in 0..12 {
        assert!(at(&tex, &format!("duckstation/SCUS-99998/t{i}.png")).exists());
    }
}

#[tokio::test]
async fn hundreds_of_tiny_files_do_not_flood_the_progress_the_first_and_the_last_still_go_out() {
    let t = Fixture::new();
    let files: Vec<RomFile> = (0..300)
        .map(|i| file(&format!("snes/t{i}.png"), 2))
        .collect();
    let steps = log();
    download_rom_set(DownloadRomSetOptions {
        on_progress: into_steps(&steps),
        // A fixed clock: only the forced emits can go out.
        now: Some(Arc::new(|| 1000)),
        ..options(&files, t.dir("client"), filling(&log()))
    })
    .await
    .expect("the download");
    assert!(steps.lock().len() <= 3);
    {
        let steps = steps.lock();
        assert_eq!((steps[0].bytes_done, steps[0].file_index), (0, 0));
    }
    assert_last_step(&steps, 600);
}

#[tokio::test]
async fn a_failure_stops_the_other_files_of_the_batch_and_is_the_one_reported() {
    let t = Fixture::new();
    let files: Vec<RomFile> = (0..8).map(|i| file(&format!("snes/f{i}.bin"), 2)).collect();
    let stopped = log();
    let fetch = {
        let stopped = stopped.clone();
        fetcher(move |req| {
            let stopped = stopped.clone();
            async move {
                if req.path == "snes/f1.bin" {
                    // Once its siblings are under way.
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    bail!("host fell over");
                }
                let signal = req.signal.expect("a signal");
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                    _ = signal.cancelled() => {
                        stopped.lock().push(req.path);
                        return Err(anyhow!("aborted"));
                    }
                }
                append(&req.dest, &vec![1; req.size as usize]);
                (req.on_bytes)(req.size);
                Ok(())
            }
        })
    };
    let err = download_rom_set(options(&files, t.dir("client"), fetch))
        .await
        .expect_err("the failure");
    assert_eq!(err.to_string(), "host fell over");
    let stopped = stopped.lock().len();
    assert!(stopped > 0);
    // Nothing after the batch's workers was started.
    assert!(stopped <= 3);
}

// describe('openRomFile on a large set')

#[tokio::test]
async fn looks_files_up_by_path_whatever_their_case() {
    let t = Fixture::new();
    t.put("snes/Game.sfc", "ab");
    let mut files = vec![file("snes/Game.sfc", 2)];
    files.extend((0..5000).map(|i| file(&format!("snes/missing{i}.bin"), 1)));
    let mut set = RomFileSet {
        files,
        total_bytes: 5002,
    };
    let game = game("snes/Game.sfc");
    assert_eq!(
        open_rom_file(&game, &t.roms, "SNES/game.SFC", Some(&set), &[])
            .await
            .expect("the file"),
        OpenedRomFile {
            path: at(&t.roms, "snes/Game.sfc"),
            size: 2
        }
    );
    assert_fails(
        open_rom_file(&game, &t.roms, "snes/missing4999.bin", Some(&set), &[]).await,
        "no longer on this PC",
    );
    assert_fails(
        open_rom_file(&game, &t.roms, "snes/other.bin", Some(&set), &[]).await,
        "Not a file",
    );
    // A set whose list grew is indexed again.
    set.files.push(file("snes/late.bin", 1));
    t.put("snes/late.bin", "x");
    assert_eq!(
        open_rom_file(&game, &t.roms, "snes/late.bin", Some(&set), &[])
            .await
            .expect("the file")
            .size,
        1
    );
}

// describe('a dumped PS4 game folder')

const PS4: &str = "ps4/GRAVITY RUSH 2 - [EU]";

fn ps4(rel: &str) -> String {
    format!("{PS4}/{rel}")
}

fn dump(t: &Fixture) {
    t.put(&ps4("eboot.bin"), "EEEE");
    t.put(&ps4("sce_sys/param.sfo"), "pp");
    t.put(&ps4("sce_module/libc.prx"), "mmmmmm");
    t.put(&ps4("data/level/a.pak"), "0123456789");
}

fn ps4_game() -> RomGameRef {
    on_platform(&ps4("eboot.bin"), "ps4")
}

/// Sends the host's own files, from where the request resumes.
fn copying(roms: &Path) -> impl Fn(&RomFetchRequest) + Clone + Send + Sync + 'static {
    let roms = roms.to_path_buf();
    move |req| {
        let data = std::fs::read(at(&roms, &req.path)).expect("the host's file");
        let rest = &data[req.from as usize..];
        append(&req.dest, rest);
        (req.on_bytes)(rest.len() as i64);
    }
}

#[tokio::test]
async fn is_the_whole_folder_subfolders_included_with_the_eboot_bin_first() {
    let t = Fixture::new();
    dump(&t);
    t.put("ps4/Other Game/eboot.bin", "x");
    let folder = at(&t.roms, PS4);
    let set = t
        .set(&RomGameRef {
            rom_path: Some(folder.join("eboot.bin").to_string_lossy().into_owned()),
            extra: game_folder(&folder),
            ..ps4_game()
        })
        .await
        .expect("the set");
    assert_eq!(set.files[0].path, ps4("eboot.bin"));
    assert_eq!(
        sorted(paths(&set.files)),
        [
            ps4("data/level/a.pak"),
            ps4("eboot.bin"),
            ps4("sce_module/libc.prx"),
            ps4("sce_sys/param.sfo")
        ]
    );
    assert_eq!(set.total_bytes, 22);
}

#[tokio::test]
async fn is_found_by_the_platform_rule_when_the_record_has_no_game_folder() {
    let t = Fixture::new();
    dump(&t);
    assert_eq!(t.set(&ps4_game()).await.expect("the set").total_bytes, 22);
}

#[tokio::test]
async fn stays_a_lone_file_for_other_platforms_and_for_an_eboot_bin_right_in_the_system_folder() {
    let t = Fixture::new();
    dump(&t);
    t.put("ps4/eboot.bin", "abc");
    t.put("ps4/stray.bin", "zz");
    let in_system_folder = on_platform("ps4/eboot.bin", "ps4");
    assert_eq!(
        t.set(&in_system_folder).await.expect("the set").files,
        [file("ps4/eboot.bin", 3)]
    );
    let other_platform = on_platform(&ps4("eboot.bin"), "psvita");
    assert_eq!(
        t.set(&other_platform).await.expect("the set").files,
        [file(&ps4("eboot.bin"), 4)]
    );
    // A gameFolder that is not the eboot's folder is not trusted.
    let wrong_folder = RomGameRef {
        extra: game_folder(&t.roms.join("ps4")),
        ..game(&ps4("eboot.bin"))
    };
    assert_eq!(
        t.set(&wrong_folder).await.expect("the set").files,
        [file(&ps4("eboot.bin"), 4)]
    );
}

#[tokio::test]
async fn has_its_own_higher_file_cap_other_folders_keep_theirs() {
    let t = Fixture::new();
    dump(&t);
    t.put("ps3/Game.ps3/PS3_GAME/PARAM.SFO", "p");
    t.put("ps3/Game.ps3/PS3_GAME/USRDIR/EBOOT.BIN", "e");
    t.put("ps3/Game.ps3/PS3_GAME/ICON0.PNG", "i");
    let limits = RomFileSetOptions {
        directory_files: Some(2),
        game_folder_files: Some(4),
    };
    let set = rom_file_set(&ps4_game(), &t.roms, limits)
        .await
        .expect("the set");
    assert_eq!(set.files.len(), 4);
    assert_fails(
        rom_file_set(&game("ps3/Game.ps3"), &t.roms, limits).await,
        "too many files",
    );
    t.put(&ps4("data/level/b.pak"), "b");
    assert_fails(
        rom_file_set(&ps4_game(), &t.roms, limits).await,
        "too many files",
    );
}

#[tokio::test]
async fn downloads_to_the_same_relative_paths_the_eboot_bin_last_completing_an_eboot_only_copy() {
    let t = Fixture::new();
    dump(&t);
    let set = t.set(&ps4_game()).await.expect("the set");
    let folder = at(&t.dir("client"), PS4);
    // What an older PlayOut downloaded: the eboot.bin alone.
    write(&folder.join("eboot.bin"), "EEEE");
    let (fetched, steps) = (log(), log());
    let fetch = {
        let (fetched, copy) = (fetched.clone(), copying(&t.roms));
        fetcher(move |req| {
            copy(&req);
            fetched.lock().push(req.path);
            async { Ok(()) }
        })
    };
    download_rom_set(DownloadRomSetOptions {
        on_progress: into_steps(&steps),
        ..options(&set.files, t.dir("client"), fetch)
    })
    .await
    .expect("the download");
    assert_eq!(
        sorted(fetched.lock().clone()),
        [
            ps4("data/level/a.pak"),
            ps4("sce_module/libc.prx"),
            ps4("sce_sys/param.sfo")
        ]
    );
    assert_last_step(&steps, 22);
    assert_eq!(read(&at(&folder, "sce_module/libc.prx")), "mmmmmm");
    assert_eq!(
        write_order(&set.files).last().map(|f| f.path.clone()),
        Some(ps4("eboot.bin"))
    );
}

// describe('an eboot-only copy completed in steps')

/// The games a ROM scan of the client's folder finds, by path.
async fn scan(client: &Path) -> Vec<PathBuf> {
    scan_rom_root(RomScanOptions {
        roms_root: client.to_path_buf(),
        find_system_for_folder: Arc::new(|name| CATALOG.find_system_for_folder(name).cloned()),
        log: Logger::silent(),
        progress: None,
        max_depth: None,
        arcade_assets: None,
    })
    .await
    .games
    .into_iter()
    .map(|g| PathBuf::from(g.rom_path.unwrap_or_default()))
    .collect()
}

/// The host's dump, and the client's copy of its eboot.bin alone. Answers the set's files.
async fn eboot_only(t: &Fixture) -> Vec<RomFile> {
    dump(t);
    write(&at(&t.dir("client"), &ps4("eboot.bin")), "EEEE");
    t.set(&ps4_game()).await.expect("the set").files
}

#[derive(Clone, Copy, PartialEq)]
enum Stop {
    Pause,
    Cancel,
    Fail,
}

async fn moves_the_eboot_bin_aside_first(stop: Stop) {
    let t = Fixture::new();
    let files = eboot_only(&t).await;
    let client = t.dir("client");
    let control = CancellationToken::new();
    let steps = log();
    let count = Arc::new(AtomicUsize::new(0));
    let fetch = {
        let (control, client, copy) = (control.clone(), client.clone(), copying(&t.roms));
        fetcher(move |req| {
            let (control, client, copy) = (control.clone(), client.clone(), copy.clone());
            let n = count.fetch_add(1, Ordering::SeqCst);
            async move {
                // Mid-download the folder is no game either.
                if n == 0 {
                    assert!(scan(&client).await.is_empty());
                }
                if n == 1 {
                    if stop == Stop::Fail {
                        bail!("connection lost");
                    }
                    control.cancel();
                    bail!("aborted");
                }
                copy(&req);
                Ok(())
            }
        })
    };
    let result = download_rom_set(DownloadRomSetOptions {
        signal: Some(control),
        remove_parts_on_cancel: Some(Arc::new(move || stop == Stop::Cancel)),
        concurrency: Some(1),
        on_progress: into_steps(&steps),
        ..DownloadRomSetOptions::new(files, client.clone(), fetch)
    })
    .await;
    assert_fails(
        result,
        if stop == Stop::Fail {
            "connection lost"
        } else {
            "cancel"
        },
    );
    // The eboot.bin counted as done from the start: nothing of it was fetched.
    {
        let steps = steps.lock();
        assert_eq!((steps[0].bytes_done, steps[0].bytes_total), (4, 22));
    }
    assert!(!at(&client, &ps4("eboot.bin")).exists());
    assert!(scan(&client).await.is_empty());
}

#[tokio::test]
async fn moves_the_eboot_bin_aside_first_so_a_pause_after_one_file_leaves_no_game_to_scan() {
    moves_the_eboot_bin_aside_first(Stop::Pause).await;
}

#[tokio::test]
async fn moves_the_eboot_bin_aside_first_so_a_cancel_after_one_file_leaves_no_game_to_scan() {
    moves_the_eboot_bin_aside_first(Stop::Cancel).await;
}

#[tokio::test]
async fn moves_the_eboot_bin_aside_first_so_a_fail_after_one_file_leaves_no_game_to_scan() {
    moves_the_eboot_bin_aside_first(Stop::Fail).await;
}

#[tokio::test]
async fn puts_the_eboot_bin_back_last_once_the_rest_is_in_without_fetching_it() {
    let t = Fixture::new();
    let files = eboot_only(&t).await;
    let client = t.dir("client");
    let eboot = at(&client, &ps4("eboot.bin"));
    let control = CancellationToken::new();
    let count = AtomicUsize::new(0);
    let fetch = {
        let (control, copy) = (control.clone(), copying(&t.roms));
        fetcher(move |req| {
            let stopped = count.fetch_add(1, Ordering::SeqCst) == 1;
            if stopped {
                control.cancel();
            } else {
                copy(&req);
            }
            async move {
                if stopped {
                    bail!("aborted");
                }
                Ok(())
            }
        })
    };
    let result = download_rom_set(DownloadRomSetOptions {
        signal: Some(control),
        concurrency: Some(1),
        ..DownloadRomSetOptions::new(files.clone(), client.clone(), fetch)
    })
    .await;
    assert_fails(result, "cancel");
    // Resumed: the eboot.bin is back only after the last other file.
    let (order, steps) = (log(), log());
    let fetch = {
        let (order, client, copy) = (order.clone(), client.clone(), copying(&t.roms));
        fetcher(move |req| {
            let (client, copy) = (client.clone(), copy.clone());
            order.lock().push(req.path.clone());
            async move {
                assert!(scan(&client).await.is_empty());
                copy(&req);
                Ok(())
            }
        })
    };
    download_rom_set(DownloadRomSetOptions {
        on_progress: into_steps(&steps),
        ..options(&files, client.clone(), fetch)
    })
    .await
    .expect("the download");
    assert!(!order.lock().contains(&ps4("eboot.bin")));
    assert_eq!(read(&eboot), "EEEE");
    let folder = at(&client, PS4);
    assert!(!names_in(&folder).iter().any(|f| f.ends_with(".part")));
    assert!(steps.lock()[0].bytes_done >= 4);
    assert_last_step(&steps, 22);
    assert_eq!(scan(&client).await, [eboot]);
}

#[tokio::test]
async fn leaves_a_complete_copy_alone() {
    let t = Fixture::new();
    dump(&t);
    let files = t.set(&ps4_game()).await.expect("the set").files;
    let client = t.dir("client");
    let copy = copying(&t.roms);
    let fetch = fetcher(move |req| {
        copy(&req);
        async { Ok(()) }
    });
    // The drive's own free space is asked here (no free_bytes given).
    download_rom_set(DownloadRomSetOptions::new(
        files.clone(),
        client.clone(),
        fetch,
    ))
    .await
    .expect("the download");
    let fetched = log();
    download_rom_set(DownloadRomSetOptions::new(
        files,
        client.clone(),
        recording(&fetched),
    ))
    .await
    .expect("the download");
    assert!(fetched.lock().is_empty());
    let eboot = at(&client, &ps4("eboot.bin"));
    assert_eq!(read(&eboot), "EEEE");
    assert_eq!(scan(&client).await, [eboot]);
}

#[tokio::test]
async fn downloads_a_whole_folder_to_an_empty_client_the_eboot_bin_last() {
    let t = Fixture::new();
    dump(&t);
    let set = t.set(&ps4_game()).await.expect("the set");
    let order = log();
    let fetch = {
        let (order, copy) = (order.clone(), copying(&t.roms));
        fetcher(move |req| {
            copy(&req);
            order.lock().push(req.path);
            async { Ok(()) }
        })
    };
    download_rom_set(DownloadRomSetOptions {
        concurrency: Some(1),
        ..options(&set.files, t.dir("client"), fetch)
    })
    .await
    .expect("the download");
    assert_eq!(order.lock().len(), 4);
    assert_eq!(order.lock().last(), Some(&ps4("eboot.bin")));
    assert_eq!(
        read(&at(&t.dir("client"), &ps4("data/level/a.pak"))),
        "0123456789"
    );
}

#[tokio::test]
async fn checks_the_free_space_for_the_whole_folder() {
    let t = Fixture::new();
    dump(&t);
    let set = t.set(&ps4_game()).await.expect("the set");
    let result = download_rom_set(DownloadRomSetOptions {
        free_bytes: free(Some(10)),
        ..options(&set.files, t.dir("client"), no_fetch())
    })
    .await;
    assert_fails(result, "Not enough free space");
}
