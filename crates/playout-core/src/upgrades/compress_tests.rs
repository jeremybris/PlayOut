use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::anyhow;
use async_trait::async_trait;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::upgrades::{CompressAlgorithm, CompressStateState};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::compress::{
    compact_args, compact_file_batches, compress_folder, compress_state_of, compress_unavailable,
    is_compressible_file, list_folder_files, measure_folder, measure_folder_script,
    parse_compact_database, parse_folder_measure, parse_volume_info, uncompress_folder,
    volume_info_script, CompactAction, CompactDeps, CompactFileAction, CompactLineCounter,
    CompactSpawn, CompactSpawnResult, CompressCounts, CompressFolderOptions, CompressIo,
    CompressOutcome, CompressProgress, CompressStat, CompressedSize, FolderMeasure, FreeSpace,
    MeasureDeps, UnavailableDeps, UncompressFolderOptions, VolumeInfo, VolumeInfoFn, COMPACT_EXE,
};
use crate::emulator_setup::junction::symlink_junction;
use crate::util::fs::{list_dir, Dirent};

struct Root(tempfile::TempDir);

impl Root {
    fn new() -> Self {
        Root(
            tempfile::Builder::new()
                .prefix("playout-compress-")
                .tempdir()
                .unwrap(),
        )
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn file(&self, rel: &str, size: usize) -> PathBuf {
        let path = self.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![1u8; size]).unwrap();
        path
    }
}

#[derive(Debug, Clone)]
struct Call {
    args: Vec<String>,
    cwd: PathBuf,
}

type Calls = Arc<Mutex<Vec<Call>>>;

/// A fake compact.exe: prints one result line per file argument.
fn fake_spawn(calls: &Calls, code: Option<i32>, silent: &[&str]) -> CompactSpawn {
    let calls = calls.clone();
    let silent: HashSet<String> = silent.iter().map(|s| s.to_string()).collect();
    Arc::new(move |_exe, args, options| {
        calls.lock().push(Call {
            args: args.to_vec(),
            cwd: options.cwd.clone(),
        });
        let files: Vec<&String> = args.iter().filter(|a| !a.starts_with('/')).collect();
        let mut text = format!(
            "\r\n Compressing files in {}\\\r\n\r\n",
            options.cwd.display()
        );
        for f in files.iter().filter(|f| !silent.contains(**f)) {
            text.push_str(&format!("{f}    5000 :    4096 = 1.2 to 1 [OK]\r\n"));
        }
        text.push_str(&format!(
            "\r\n{} files within 1 directories were compressed.\r\n",
            files.len()
        ));
        async move {
            // Streamed in small pieces (lines split across chunks), as compact.exe does.
            let chars: Vec<char> = text.chars().collect();
            for piece in chars.chunks(7) {
                (options.on_stdout)(&piece.iter().collect::<String>());
            }
            Ok(CompactSpawnResult { code })
        }
        .boxed()
    })
}

fn ok_spawn(calls: &Calls) -> CompactSpawn {
    fake_spawn(calls, Some(0), &[])
}

fn no_progress() -> CompressProgress {
    Arc::new(|_| {})
}

type Reports = Arc<Mutex<Vec<Option<f64>>>>;

fn recorder() -> (CompressProgress, Reports) {
    let reports = Reports::default();
    let seen = reports.clone();
    (Arc::new(move |p| seen.lock().push(p.progress)), reports)
}

fn outcome(ok: bool, message: &str) -> CompressOutcome {
    CompressOutcome {
        ok,
        message: message.to_string(),
    }
}

fn free(bytes: i64) -> Option<FreeSpace> {
    Some(Arc::new(move |_| async move { Ok(Some(bytes)) }.boxed()))
}

fn sorted(items: &[String]) -> Vec<String> {
    let mut items = items.to_vec();
    items.sort();
    items
}

/// compress_folder with nothing optional.
async fn compress(root: &Root, algorithm: CompressAlgorithm, deps: CompactDeps) -> CompressOutcome {
    compress_folder(
        root.path(),
        algorithm,
        &no_progress(),
        &CancellationToken::new(),
        &deps,
        CompressFolderOptions::default(),
    )
    .await
}

// compactArgs

