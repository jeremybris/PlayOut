// Port of src/main/upgrades/scskiller.test.ts.
//
// As the original, the programs spawn_tool runs here are small Node scripts (`node -e ...`): Node must be on the PATH
// (or named by PLAYOUT_TEST_NODE), which the TypeScript suite had by running under it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::scskiller::{
    checksum_for, compile_message, compile_progress, compile_shaders, disable_recorder,
    ensure_scs_killer, ensure_scs_killer_with, latest_scs_killer, line_splitter,
    parse_compile_line, parse_game_rows, parse_game_status, scs_killer_data_dir, scs_killer_exe,
    spawn_tool, CompileLine, CompileShadersDeps, EnsureScsKillerDeps, GameRow, GameStatus,
    LatestScsKillerDeps, OnShaderProgress, RecorderSettingsIo, ScsKillerRelease, ShaderProgress,
    ShaderResult, ShaderTarget, SpawnTool, SpawnToolOptions, ToolProcess, ToolStream,
};
use crate::util::fs::{io_error_from_code, RenameFn};

const HASH: &str = "f6cf52b87d5967dbdbb15d90299a9abee70953ce74a04442d107f36d33bca9de";
const OTHER: &str = "9eb45c6a00000000000000000000000000000000000000000000000000000000";
const BASE: &str = "https://github.com/BlueHeisenberg/SCSKiller/releases/download/v1.4.8/";

fn temp() -> TempDir {
    tempfile::Builder::new()
        .prefix("playout-scsk-")
        .tempdir()
        .expect("temp dir")
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).expect("readable file")
}

fn write(path: impl AsRef<Path>, text: &str) {
    std::fs::write(path, text).expect("writable file");
}

fn mkdir(path: impl AsRef<Path>) {
    std::fs::create_dir_all(path).expect("folder made");
}

/// `(await fs.readdir(dir)).sort()`.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("readable folder")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

fn api_release() -> Value {
    json!({
        "tag_name": "v1.4.8",
        "body": format!("SHA-256:\n```\n{HASH}  SCSKiller-1.4.8-Portable.zip\n```"),
        "assets": [
            {
                "name": "SCSKiller.zip",
                "browser_download_url": format!("{BASE}SCSKiller.zip"),
                "size": 1
            },
            {
                "name": "SCSKiller-1.4.8-Portable.zip",
                "browser_download_url": format!("{BASE}SCSKiller-1.4.8-Portable.zip"),
                "size": 117544651,
                "digest": format!("sha256:{HASH}")
            },
            {
                "name": "SHA256SUMS-unsigned.txt",
                "browser_download_url": format!("{BASE}SHA256SUMS-unsigned.txt")
            }
        ]
    })
}

async fn latest(answer: Value) -> Option<ScsKillerRelease> {
    latest_scs_killer(LatestScsKillerDeps {
        fetch_json: Arc::new(move |_url: &str| {
            let answer = answer.clone();
            async move { Ok(answer) }.boxed()
        }),
    })
    .await
    .expect("no error")
}

// --- checksumFor ---

#[test]
fn finds_a_file_by_name_or_path_end_case_insensitively() {
    let text = format!("{OTHER}  SCSKiller.zip\r\n{HASH} *SCSKiller/cli/scskiller.exe\n");
    assert_eq!(checksum_for(&text, "scskiller.zip").as_deref(), Some(OTHER));
    assert_eq!(checksum_for(&text, "scskiller.exe").as_deref(), Some(HASH));
    assert_eq!(checksum_for(&text, "SCSKiller-1.4.8-Portable.zip"), None);
}

// --- latestScsKiller ---

#[tokio::test]
async fn picks_the_portable_zip_with_its_github_digest() {
    assert_eq!(
        latest(api_release()).await,
        Some(ScsKillerRelease {
            version: "1.4.8".to_string(),
            zip_url: format!("{BASE}SCSKiller-1.4.8-Portable.zip"),
            sums_url: Some(format!("{BASE}SHA256SUMS-unsigned.txt")),
            file_name: "SCSKiller-1.4.8-Portable.zip".to_string(),
            size: Some(117544651),
            sha256: Some(HASH.to_string()),
        })
    );
}

#[tokio::test]
async fn falls_back_to_the_release_notes_checksum_when_there_is_no_digest() {
    let mut release = api_release();
    release["assets"][1]
        .as_object_mut()
        .expect("asset")
        .remove("digest");
    assert_eq!(
        latest(release).await.and_then(|r| r.sha256).as_deref(),
        Some(HASH)
    );
}

#[tokio::test]
async fn returns_null_without_a_portable_zip_or_for_a_download_outside_the_project() {
    let mut release = api_release();
    release["assets"] = json!([]);
    assert_eq!(latest(release).await, None);
    let mut release = api_release();
    release["assets"][1]["browser_download_url"] =
        json!("https://example.com/SCSKiller-1.4.8-Portable.zip");
    assert_eq!(latest(release).await, None);
    assert_eq!(latest(Value::Null).await, None);
}

// --- ensureScsKiller ---

fn release() -> ScsKillerRelease {
    ScsKillerRelease {
        version: "1.4.8".to_string(),
        zip_url: format!("{BASE}SCSKiller-1.4.8-Portable.zip"),
        sums_url: Some(format!("{BASE}SHA256SUMS-unsigned.txt")),
        file_name: "SCSKiller-1.4.8-Portable.zip".to_string(),
        size: Some(10),
        sha256: Some(HASH.to_string()),
    }
}