#[test]
fn builds_the_spec_flags_for_each_action() {
    assert_eq!(
        compact_args(
            CompactAction::Compress,
            Path::new("D:\\Games\\X\\"),
            Some(CompressAlgorithm::Lzx),
            None
        ),
        ["/C", "/S:D:\\Games\\X", "/A", "/I", "/EXE:LZX"]
    );
    let dir = Path::new("D:\\Games\\X");
    assert!(compact_args(CompactAction::Compress, dir, None, None)
        .contains(&"/EXE:XPRESS8K".to_string()));
    assert!(compact_args(
        CompactAction::Compress,
        dir,
        Some(CompressAlgorithm::Xpress16k),
        Some(true)
    )
    .contains(&"/F".to_string()));
    assert_eq!(
        compact_args(CompactAction::Uncompress, dir, None, None),
        ["/U", "/S:D:\\Games\\X", "/A", "/I", "/EXE"]
    );
    assert_eq!(
        compact_args(CompactAction::Query, dir, None, None),
        ["/Q", "/S:D:\\Games\\X", "/A"]
    );
}

// compactFileBatches

#[test]
fn keeps_every_command_line_under_the_limit_and_every_file_once() {
    let files: Vec<String> = (0..2000)
        .map(|i| format!("Content\\Paks\\some long file name {i}.pak"))
        .collect();
    let batches = compact_file_batches(
        CompactFileAction::Compress,
        &files,
        Some(CompressAlgorithm::Xpress4k),
        None,
        None,
    );
    assert!(batches.len() > 1);
    for b in &batches {
        assert_eq!(b[..4], ["/C", "/A", "/I", "/EXE:XPRESS4K"]);
        assert!(b.join(" ").len() + COMPACT_EXE.len() < 32_000);
    }
    let all: Vec<String> = batches.iter().flat_map(|b| b[4..].to_vec()).collect();
    assert_eq!(all, files);
    assert_eq!(
        compact_file_batches(
            CompactFileAction::Uncompress,
            &["a".to_string()],
            None,
            None,
            None
        ),
        [["/U", "/A", "/I", "/EXE", "a"]]
    );
}

// CompactLineCounter

#[test]
fn counts_per_file_lines_only_across_chunks_and_in_any_language() {
    let mut c = CompactLineCounter::new();
    c.push("\r\n Compressing files in C:\\x\\\r\n\r\na1.txt   300000 :  12");
    assert_eq!(c.count, 0);
    c.push("288 = 24.4 to 1 [OK]\r\nb.txt [OK]\r\n\r\n2 files within 1 directories were compressed.\r\n");
    c.push(" Komprimiere Dateien in C:\\y\\\r\nc.bin  5 : 5 = 1,0 zu 1 [OK]");
    assert_eq!(c.count, 2);
    assert_eq!(c.end(), 3);
}

// listFolderFiles / isCompressibleFile

#[tokio::test]
async fn lists_files_with_relative_paths_and_skips_links() {
    let root = Root::new();
    root.file("game.exe", 10);
    root.file("Content\\data.pak", 20);
    std::fs::create_dir(root.path().join("elsewhere")).unwrap();
    // Junctions may be refused; the rest still runs.
    let _ = symlink_junction(&root.path().join("Content"), &root.path().join("link")).await;
    let files = list_folder_files(root.path(), None, None).await;
    let paths: Vec<String> = files.iter().map(|f| f.rel_path.clone()).collect();
    assert_eq!(sorted(&paths), ["Content\\data.pak", "game.exe"]);
    let exe = files.iter().find(|f| f.rel_path == "game.exe");
    assert_eq!(exe.map(|f| f.size), Some(10));
}

#[cfg_attr(not(windows), ignore = "builds its folders with backslashes")]
#[tokio::test]
async fn reads_folders_32_levels_deep_and_no_deeper() {
    let levels = |n: usize| vec!["d"; n].join("\\");
    let root = Root::new();
    root.file(&format!("{}\\in.pak", levels(32)), 10);
    root.file(&format!("{}\\out.pak", levels(33)), 10);
    let files = list_folder_files(root.path(), None, None).await;
    let paths: Vec<&str> = files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(paths, [format!("{}\\in.pak", levels(32))]);
}

#[test]
fn leaves_tiny_files_and_compact_gui_skip_types_alone() {
    assert!(!is_compressible_file("a.pak", 4096));
    assert!(is_compressible_file("a.pak", 4097));
    assert!(!is_compressible_file("Movies\\intro.BK2", 1_000_000));
    assert!(!is_compressible_file("x.mp4", 1_000_000));
    assert!(is_compressible_file("noext", 1_000_000));
    assert!(is_compressible_file(".hidden", 1_000_000));
}

// compressFolder

#[tokio::test]
async fn compresses_eligible_files_in_the_folder_with_progress_to_1() {
    let root = Root::new();
    root.file("game.exe", 5000);
    root.file("Content\\data.pak", 8000);
    root.file("Movies\\intro.bk2", 9000);
    root.file("tiny.ini", 100);
    let calls = Calls::default();
    let (on_progress, reports) = recorder();
    let result = compress_folder(
        root.path(),
        CompressAlgorithm::Xpress16k,
        &on_progress,
        &CancellationToken::new(),
        &CompactDeps::new(ok_spawn(&calls)),
        CompressFolderOptions::default(),
    )
    .await;
    assert_eq!(result, outcome(true, "Compressed 2 files."));
    let calls = calls.lock();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].cwd, root.path());
    assert_eq!(calls[0].args[..4], ["/C", "/A", "/I", "/EXE:XPRESS16K"]);
    assert_eq!(
        sorted(&calls[0].args[4..]),
        ["Content\\data.pak", "game.exe"]
    );
    let progress = reports.lock();
    assert_eq!(progress[0], None);
    assert!(progress.contains(&Some(0.5)));
    assert_eq!(progress.last(), Some(&Some(1.0)));
}

#[tokio::test]
async fn adds_f_when_forced_and_reaches_1_when_compact_exe_skips_files_silently() {
    let root = Root::new();
    root.file("a.pak", 5000);
    root.file("b.pak", 5000);
    let calls = Calls::default();
    let (on_progress, reports) = recorder();
    compress_folder(
        root.path(),
        CompressAlgorithm::Lzx,
        &on_progress,
        &CancellationToken::new(),
        &CompactDeps::new(fake_spawn(&calls, Some(0), &["a.pak", "b.pak"])),
        CompressFolderOptions {
            force: Some(true),
            ..Default::default()
        },
    )
    .await;
    assert!(calls.lock()[0].args.contains(&"/F".to_string()));
    assert_eq!(reports.lock().last(), Some(&Some(1.0)));
}