fn release_1_4_7() -> ScsKillerRelease {
    ScsKillerRelease {
        version: "1.4.7".to_string(),
        ..release()
    }
}

fn release_without_checksum() -> ScsKillerRelease {
    ScsKillerRelease {
        sha256: None,
        ..release()
    }
}

#[derive(Default)]
struct FakeOptions {
    sums: Option<String>,
    actual: Option<String>,
    /// False: the zip does not hold the portable layout.
    layout: Option<bool>,
}

struct Fakes {
    /// The checksum each download was asked to have.
    downloaded: Arc<Mutex<Vec<Option<String>>>>,
    deps: EnsureScsKillerDeps,
}

impl Fakes {
    fn downloads(&self) -> usize {
        self.downloaded.lock().len()
    }
}

fn fakes(options: FakeOptions) -> Fakes {
    let downloaded: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let sums = options
        .sums
        .unwrap_or_else(|| format!("{OTHER}  SCSKiller.zip\n"));
    let actual = options.actual.unwrap_or_else(|| HASH.to_string());
    let layout = options.layout != Some(false);
    let record = downloaded.clone();
    Fakes {
        downloaded,
        deps: EnsureScsKillerDeps {
            fetch_text: Arc::new(move |_url| {
                let sums = sums.clone();
                async move { Ok(sums) }.boxed()
            }),
            download: Arc::new(move |d, into| {
                record.lock().push(d.sha256.clone());
                let into = into.to_path_buf();
                async move {
                    mkdir(&into);
                    let file = into.join(&d.file_name);
                    write(&file, "zip");
                    Ok(file)
                }
                .boxed()
            }),
            sha256: Arc::new(move |_file| {
                let actual = actual.clone();
                async move { Ok(actual) }.boxed()
            }),
            extract_zip: Arc::new(move |_zip, dest| {
                let dest = dest.to_path_buf();
                async move {
                    if !layout {
                        mkdir(dest.join("SCSKiller").join("cli"));
                        return Ok(());
                    }
                    mkdir(dest.join("current").join("cli"));
                    mkdir(dest.join("current").join("native"));
                    write(
                        dest.join("current").join("cli").join("scskiller.exe"),
                        "exe",
                    );
                    write(dest.join(".portable"), "");
                    Ok(())
                }
                .boxed()
            }),
        },
    }
}

fn error_of<T: std::fmt::Debug>(result: anyhow::Result<T>) -> String {
    result.expect_err("an error").to_string()
}

#[tokio::test]
async fn downloads_checks_and_unpacks_the_portable_build_as_released() {
    let temp = temp();
    let dir = temp.path();
    let f = fakes(FakeOptions::default());
    let exe = ensure_scs_killer(&release(), dir, f.deps.clone())
        .await
        .expect("installed");
    assert_eq!(exe, scs_killer_exe(dir.join("SCSKiller")));
    assert_eq!(read(&exe), "exe");
    assert!(dir
        .join("SCSKiller")
        .join("current")
        .join("native")
        .exists());
    assert!(dir.join("SCSKiller").join(".portable").exists());
    assert_eq!(f.downloaded.lock()[0].as_deref(), Some(HASH));
    // The download staging folder is cleaned up.
    assert_eq!(names(dir), ["SCSKiller"]);
    // A second call with the same version does nothing.
    ensure_scs_killer(&release(), dir, f.deps.clone())
        .await
        .expect("installed");
    assert_eq!(f.downloads(), 1);
}

#[tokio::test]
async fn runs_two_calls_at_once_one_after_the_other_so_they_never_share_the_staging_folders() {
    let temp = temp();
    let dir = temp.path();
    let f = fakes(FakeOptions::default());
    let active = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let mut deps = f.deps.clone();
    deps.download = {
        let (active, most, download) = (active.clone(), most.clone(), f.deps.download.clone());
        Arc::new(move |d, into| {
            let (active, most, download) = (active.clone(), most.clone(), download.clone());
            let into = into.to_path_buf();
            async move {
                most.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                // Long enough for a second call to reach its download if nothing kept them apart.
                tokio::time::sleep(Duration::from_millis(30)).await;
                let result = download(d, &into).await;
                active.fetch_sub(1, Ordering::SeqCst);
                result
            }
            .boxed()
        })
    };
    let release = release();
    let (a, b) = tokio::join!(
        ensure_scs_killer(&release, dir, deps.clone()),
        ensure_scs_killer(&release, dir, deps.clone())
    );
    assert_eq!(a.expect("installed"), b.expect("installed"));
    assert_eq!(most.load(Ordering::SeqCst), 1);
    // The second call found the version the first one put in.
    assert_eq!(f.downloads(), 1);
    assert_eq!(names(dir), ["SCSKiller"]);
}

#[tokio::test]
async fn uses_sha256sums_unsigned_txt_when_it_lists_the_zip() {
    let temp = temp();
    let f = fakes(FakeOptions {
        sums: Some(format!("{HASH}  SCSKiller-1.4.8-Portable.zip\n")),
        ..Default::default()
    });
    ensure_scs_killer(&release_without_checksum(), temp.path(), f.deps.clone())
        .await
        .expect("installed");
    assert_eq!(f.downloaded.lock()[0].as_deref(), Some(HASH));
}