#[tokio::test]
async fn adds_f_when_the_previous_algorithm_differs_and_not_when_it_is_the_same() {
    let root = Root::new();
    root.file("a.pak", 5000);
    let calls = Calls::default();
    let deps = CompactDeps::new(ok_spawn(&calls));
    for (i, (previous_algorithm, forced)) in [
        (Some(CompressAlgorithm::Xpress8k), true),
        (Some(CompressAlgorithm::Lzx), false),
        (None, false),
    ]
    .into_iter()
    .enumerate()
    {
        compress_folder(
            root.path(),
            CompressAlgorithm::Lzx,
            &no_progress(),
            &CancellationToken::new(),
            &deps,
            CompressFolderOptions {
                previous_algorithm,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(calls.lock()[i].args.contains(&"/F".to_string()), forced);
    }
}

#[tokio::test]
async fn does_not_claim_work_when_compact_exe_skipped_every_file() {
    let root = Root::new();
    root.file("a.pak", 5000);
    root.file("b.pak", 5000);
    let calls = Calls::default();
    let none = compress(
        &root,
        CompressAlgorithm::Lzx,
        CompactDeps::new(fake_spawn(&calls, Some(0), &["a.pak", "b.pak"])),
    )
    .await;
    assert_eq!(
        none,
        outcome(
            true,
            "The game's files were already compressed, so nothing changed."
        )
    );
    let some = compress(
        &root,
        CompressAlgorithm::Lzx,
        CompactDeps::new(fake_spawn(&calls, Some(0), &["a.pak"])),
    )
    .await;
    assert_eq!(
        some,
        outcome(
            true,
            "Compressed 1 file; the others were already compressed."
        )
    );
}

/// Every folder lists the same `entries`; the third listing cancels `signal`.
struct EndlessFolders {
    entries: Vec<Dirent>,
    reads: AtomicUsize,
    signal: CancellationToken,
}

#[async_trait]
impl CompressIo for EndlessFolders {
    async fn readdir(&self, _dir: &Path) -> io::Result<Vec<Dirent>> {
        if self.reads.fetch_add(1, Ordering::SeqCst) + 1 == 3 {
            self.signal.cancel();
        }
        Ok(self.entries.clone())
    }

    async fn stat(&self, _path: &Path) -> io::Result<CompressStat> {
        Ok(CompressStat {
            is_directory: true,
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn stops_counting_files_as_soon_as_it_is_aborted() {
    let root = Root::new();
    for name in ["a", "b", "c"] {
        std::fs::create_dir(root.path().join(name)).unwrap();
    }
    let signal = CancellationToken::new();
    let io = Arc::new(EndlessFolders {
        entries: list_dir(root.path()).await,
        reads: AtomicUsize::new(0),
        signal: signal.clone(),
    });
    assert_eq!(io.entries.len(), 3);
    let calls = Calls::default();
    let deps = CompactDeps {
        io: Some(io.clone()),
        ..CompactDeps::new(ok_spawn(&calls))
    };
    let result = compress_folder(
        root.path(),
        CompressAlgorithm::Xpress8k,
        &no_progress(),
        &signal,
        &deps,
        CompressFolderOptions::default(),
    )
    .await;
    assert_eq!(result, outcome(false, "Compression was stopped."));
    assert_eq!(io.reads.load(Ordering::SeqCst), 3);
    assert_eq!(calls.lock().len(), 0);
    let un = uncompress_folder(
        root.path(),
        &no_progress(),
        &signal,
        &deps,
        UncompressFolderOptions::default(),
    )
    .await;
    assert!(!un.ok);
    assert_eq!(io.reads.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn reports_a_failed_run() {
    let root = Root::new();
    root.file("a.pak", 5000);
    let result = compress(
        &root,
        CompressAlgorithm::Xpress8k,
        CompactDeps::new(fake_spawn(&Calls::default(), Some(1), &[])),
    )
    .await;
    assert!(!result.ok);
    assert!(result.message.contains("closed"));
}

#[tokio::test]
async fn treats_a_throwing_spawn_as_a_failed_run() {
    let root = Root::new();
    root.file("a.pak", 5000);
    let spawn: CompactSpawn = Arc::new(|_, _, _| async { Err(anyhow!("no compact")) }.boxed());
    let result = compress(&root, CompressAlgorithm::Xpress8k, CompactDeps::new(spawn)).await;
    assert!(!result.ok);
}

#[tokio::test]
async fn stops_between_runs_when_aborted() {
    let root = Root::new();
    for i in 0..400 {
        root.file(&format!("d\\{}{i}.pak", "x".repeat(100)), 5000);
    }
    let signal = CancellationToken::new();
    let calls = Calls::default();
    let inner = ok_spawn(&calls);
    let stop = signal.clone();
    let spawn: CompactSpawn = Arc::new(move |exe, args, options| {
        let run = inner(exe, args, options);
        let stop = stop.clone();
        async move {
            let result = run.await;
            stop.cancel();
            result
        }
        .boxed()
    });
    let result = compress_folder(
        root.path(),
        CompressAlgorithm::Xpress8k,
        &no_progress(),
        &signal,
        &CompactDeps::new(spawn),
        CompressFolderOptions::default(),
    )
    .await;
    assert_eq!(result, outcome(false, "Compression was stopped."));
    assert_eq!(calls.lock().len(), 1);
}

#[tokio::test]
async fn refuses_with_too_little_free_space() {
    let root = Root::new();
    root.file("a.pak", 6000);
    let calls = Calls::default();
    let result = compress(
        &root,
        CompressAlgorithm::Xpress8k,
        CompactDeps {
            free_space: free(11_000),
            ..CompactDeps::new(ok_spawn(&calls))
        },
    )
    .await;
    assert!(!result.ok);
    assert_eq!(calls.lock().len(), 0);
}

#[tokio::test]
async fn does_nothing_in_a_folder_with_nothing_worth_compressing() {
    let root = Root::new();
    root.file("a.mp4", 50_000);
    let calls = Calls::default();
    let result = compress(
        &root,
        CompressAlgorithm::Xpress8k,
        CompactDeps::new(ok_spawn(&calls)),
    )
    .await;
    assert!(result.ok);
    assert_eq!(calls.lock().len(), 0);
}

// uncompressFolder

/// uncompress_folder with no progress and a fresh signal.
async fn uncompress(root: &Root, deps: &CompactDeps, on_disk: Option<i64>) -> CompressOutcome {
    uncompress_folder(
        root.path(),
        &no_progress(),
        &CancellationToken::new(),
        deps,
        UncompressFolderOptions { on_disk },
    )
    .await
}

#[tokio::test]
async fn uncompresses_every_file_skip_types_and_tiny_files_included() {
    let root = Root::new();
    root.file("a.pak", 5000);
    root.file("b.mp4", 5000);
    root.file("c.ini", 10);
    let calls = Calls::default();
    let (on_progress, reports) = recorder();
    let result = uncompress_folder(
        root.path(),
        &on_progress,
        &CancellationToken::new(),
        &CompactDeps::new(ok_spawn(&calls)),
        UncompressFolderOptions::default(),
    )
    .await;
    assert_eq!(result, outcome(true, "Uncompressed 3 files."));
    let calls = calls.lock();
    assert_eq!(calls[0].args[..4], ["/U", "/A", "/I", "/EXE"]);
    assert_eq!(sorted(&calls[0].args[4..]), ["a.pak", "b.mp4", "c.ini"]);
    assert_eq!(reports.lock().last(), Some(&Some(1.0)));
}

#[tokio::test]
async fn refuses_when_the_drive_cannot_hold_the_uncompressed_files() {
    // 3 files of 10,000 bytes taking 4,000 each on disk: they grow by 18,000, plus the largest file = 28,000.
    let root = Root::new();
    for name in ["a.pak", "b.pak", "c.pak"] {
        root.file(name, 10_000);
    }
    let calls = Calls::default();
    let measured: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let compressed_size: CompressedSize = {
        let measured = measured.clone();
        Arc::new(move |f| {
            measured.lock().push(f.to_path_buf());
            async { Ok(4000) }.boxed()
        })
    };
    let mut deps = CompactDeps {
        free_space: free(27_999),
        compressed_size: Some(compressed_size),
        ..CompactDeps::new(ok_spawn(&calls))
    };
    let short = uncompress(&root, &deps, None).await;
    assert!(!short.ok);
    assert!(short.message.contains("free space"));
    assert_eq!(calls.lock().len(), 0);
    let mut seen = measured.lock().clone();
    seen.sort();
    assert_eq!(
        seen,
        ["a.pak", "b.pak", "c.pak"].map(|f| root.path().join(f))
    );
    deps.free_space = free(28_000);
    let enough = uncompress(&root, &deps, None).await;
    assert!(enough.ok);
    assert_eq!(calls.lock().len(), 1);
}

#[tokio::test]
async fn uses_the_last_measured_bytes_on_disk_without_compressed_size() {
    let root = Root::new();
    root.file("a.pak", 10_000);
    root.file("b.pak", 10_000);
    let calls = Calls::default();
    // Grows by 20,000 - 8,000 = 12,000, plus 10,000 for the largest file.
    let deps = CompactDeps {
        free_space: free(21_000),
        ..CompactDeps::new(ok_spawn(&calls))
    };
    assert!(!uncompress(&root, &deps, Some(8000)).await.ok);
    assert!(uncompress(&root, &deps, Some(9000)).await.ok);
    // Unknown on-disk size: only the largest file is required.
    assert!(uncompress(&root, &deps, None).await.ok);
    assert_eq!(calls.lock().len(), 2);
}

#[tokio::test]
async fn is_stopped_before_starting_when_already_aborted() {
    let root = Root::new();
    root.file("a.pak", 5000);
    let signal = CancellationToken::new();
    signal.cancel();
    let calls = Calls::default();
    let result = uncompress_folder(
        root.path(),
        &no_progress(),
        &signal,
        &CompactDeps::new(ok_spawn(&calls)),
        UncompressFolderOptions::default(),
    )
    .await;
    assert!(!result.ok);
    assert_eq!(calls.lock().len(), 0);
}

// compressStateOf / measureFolder

#[test]
fn decides_the_state_from_the_counts() {
    let state = |compressed_files, eligible_compressed, changed| {
        compress_state_of(&CompressCounts {
            compressed_files,
            eligible: 3,
            eligible_compressed,
            changed,
        })
    };
    assert_eq!(state(0, 0, None), CompressStateState::None);
    assert_eq!(state(3, 3, None), CompressStateState::Compressed);
    assert_eq!(state(2, 2, None), CompressStateState::Partial);
    assert_eq!(state(2, 2, Some(0)), CompressStateState::Compressed);
    assert_eq!(state(2, 2, Some(1)), CompressStateState::Partial);
}

fn sizes(size: impl Fn(&Path) -> anyhow::Result<i64> + Send + Sync + 'static) -> CompressedSize {
    Arc::new(move |f| futures::future::ready(size(f)).boxed())
}

#[tokio::test]
async fn sums_sizes_and_on_disk_sizes() {
    let root = Root::new();
    let a = root.file("a.pak", 10_000);
    root.file("b.pak", 20_000);
    root.file("c.mp4", 30_000);
    let measure = |compressed_size: CompressedSize| {
        let dir = root.path().to_path_buf();
        async move {
            measure_folder(
                &dir,
                &MeasureDeps {
                    compressed_size,
                    compressed_at: None,
                    io: None,
                },
            )
            .await
        }
    };
    let first = a.clone();
    let none = measure(sizes(move |f| Ok(if f == first { 10_000 } else { -1 }))).await;
    assert_eq!(
        none,
        FolderMeasure {
            size: 60_000,
            on_disk: 60_000,
            state: CompressStateState::None
        }
    );
    let partial = measure(sizes(move |f| {
        if f.ends_with("c.mp4") {
            return Err(anyhow!("locked"));
        }
        Ok(if f == a { 4_000 } else { 20_000 })
    }))
    .await;
    assert_eq!(
        partial,
        FolderMeasure {
            size: 60_000,
            on_disk: 54_000,
            state: CompressStateState::Partial
        }
    );
}

fn set_mtime(path: &Path, iso: &str) {
    let time = chrono::DateTime::parse_from_rfc3339(iso).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time.into())
        .unwrap();
}

#[tokio::test]
async fn tells_a_game_update_apart_from_incompressible_files_with_compressed_at() {
    let root = Root::new();
    let a = root.file("a.pak", 10_000);
    let b = root.file("b.pak", 20_000);
    set_mtime(&a, "2026-01-01T00:00:00Z");
    set_mtime(&b, "2026-01-01T00:00:00Z");
    let compressed_at = chrono::DateTime::parse_from_rfc3339("2026-02-01T00:00:00Z").unwrap();
    let deps = MeasureDeps {
        compressed_size: sizes(move |f| Ok(if f == a { 3_000 } else { 20_000 })),
        compressed_at: Some(compressed_at.timestamp_millis()),
        io: None,
    };
    assert_eq!(
        measure_folder(root.path(), &deps).await.state,
        CompressStateState::Compressed
    );
    set_mtime(&b, "2026-03-01T00:00:00Z");
    assert_eq!(
        measure_folder(root.path(), &deps).await.state,
        CompressStateState::Partial
    );
}

// measureFolderScript / parseFolderMeasure

#[test]
fn quotes_the_folder_and_embeds_the_rules() {
    let script = measure_folder_script(
        Path::new("D:\\Games\\Assassin's Creed"),
        Some(1_700_000_000_000),
    );
    for part in [
        "$dir = 'D:\\Games\\Assassin''s Creed'",
        "[double]1700000000000",
        "'.bk2'",
        "GetCompressedFileSizeW",
        "ReparsePoint",
        "if ($top.depth -lt 32)",
        "$full = $true; break",
        "-and -not $lznt1",
    ] {
        assert!(script.contains(part), "{part}");
    }
    assert!(measure_folder_script(Path::new("D:\\X"), None).contains("[double]0"));
}

#[test]
fn parses_the_result_object_or_its_json() {
    let value = json!({
        "size": 1_400_005,
        "onDisk": 216_389,
        "files": 5,
        "compressedFiles": 2,
        "eligible": 2,
        "eligibleCompressed": 2,
        "changed": null
    });
    assert_eq!(
        parse_folder_measure(&value),
        Some(FolderMeasure {
            size: 1_400_005,
            on_disk: 216_389,
            state: CompressStateState::Compressed
        })
    );
    let with = |key: &str, n: i64| {
        let mut value = value.clone();
        value[key] = json!(n);
        value
    };
    let state = |value| parse_folder_measure(&value).map(|m| m.state);
    assert_eq!(
        state(json!(with("changed", 3).to_string())),
        Some(CompressStateState::Partial)
    );
    assert_eq!(
        state(with("compressedFiles", 0)),
        Some(CompressStateState::None)
    );
    assert_eq!(parse_folder_measure(&json!("nope")), None);
    assert_eq!(parse_folder_measure(&json!({ "size": 1 })), None);
    assert_eq!(parse_folder_measure(&json!([value])), None);
}

// parseCompactDatabase

fn database() -> String {
    json!([
        {
            "SteamID": 10,
            "GameName": "Counter-Strike",
            "Confidence": 2,
            "CompressionResults": [
                { "CompType": 0, "BeforeBytes": 1000, "AfterBytes": 600, "TotalResults": 1 },
                { "CompType": 3, "BeforeBytes": 1000, "AfterBytes": 400, "TotalResults": 3 },
                { "CompType": 1, "BeforeBytes": 0, "AfterBytes": 400, "TotalResults": 9 }
            ],
            "PoorlyCompressedExtensions": { ".mp3": 4739 },
            "TotalFiles": 63
        },
        { "SteamID": 20, "CompressionResults": [] },
        {
            "SteamID": 30,
            "CompressionResults": [
                { "CompType": 1, "BeforeBytes": 100, "AfterBytes": 150, "TotalResults": 2 }
            ]
        },
        { "GameName": "no id", "CompressionResults": [] },
        null
    ])
    .to_string()
}

fn assert_close(actual: Option<&f64>, expected: f64) {
    let actual = *actual.expect("a value");
    assert!((actual - expected).abs() < 0.005, "{actual} != {expected}");
}

#[test]
fn weights_the_ratios_by_their_results() {
    let map = parse_compact_database(&database(), None);
    assert_close(map.get("10"), 1.0 - (0.6 * 1.0 + 0.4 * 3.0) / 4.0);
    assert!(!map.contains_key("20"));
    assert_eq!(map.get("30"), Some(&0.0));
    assert_eq!(map.len(), 2);
}

#[test]
fn can_use_one_algorithm_only() {
    let lzx = parse_compact_database(&database(), Some(CompressAlgorithm::Lzx));
    assert_close(lzx.get("10"), 0.6);
    let xpress8k = parse_compact_database(&database(), Some(CompressAlgorithm::Xpress8k));
    assert!(!xpress8k.contains_key("10"));
}

#[test]
fn gives_an_empty_map_for_other_text() {
    assert!(parse_compact_database("{\"10\":1}", None).is_empty());
    assert!(parse_compact_database("not json", None).is_empty());
}

// volume info

fn volume(file_system: Option<&str>, network: bool, folder_compressed: bool) -> VolumeInfo {
    VolumeInfo {
        file_system: file_system.map(str::to_string),
        network,
        folder_compressed,
    }
}

#[test]
fn builds_and_parses_the_script() {
    let script = volume_info_script(Path::new("D:\\Games\\X"));
    assert!(script.contains("$dir = 'D:\\Games\\X'"));
    assert!(script.contains("FileAttributes]::Compressed"));
    assert_eq!(
        parse_volume_info(&json!({ "fileSystem": "NTFS", "network": false })),
        Some(volume(Some("NTFS"), false, false))
    );
    assert_eq!(
        parse_volume_info(&json!(
            r#"{"fileSystem":null,"network":true,"folderCompressed":true}"#
        )),
        Some(volume(None, true, true))
    );
    assert_eq!(parse_volume_info(&json!(42)), None);
}

// compressUnavailable

fn on_volume(info: Option<VolumeInfo>) -> UnavailableDeps {
    let volume_info: VolumeInfoFn = Arc::new(move |_| {
        let info = info.clone();
        async move { Ok(info) }.boxed()
    });
    UnavailableDeps::new(volume_info)
}

fn ntfs() -> UnavailableDeps {
    on_volume(Some(volume(Some("NTFS"), false, false)))
}

#[track_caller]
fn assert_reason(reason: Option<String>, part: &str) {
    let reason = reason.expect("a reason");
    assert!(reason.contains(part), "{reason:?} has no {part:?}");
}

/// The drive the test folder is on ("C:\").
fn drive_of(root: &Root) -> String {
    root.path().to_string_lossy()[..3].to_string()
}

#[tokio::test]
async fn allows_a_normal_ntfs_game_folder() {
    let root = Root::new();
    assert_eq!(compress_unavailable(root.path(), &ntfs()).await, None);
    assert_eq!(
        compress_unavailable(root.path(), &on_volume(None)).await,
        None
    );
}

#[cfg_attr(not(windows), ignore = "Windows paths")]
#[tokio::test]
async fn refuses_protected_missing_root_windows_and_one_drive_folders() {
    let root = Root::new();
    assert_reason(
        compress_unavailable(
            Path::new("C:\\Program Files\\WindowsApps\\Game_1.0"),
            &ntfs(),
        )
        .await,
        "protected",
    );
    assert_reason(
        compress_unavailable(&root.path().join("missing"), &ntfs()).await,
        "not found",
    );
    assert_reason(
        compress_unavailable(Path::new(&drive_of(&root)), &ntfs()).await,
        "whole drive",
    );
    let in_windows = UnavailableDeps {
        windows_dir: Some(root.path().join("..")),
        ..ntfs()
    };
    assert_reason(
        compress_unavailable(root.path(), &in_windows).await,
        "Windows",
    );
    let od = root.path().join("OneDrive").join("Games");
    std::fs::create_dir_all(&od).unwrap();
    assert_reason(compress_unavailable(&od, &ntfs()).await, "OneDrive");
}

#[tokio::test]
async fn refuses_network_and_non_ntfs_drives() {
    let root = Root::new();
    assert_reason(
        compress_unavailable(
            root.path(),
            &on_volume(Some(volume(Some("NTFS"), true, false))),
        )
        .await,
        "network",
    );
    assert_eq!(
        compress_unavailable(
            root.path(),
            &on_volume(Some(volume(Some("exFAT"), false, false)))
        )
        .await
        .as_deref(),
        Some("This drive is formatted as exFAT; Windows compression needs an NTFS drive.")
    );
}

#[tokio::test]
async fn refuses_a_folder_ntfs_lznt1_compressed_already() {
    let root = Root::new();
    assert_reason(
        compress_unavailable(
            root.path(),
            &on_volume(Some(volume(Some("NTFS"), false, true))),
        )
        .await,
        "already compressed by NTFS",
    );
}

/// Every path is an empty folder.
struct AnyFolder;

#[async_trait]
impl CompressIo for AnyFolder {
    async fn readdir(&self, _dir: &Path) -> io::Result<Vec<Dirent>> {
        Ok(Vec::new())
    }

    async fn stat(&self, _path: &Path) -> io::Result<CompressStat> {
        Ok(CompressStat {
            is_directory: true,
            ..Default::default()
        })
    }
}

#[cfg_attr(not(windows), ignore = "Windows paths")]
#[tokio::test]
async fn treats_a_long_path_prefix_as_the_local_folder_and_only_real_unc_paths_as_network() {
    let root = Root::new();
    let seen: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let volume_info: VolumeInfoFn = {
        let seen = seen.clone();
        Arc::new(move |d| {
            seen.lock().push(d.to_path_buf());
            async { Ok(Some(volume(Some("NTFS"), false, false))) }.boxed()
        })
    };
    let mut deps = UnavailableDeps::new(volume_info);
    let long = |path: &str| PathBuf::from(format!("\\\\?\\{path}"));
    assert_eq!(
        compress_unavailable(&long(&root.path().to_string_lossy()), &deps).await,
        None
    );
    assert_eq!(
        seen.lock()[0].to_string_lossy().to_lowercase(),
        root.path().to_string_lossy().to_lowercase()
    );
    assert_reason(
        compress_unavailable(&long(&drive_of(&root)), &deps).await,
        "whole drive",
    );
    deps.io = Some(Arc::new(AnyFolder));
    assert_reason(
        compress_unavailable(&long("UNC\\server\\share\\Games\\X"), &deps).await,
        "network",
    );
    assert_reason(
        compress_unavailable(Path::new("\\\\server\\share\\Games\\X"), &deps).await,
        "network",
    );
}