#[tokio::test]
async fn refuses_when_the_published_checksums_disagree_or_are_missing() {
    let temp = temp();
    let dir = temp.path();
    let disagreeing = fakes(FakeOptions {
        sums: Some(format!("{OTHER}  SCSKiller-1.4.8-Portable.zip")),
        ..Default::default()
    });
    let err = error_of(ensure_scs_killer(&release(), dir, disagreeing.deps).await);
    assert!(err.contains("disagree"), "{err}");
    let missing = fakes(FakeOptions::default());
    let err = error_of(ensure_scs_killer(&release_without_checksum(), dir, missing.deps).await);
    assert!(err.contains("no checksum"), "{err}");
}

#[tokio::test]
async fn refuses_a_zip_whose_hash_does_not_match_and_leaves_nothing_behind() {
    let temp = temp();
    let f = fakes(FakeOptions {
        actual: Some(OTHER.to_string()),
        ..Default::default()
    });
    let err = error_of(ensure_scs_killer(&release(), temp.path(), f.deps).await);
    assert!(err.contains("checksum"), "{err}");
    assert!(names(temp.path()).is_empty());
}

#[tokio::test]
async fn refuses_a_zip_that_is_not_the_portable_layout() {
    let temp = temp();
    let f = fakes(FakeOptions {
        layout: Some(false),
        ..Default::default()
    });
    let err = error_of(ensure_scs_killer(&release(), temp.path(), f.deps).await);
    assert!(err.contains("portable build"), "{err}");
}

#[tokio::test]
async fn keeps_scskillers_data_folder_across_an_update() {
    let temp = temp();
    let dir = temp.path();
    let f = fakes(FakeOptions::default());
    ensure_scs_killer(&release_1_4_7(), dir, f.deps.clone())
        .await
        .expect("installed");
    let settings = dir.join("SCSKiller").join("data").join("settings.json");
    mkdir(dir.join("SCSKiller").join("data"));
    write(&settings, r#"{"RecordAllGames":false}"#);
    ensure_scs_killer(&release(), dir, f.deps.clone())
        .await
        .expect("updated");
    assert_eq!(read(&settings), r#"{"RecordAllGames":false}"#);
    assert_eq!(f.downloads(), 2);
}

/// Installs 1.4.7 with a data folder, then fails the rename of `locked` (inside the tools folder) during the 1.4.8
/// update.
async fn failed_update(locked: &[&str]) {
    let temp = temp();
    let dir = temp.path();
    let f = fakes(FakeOptions::default());
    ensure_scs_killer(&release_1_4_7(), dir, f.deps.clone())
        .await
        .expect("installed");
    let root = dir.join("SCSKiller");
    let game = root.join("data").join("games").join("steam_10");
    mkdir(&game);
    write(root.join("data").join("settings.json"), "mine");
    write(game.join("warm.json"), "keys");

    let locked: PathBuf = locked
        .iter()
        .fold(dir.to_path_buf(), |path, part| path.join(part));
    let rename: RenameFn = Arc::new(move |from: &Path, to: &Path| {
        if from == locked {
            return async { Err(io_error_from_code("EBUSY")) }.boxed();
        }
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        async move { tokio::fs::rename(from, to).await }.boxed()
    });
    let err = error_of(ensure_scs_killer_with(&release(), dir, f.deps.clone(), rename).await);
    assert!(err.contains("in use"), "{err}");

    // The old install is back with all of SCSKiller's data, nothing is left half done.
    assert_eq!(read(root.join("data").join("settings.json")), "mine");
    assert_eq!(read(game.join("warm.json")), "keys");
    assert_eq!(read(root.join(".playout-version")), "1.4.7");
    assert_eq!(read(scs_killer_exe(&root)), "exe");
    assert_eq!(names(dir), ["SCSKiller"]);
}

#[tokio::test]
async fn keeps_the_old_install_and_its_data_when_the_install_folder_is_locked() {
    failed_update(&["SCSKiller"]).await;
}

#[tokio::test]
async fn puts_the_old_install_back_when_the_new_build_cannot_be_moved_in() {
    failed_update(&["SCSKiller.new"]).await;
}

#[tokio::test]
async fn puts_the_old_install_back_when_the_data_folder_cannot_be_moved_over() {
    failed_update(&["SCSKiller.old", "data"]).await;
}

#[tokio::test]
async fn finishes_a_swap_an_earlier_run_left_half_done() {
    let temp = temp();
    let dir = temp.path();
    let old = dir.join("SCSKiller.old");
    mkdir(old.join("current").join("cli"));
    mkdir(old.join("data"));
    write(old.join("current").join("cli").join("scskiller.exe"), "exe");
    write(old.join("data").join("settings.json"), "mine");
    write(old.join(".playout-version"), "1.4.8");
    let f = fakes(FakeOptions::default());
    let exe = ensure_scs_killer(&release(), dir, f.deps.clone())
        .await
        .expect("installed");
    assert_eq!(f.downloads(), 0);
    assert_eq!(read(exe), "exe");
    assert_eq!(
        read(dir.join("SCSKiller").join("data").join("settings.json")),
        "mine"
    );
    assert_eq!(names(dir), ["SCSKiller"]);
}

#[tokio::test]
async fn moves_data_left_in_the_old_folder_into_the_new_install() {
    let temp = temp();
    let dir = temp.path();
    let f = fakes(FakeOptions::default());
    ensure_scs_killer(&release(), dir, f.deps.clone())
        .await
        .expect("installed");
    let old = dir.join("SCSKiller.old");
    mkdir(old.join("data"));
    write(old.join("data").join("settings.json"), "mine");
    ensure_scs_killer(&release(), dir, f.deps.clone())
        .await
        .expect("installed");
    assert_eq!(
        read(dir.join("SCSKiller").join("data").join("settings.json")),
        "mine"
    );
    assert_eq!(names(dir), ["SCSKiller"]);
}

#[tokio::test]
async fn installs_on_the_github_checksum_when_sha256sums_unsigned_txt_cannot_be_fetched() {
    let temp = temp();
    let dir = temp.path();
    let mut f = fakes(FakeOptions::default());
    f.deps.fetch_text = Arc::new(|_url| async { Err(anyhow!("HTTP 404")) }.boxed());
    ensure_scs_killer(&release(), dir, f.deps.clone())
        .await
        .expect("installed");
    assert_eq!(f.downloaded.lock()[0].as_deref(), Some(HASH));
    let err = error_of(
        ensure_scs_killer(&release_without_checksum(), dir.join("x"), f.deps.clone()).await,
    );
    assert!(err.contains("404"), "{err}");
}

// --- disableRecorder ---

/// Settings kept in memory: `read` is the file's text, writes are recorded (or fail).
struct FakeIo {
    text: Option<&'static str>,
    writes: Mutex<Vec<String>>,
    write_error: Option<&'static str>,
}

impl FakeIo {
    fn new(text: Option<&'static str>, write_error: Option<&'static str>) -> Arc<Self> {
        Arc::new(FakeIo {
            text,
            writes: Mutex::default(),
            write_error,
        })
    }
}

#[async_trait]
impl RecorderSettingsIo for FakeIo {
    async fn read_file(&self, _path: &Path) -> anyhow::Result<Option<String>> {
        Ok(self.text.map(str::to_string))
    }

    async fn write_file(&self, _path: &Path, text: &str) -> anyhow::Result<()> {
        if let Some(message) = self.write_error {
            return Err(anyhow!(message));
        }
        self.writes.lock().push(text.to_string());
        Ok(())
    }
}

#[tokio::test]
async fn patches_only_the_recorder_and_welcome_switches() {
    let temp = temp();
    let file = temp.path().join("settings.json");
    write(
        &file,
        "\u{FEFF}{\"RecordAllGames\": true, \"Threads\": 8, \"Priority\": \"Normal\"}",
    );
    disable_recorder(Some(temp.path()), None)
        .await
        .expect("patched");
    assert_eq!(
        serde_json::from_str::<Value>(&read(&file)).expect("json"),
        json!({
            "RecordAllGames": false,
            "Threads": 8,
            "Priority": "Normal",
            "WelcomeSeen": true
        })
    );
}

#[tokio::test]
async fn leaves_a_missing_or_unreadable_file_alone() {
    let temp = temp();
    disable_recorder(Some(temp.path()), None)
        .await
        .expect("nothing to do");
    assert!(names(temp.path()).is_empty());
    let file = temp.path().join("settings.json");
    write(&file, "{broken");
    disable_recorder(Some(temp.path()), None)
        .await
        .expect("nothing to do");
    assert_eq!(read(&file), "{broken");
}

#[tokio::test]
async fn does_not_rewrite_settings_that_are_already_right() {
    let io = FakeIo::new(Some(r#"{"RecordAllGames":false,"WelcomeSeen":true}"#), None);
    disable_recorder(Some(Path::new("x")), Some(&*io))
        .await
        .expect("nothing to do");
    assert!(io.writes.lock().is_empty());
}

// --- compile output ---

fn line(text: &str) -> CompileLine {
    parse_compile_line(text).expect("a progress line")
}

#[test]
fn parses_progress_lines() {
    assert_eq!(
        parse_compile_line("21:05:30 steam:2909400 Warming 15234/80211 (3 failed) 812/s"),
        Some(CompileLine {
            game_id: "steam:2909400".to_string(),
            stage: "Warming".to_string(),
            done: Some(15234),
            total: Some(80211),
            percent: None,
            failed: Some(3),
            note: None,
        })
    );
    let planning = line("21:04:11 steam:1 Planning 42.0% 420/1000 pipelines");
    assert_eq!(planning.percent, Some(42.0));
    let progress = compile_progress(&planning).expect("progress");
    assert!((progress - (0.05 + 0.1 * 0.42)).abs() < 0.005, "{progress}");
    let merging = line(
        "21:04:11 steam:1 Merging: Handing the compile to the game's cache, 50%, 1/2 MB, 0:10 left",
    );
    assert_eq!(merging.percent, Some(50.0));
    assert_eq!(
        compile_message(&merging),
        "Handing the shaders to the game's cache (50%)"
    );
    assert_eq!(
        parse_compile_line("waiting until the PC has been idle for 2 min"),
        None
    );
    assert_eq!(parse_compile_line("21:04:11 steam:1 Bogus 1/2"), None);
}

#[test]
fn writes_plain_messages() {
    let warm = line("21:05:30 steam:1 Warming 15234/80211 (3 failed) 812/s");
    assert_eq!(
        compile_message(&warm),
        "Compiling shaders: 15,234 of 80,211, 3 failed"
    );
    let done = line("21:12:02 steam:1 Done 80211/80211 (0 failed) 0/s - counts");
    assert_eq!(compile_message(&done), "Precompiled 80,211 shaders");
    assert_eq!(compile_progress(&done), Some(1.0));
    let paused = line("21:12:02 steam:1 Paused - paused while Foo is running");
    assert_eq!(compile_message(&paused), "Paused while Foo is running");
    assert_eq!(compile_progress(&paused), None);
    let failed = line("21:12:02 steam:1 Failed - out of memory");
    assert_eq!(compile_message(&failed), "Failed: out of memory");
}

#[test]
fn parses_status_blocks_and_rows() {
    assert_eq!(
        parse_game_status(&[
            "Game (manual:abc, manual)",
            "  install    D:\\Games\\Game",
            "  status     Ready: can compile from the files",
        ]),
        GameStatus {
            install: Some("D:\\Games\\Game".to_string()),
            status: Some("Ready".to_string()),
            reason: Some("can compile from the files".to_string()),
        }
    );
    assert_eq!(
        parse_game_rows(&[
            "GPU: NVIDIA GeForce RTX 4070, driver 561.56 (nv-2)",
            "Ready               steam:2909400            FINAL FANTASY VII REBIRTH  [known stutter: high]  - fine",
        ]),
        [GameRow {
            status: "Ready".to_string(),
            id: "steam:2909400".to_string(),
            name: "FINAL FANTASY VII REBIRTH".to_string(),
        }]
    );
}

// --- compileShaders ---

/// What the fake SCSKiller does for one command.
#[derive(Clone, Default)]
struct Answer {
    /// The exit code (0 when left out).
    code: Option<i32>,
    stdout: Vec<String>,
    stderr: Vec<String>,
    hang: bool,
}

fn owned(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| line.to_string()).collect()
}

fn out(stdout: &[&str]) -> Answer {
    Answer {
        stdout: owned(stdout),
        ..Default::default()
    }
}

fn fails(stdout: &[&str], stderr: &[&str]) -> Answer {
    Answer {
        code: Some(1),
        stdout: owned(stdout),
        stderr: owned(stderr),
        hang: false,
    }
}

type OnRun = Arc<dyn Fn(Vec<String>) -> BoxFuture<'static, ()> + Send + Sync>;

struct FakeTool {
    spawn: SpawnTool,
    calls: Arc<Mutex<Vec<Vec<String>>>>,
    killed: Arc<Mutex<Vec<Vec<String>>>>,
}

impl FakeTool {
    /// The commands run, each as one text.
    fn commands(&self) -> Vec<String> {
        self.calls
            .lock()
            .iter()
            .map(|args| args.join(" "))
            .collect()
    }
}

/// A fake SCSKiller: answers each command from a table; compile streams its lines.
fn fake_tool(answers: &[(&str, Answer)], on_run: Option<OnRun>) -> FakeTool {
    let answers: HashMap<String, Answer> = answers
        .iter()
        .map(|(command, answer)| (command.to_string(), answer.clone()))
        .collect();
    let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let killed: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let spawn: SpawnTool = {
        let (calls, killed) = (calls.clone(), killed.clone());
        Arc::new(move |_file, args, options: SpawnToolOptions| {
            let args = args.to_vec();
            calls.lock().push(args.clone());
            let answer = answers
                .get(&args.join(" "))
                .or_else(|| answers.get(&args[0]))
                .cloned()
                .unwrap_or_default();
            let (release, released) = oneshot::channel::<Option<i32>>();
            let release = Arc::new(Mutex::new(Some(release)));
            let end = {
                let release = release.clone();
                move |code: Option<i32>| {
                    if let Some(release) = release.lock().take() {
                        let _ = release.send(code);
                    }
                }
            };
            let (on_run, finish, run_args) = (on_run.clone(), end.clone(), args.clone());
            tokio::spawn(async move {
                if let Some(on_run) = on_run {
                    on_run(run_args).await;
                }
                for line in &answer.stdout {
                    (options.on_line)(line, ToolStream::Stdout);
                }
                for line in &answer.stderr {
                    (options.on_line)(line, ToolStream::Stderr);
                }
                if !answer.hang {
                    finish(Some(answer.code.unwrap_or(0)));
                }
            });
            let killed = killed.clone();
            ToolProcess::new(
                async move { released.await.unwrap_or(None) }.boxed(),
                move || {
                    killed.lock().push(args.clone());
                    end(None);
                },
            )
        })
    };
    FakeTool {
        spawn,
        calls,
        killed,
    }
}

const GPU: &str = "GPU: NVIDIA GeForce RTX 4070, driver 561.56 (nv-2)";

fn ready() -> Answer {
    out(&["Game (steam:10, steam)", "  status     Ready: fine"])
}

fn steam_target() -> ShaderTarget {
    ShaderTarget {
        steam_app_id: Some("10".to_string()),
        install_dir: PathBuf::from("D:\\G"),
        title: "Game".to_string(),
        exe_path: None,
    }
}

fn target(install_dir: &str, title: &str, exe_path: Option<&str>) -> ShaderTarget {
    ShaderTarget {
        steam_app_id: None,
        install_dir: PathBuf::from(install_dir),
        title: title.to_string(),
        exe_path: exe_path.map(PathBuf::from),
    }
}

fn no_progress() -> OnShaderProgress {
    Arc::new(|_| {})
}

fn deps(spawn: &SpawnTool) -> CompileShadersDeps {
    CompileShadersDeps {
        spawn: spawn.clone(),
        settings_io: None,
        kill_wait_ms: None,
    }
}

/// compile_shaders in a fresh tools folder, with no progress wanted and nothing cancelling it.
async fn compile(tool: &FakeTool, target: &ShaderTarget) -> ShaderResult {
    let temp = temp();
    let exe = scs_killer_exe(temp.path().join("SCSKiller"));
    compile_shaders(
        &exe,
        target,
        no_progress(),
        &CancellationToken::new(),
        deps(&tool.spawn),
    )
    .await
}

fn result(ok: bool, unsupported: Option<bool>, message: &str) -> ShaderResult {
    ShaderResult {
        ok,
        message: message.to_string(),
        unsupported,
    }
}

#[tokio::test]
async fn compiles_a_steam_game_by_appid_with_the_recorder_off_first() {
    let temp = temp();
    let exe = scs_killer_exe(temp.path().join("SCSKiller"));
    let data = scs_killer_data_dir(&exe);
    let recorder_at_compile: Arc<Mutex<Option<Value>>> = Arc::default();
    let on_run: OnRun = {
        let recorder_at_compile = recorder_at_compile.clone();
        Arc::new(move |args| {
            let (data, recorder_at_compile) = (data.clone(), recorder_at_compile.clone());
            async move {
                let settings = data.join("settings.json");
                if args[0] == "scan" {
                    mkdir(&data);
                    write(&settings, r#"{"RecordAllGames":true}"#);
                }
                if args[0] == "compile" {
                    let settings: Value = serde_json::from_str(&read(&settings)).expect("json");
                    *recorder_at_compile.lock() = Some(settings["RecordAllGames"].clone());
                }
            }
            .boxed()
        })
    };
    let tool = fake_tool(
        &[
            ("scan", out(&[GPU])),
            ("status steam:10", ready()),
            (
                "compile steam:10",
                out(&[
                    "21:04:11 steam:10 Planning 50.0% 5/10 step",
                    "21:05:30 steam:10 Warming 50/100 (1 failed) 812/s",
                    "21:05:31 steam:10 Paused - paused while Other is running",
                    "21:12:02 steam:10 Done 100/100 (1 failed) 0/s",
                ]),
            ),
        ],
        Some(on_run),
    );
    let progress: Arc<Mutex<Vec<ShaderProgress>>> = Arc::default();
    let r = compile_shaders(
        &exe,
        &steam_target(),
        {
            let progress = progress.clone();
            Arc::new(move |p| progress.lock().push(p))
        },
        &CancellationToken::new(),
        deps(&tool.spawn),
    )
    .await;
    assert_eq!(r, result(true, None, "Precompiled 100 shaders (1 failed)"));
    assert_eq!(*recorder_at_compile.lock(), Some(Value::Bool(false)));
    assert_eq!(
        tool.commands(),
        ["scan", "status steam:10", "compile steam:10"]
    );
    let progress = progress.lock();
    let values: Vec<f64> = progress.iter().filter_map(|p| p.progress).collect();
    assert!(
        values.windows(2).all(|pair| pair[0] <= pair[1]),
        "{values:?}"
    );
    assert_eq!(values.last(), Some(&1.0));
    assert!(progress
        .iter()
        .any(|p| p.message == "Paused while Other is running"));
}

#[tokio::test]
async fn reports_an_unsupported_graphics_card() {
    let tool = fake_tool(
        &[("scan", out(&["GPU: Intel Arc, driver 1 (unsupported)"]))],
        None,
    );
    let r = compile(&tool, &steam_target()).await;
    assert_eq!(r.unsupported, Some(true));
    assert_eq!(tool.calls.lock().len(), 1);
}

#[tokio::test]
async fn maps_unsupported_statuses_and_unknown_games() {
    async fn run(answers: &[(&str, Answer)]) -> ShaderResult {
        let mut all = vec![("scan", out(&[GPU]))];
        all.extend_from_slice(answers);
        compile(&fake_tool(&all, None), &steam_target()).await
    }
    let status = |answer: Answer| [("status steam:10", answer)];
    assert_eq!(
        run(&status(out(&[
            "  status     Unsupported: encrypted game files"
        ])))
        .await,
        result(false, Some(true), "encrypted game files")
    );
    assert_eq!(
        run(&status(fails(&[], &["error: no game matches 'steam:10'"]))).await,
        result(false, Some(true), "no game matches 'steam:10'")
    );
    assert_eq!(
        run(&status(out(&[
            "  status     NeedsSteamStart: start it once"
        ])))
        .await,
        result(false, None, "start it once")
    );
    assert!(run(&status(out(&["  status     Warmed: done"]))).await.ok);
    assert_eq!(
        run(&[
            ("status steam:10", ready()),
            (
                "compile steam:10",
                fails(&[], &["error: Game: 32-bit games aren't supported yet"])
            ),
        ])
        .await,
        result(false, Some(true), "Game: 32-bit games aren't supported yet")
    );
    assert_eq!(
        run(&[
            ("status steam:10", ready()),
            (
                "compile steam:10",
                fails(&["21:00:00 steam:10 Failed - disk full"], &[])
            ),
        ])
        .await,
        result(false, None, "Failed: disk full")
    );
}

#[tokio::test]
async fn adds_a_non_steam_game_by_its_exe() {
    let tool = fake_tool(
        &[
            ("scan", out(&[GPU])),
            (
                "add",
                out(&["added: manual:0123456789abcdef  Game  D:\\G\\game.exe"]),
            ),
            ("status manual:0123456789abcdef", ready()),
            (
                "compile manual:0123456789abcdef",
                out(&["nothing to compile"]),
            ),
        ],
        None,
    );
    let r = compile(&tool, &target("D:\\G", "Game", Some("D:\\G\\game.exe"))).await;
    assert_eq!(tool.calls.lock()[1], ["add", "D:\\G\\game.exe", "D:\\G"]);
    assert_eq!(r, result(true, None, "Nothing left to compile"));
}

#[tokio::test]
async fn finds_another_store_game_by_name_and_install_folder() {
    let tool = fake_tool(
        &[
            (
                "scan",
                out(&[
                    GPU,
                    "Ready               epic:Other               The Game™  - fine",
                    "Ready               epic:Mine                The Game  [cache 1.2 GB]  - fine",
                ]),
            ),
            ("status epic:Other", out(&["  install    E:\\Elsewhere"])),
            (
                "status epic:Mine",
                out(&[
                    "  install    D:\\Games\\The Game\\",
                    "  status     Ready: ok",
                ]),
            ),
            ("compile epic:Mine", out(&[])),
        ],
        None,
    );
    let r = compile(&tool, &target("D:\\Games\\The Game", "The Game", None)).await;
    assert!(r.ok);
    assert_eq!(
        tool.commands().last().map(String::as_str),
        Some("compile epic:Mine")
    );
}

#[tokio::test]
async fn keeps_a_store_game_a_store_lists_instead_of_adding_it_by_its_exe() {
    let tool = fake_tool(
        &[
            (
                "scan",
                out(&[
                    GPU,
                    "Ready               epic:X                   The Game  - fine",
                ]),
            ),
            (
                "status epic:X",
                out(&["  install    D:\\G", "  status     Ready: ok"]),
            ),
            ("compile epic:X", out(&[])),
        ],
        None,
    );
    let r = compile(&tool, &target("D:\\G", "The Game", Some("D:\\G\\game.exe"))).await;
    assert!(r.ok);
    assert!(!tool.calls.lock().iter().any(|args| args[0] == "add"));
    assert_eq!(
        tool.commands().last().map(String::as_str),
        Some("compile epic:X")
    );
}

#[tokio::test]
async fn does_not_call_a_game_unsupported_from_a_plain_log_line() {
    let tool = fake_tool(
        &[
            ("scan", out(&[GPU])),
            ("status steam:10", ready()),
            (
                "compile steam:10",
                fails(&[], &["  skipping unsupported pipeline 12"]),
            ),
        ],
        None,
    );
    assert_eq!(
        compile(&tool, &steam_target()).await,
        result(
            false,
            None,
            "The compile failed: skipping unsupported pipeline 12"
        )
    );
}

#[tokio::test]
async fn writes_the_recorder_switch_through_the_settings_deps_and_explains_a_failed_write() {
    let temp = temp();
    let exe = scs_killer_exe(temp.path().join("SCSKiller"));
    let signal = CancellationToken::new();
    let io = FakeIo::new(Some(r#"{"RecordAllGames":true}"#), None);
    let tool = fake_tool(&[("scan", out(&[GPU])), ("status steam:10", ready())], None);
    let r = compile_shaders(
        &exe,
        &steam_target(),
        no_progress(),
        &signal,
        CompileShadersDeps {
            settings_io: Some(io.clone()),
            ..deps(&tool.spawn)
        },
    )
    .await;
    assert!(r.ok);
    let written: Value = serde_json::from_str(&io.writes.lock()[0]).expect("json");
    assert_eq!(written["RecordAllGames"], Value::Bool(false));
    assert!(!scs_killer_data_dir(&exe).exists());

    let locked = FakeIo::new(
        Some(r#"{"RecordAllGames":true}"#),
        Some("EBUSY: resource busy or locked"),
    );
    let tool = fake_tool(&[("scan", out(&[GPU]))], None);
    let r = compile_shaders(
        &exe,
        &steam_target(),
        no_progress(),
        &signal,
        CompileShadersDeps {
            settings_io: Some(locked),
            ..deps(&tool.spawn)
        },
    )
    .await;
    assert!(!r.ok);
    let after = r.message.split_once("recorder off").map(|(_, after)| after);
    assert!(
        after.is_some_and(|after| after.contains("close SCSKiller")),
        "{}",
        r.message
    );
    assert_eq!(tool.commands(), ["scan"]);
}

#[tokio::test]
async fn returns_cancelled_even_when_the_killed_tree_never_ends() {
    let temp = temp();
    let exe = scs_killer_exe(temp.path().join("SCSKiller"));
    let signal = CancellationToken::new();
    let killed: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let spawn: SpawnTool = {
        let (signal, killed) = (signal.clone(), killed.clone());
        Arc::new(move |_file, args, options: SpawnToolOptions| {
            let args = args.to_vec();
            if args[0] == "scan" {
                (options.on_line)(GPU, ToolStream::Stdout);
            }
            if args[0] == "status" {
                for line in &ready().stdout {
                    (options.on_line)(line, ToolStream::Stdout);
                }
            }
            let exited = if args[0] == "compile" {
                let signal = signal.clone();
                tokio::spawn(async move { signal.cancel() });
                futures::future::pending().boxed()
            } else {
                futures::future::ready(Some(0)).boxed()
            };
            let killed = killed.clone();
            ToolProcess::new(exited, move || killed.lock().push(args.clone()))
        })
    };
    let r = compile_shaders(
        &exe,
        &steam_target(),
        no_progress(),
        &signal,
        CompileShadersDeps {
            spawn,
            kill_wait_ms: Some(10),
            settings_io: Some(FakeIo::new(None, None)),
        },
    )
    .await;
    assert_eq!(r, result(false, None, "Cancelled"));
    assert_eq!(*killed.lock(), [["compile", "steam:10"]]);
}

#[tokio::test]
async fn says_so_when_scskiller_doesnt_list_the_game() {
    let tool = fake_tool(&[("scan", out(&[GPU]))], None);
    assert_eq!(
        compile(&tool, &target("D:\\G", "Missing", None)).await,
        result(false, Some(true), "SCSKiller doesn't list this game")
    );
}

#[tokio::test]
async fn kills_the_process_tree_when_aborted() {
    let temp = temp();
    let exe = scs_killer_exe(temp.path().join("SCSKiller"));
    let signal = CancellationToken::new();
    let tool = fake_tool(
        &[
            ("scan", out(&[GPU])),
            ("status steam:10", ready()),
            (
                "compile steam:10",
                Answer {
                    hang: true,
                    ..out(&["21:05:30 steam:10 Warming 1/100 (0 failed) 1/s"])
                },
            ),
        ],
        None,
    );
    let on_progress: OnShaderProgress = {
        let signal = signal.clone();
        Arc::new(move |p| {
            if p.message.starts_with("Compiling") {
                signal.cancel();
            }
        })
    };
    let r = compile_shaders(
        &exe,
        &steam_target(),
        on_progress,
        &signal,
        deps(&tool.spawn),
    )
    .await;
    assert_eq!(r, result(false, None, "Cancelled"));
    assert_eq!(*tool.killed.lock(), [["compile", "steam:10"]]);
}

#[tokio::test]
async fn does_nothing_when_already_aborted() {
    let temp = temp();
    let exe = scs_killer_exe(temp.path().join("SCSKiller"));
    let signal = CancellationToken::new();
    signal.cancel();
    let tool = fake_tool(&[], None);
    let r = compile_shaders(
        &exe,
        &steam_target(),
        no_progress(),
        &signal,
        deps(&tool.spawn),
    )
    .await;
    assert_eq!(r, result(false, None, "Cancelled"));
    assert!(tool.calls.lock().is_empty());
}

// --- lineSplitter ---

#[test]
fn splits_crlf_lf_and_cr_across_chunks_and_decodes_utf_8() {
    let mut lines: Vec<String> = Vec::new();
    let mut s = line_splitter(|line: &str| lines.push(line.to_string()));
    for byte in "a\r\nb\rcé\nlast".as_bytes() {
        s.push(&[*byte]);
    }
    s.end();
    drop(s);
    assert_eq!(lines, ["a", "b", "cé", "last"]);
}

// --- spawnTool ---

/// `process.execPath`.
fn node() -> PathBuf {
    PathBuf::from(std::env::var("PLAYOUT_TEST_NODE").unwrap_or_else(|_| "node".to_string()))
}

#[tokio::test]
async fn streams_lines_and_the_exit_code() {
    let temp = temp();
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let proc = spawn_tool(
        &node(),
        &owned(&[
            "-e",
            r#"console.log("one");console.error("two");process.exit(3)"#,
        ]),
        SpawnToolOptions {
            cwd: temp.path().to_path_buf(),
            on_line: {
                let lines = lines.clone();
                Arc::new(move |line, stream| {
                    lines.lock().push(format!("{}:{line}", stream.as_str()));
                })
            },
        },
    );
    assert_eq!(proc.exited.clone().await, Some(3));
    let mut lines = lines.lock().clone();
    lines.sort();
    assert_eq!(lines, ["stderr:two", "stdout:one"]);
}

/// Not in the TypeScript suite: the text Node gave for a program that is not there reaches the player.
#[tokio::test]
async fn says_why_a_program_could_not_start() {
    let temp = temp();
    let missing = temp.path().join("missing.exe");
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let proc = spawn_tool(
        &missing,
        &[],
        SpawnToolOptions {
            cwd: temp.path().to_path_buf(),
            on_line: {
                let lines = lines.clone();
                Arc::new(move |line, stream| {
                    lines.lock().push(format!("{}:{line}", stream.as_str()));
                })
            },
        },
    );
    assert_eq!(proc.exited.clone().await, None);
    assert_eq!(
        *lines.lock(),
        [format!("stderr:spawn {} ENOENT", missing.display())]
    );
}

#[tokio::test]
async fn kills_a_running_program() {
    let temp = temp();
    let proc = spawn_tool(
        &node(),
        &owned(&["-e", "setInterval(() => {}, 1000)"]),
        SpawnToolOptions {
            cwd: temp.path().to_path_buf(),
            on_line: Arc::new(|_, _| {}),
        },
    );
    proc.kill_tree();
    assert_ne!(proc.exited.clone().await, Some(0));
}
