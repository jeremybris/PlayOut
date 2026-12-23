use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use parking_lot::Mutex;
use serde_json::{json, Value};

use super::aio::{
    add_to_aio_library, ensure_aio_swapper, latest_aio_swapper, open_aio_swapper, spawn_detached,
    AioDownloadFn, AioRelease, EnsureAioSwapperDeps, LatestAioSwapperDeps, OpenAioSwapperDeps,
    SpawnDetached, SpawnDetachedOptions,
};
use crate::emulator_setup::types::ResolvedDownload;

const HASH: &str = "732a6a3d29579cefc20956f9c967f69971282af8748820b326c8c0a561ca0703";
const BASE: &str = "https://github.com/machiavelli31/DLSS-AiO-Swapper/releases/download/v3.0.15/";
const PORTABLE: &str = "DLSS-AiO-Swapper-3.0.15-portable.exe";

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-aio-")
        .tempdir()
        .unwrap()
}

fn read_json(file: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
}

// --- latestAioSwapper ---

fn github_release() -> Value {
    json!({
        "tag_name": "v3.0.15",
        "assets": [
            {
                "name": "DLSS-AiO-Swapper-Setup-3.0.15.exe",
                "browser_download_url": format!("{BASE}DLSS-AiO-Swapper-Setup-3.0.15.exe")
            },
            {
                "name": PORTABLE,
                "browser_download_url": format!("{BASE}{PORTABLE}"),
                "size": 82053080,
                "digest": format!("sha256:{}", HASH.to_uppercase())
            }
        ]
    })
}

async fn latest_of(answer: Value) -> Option<AioRelease> {
    latest_aio_swapper(&LatestAioSwapperDeps {
        fetch_json: Arc::new(move |_url: &str| {
            let answer = answer.clone();
            async move { Ok(answer) }.boxed()
        }),
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn picks_the_portable_exe_with_its_digest() {
    assert_eq!(
        latest_of(github_release()).await,
        Some(AioRelease {
            version: "3.0.15".into(),
            url: format!("{BASE}{PORTABLE}"),
            size: Some(82053080),
            sha256: Some(HASH.into()),
            file_name: PORTABLE.into(),
        })
    );
}

#[tokio::test]
async fn returns_null_without_a_portable_exe_or_outside_the_project() {
    assert_eq!(latest_of(json!({ "assets": [] })).await, None);
    let mut moved = github_release();
    moved["assets"][1]["browser_download_url"] = json!("https://example.com/x.exe");
    assert_eq!(latest_of(moved).await, None);
}

// --- ensureAioSwapper ---

fn release() -> AioRelease {
    AioRelease {
        version: "3.0.15".into(),
        url: format!("{BASE}{PORTABLE}"),
        size: Some(10),
        sha256: Some(HASH.into()),
        file_name: PORTABLE.into(),
    }
}

type Calls = Arc<Mutex<Vec<ResolvedDownload>>>;

/// A download that writes the file, taking `ms`; it notes its calls and how many ran at once at most.
fn download(ms: u64) -> (AioDownloadFn, Calls, Arc<AtomicUsize>) {
    let calls: Calls = Arc::default();
    let active = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let (noted, seen) = (calls.clone(), most.clone());
    let f: AioDownloadFn = Arc::new(move |d: ResolvedDownload, into: &Path| {
        noted.lock().push(d.clone());
        let into = into.to_path_buf();
        let (active, most) = (active.clone(), seen.clone());
        async move {
            let running = active.fetch_add(1, Ordering::SeqCst) + 1;
            most.fetch_max(running, Ordering::SeqCst);
            if ms > 0 {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            std::fs::create_dir_all(&into)?;
            let file = into.join(&d.file_name);
            std::fs::write(&file, "exe")?;
            active.fetch_sub(1, Ordering::SeqCst);
            Ok(file)
        }
        .boxed()
    });
    (f, calls, most)
}

#[tokio::test]
async fn downloads_with_the_digest_removes_older_copies_and_reuses_the_file() {
    let tmp = temp();
    let folder = tmp.path().join("DLSS-AiO-Swapper");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("DLSS-AiO-Swapper-3.0.14-portable.exe"), "old").unwrap();
    std::fs::write(folder.join("notes.txt"), "keep").unwrap();
    let (download, calls, _) = download(0);
    let deps = EnsureAioSwapperDeps { download };
    let exe = ensure_aio_swapper(&release(), tmp.path(), &deps)
        .await
        .unwrap();
    assert_eq!(exe, folder.join(PORTABLE));
    assert_eq!(calls.lock()[0].sha256.as_deref(), Some(HASH));
    assert_eq!(calls.lock()[0].url, release().url);
    let mut names: Vec<String> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, [PORTABLE, "notes.txt"]);
    ensure_aio_swapper(&release(), tmp.path(), &deps)
        .await
        .unwrap();
    assert_eq!(calls.lock().len(), 1);
}

#[tokio::test]
async fn runs_two_calls_at_once_one_after_the_other_so_they_never_share_one_download() {
    let tmp = temp();
    let (slow, calls, most) = download(30);
    let deps = EnsureAioSwapperDeps { download: slow };
    let release = release();
    let (a, b) = tokio::join!(
        ensure_aio_swapper(&release, tmp.path(), &deps),
        ensure_aio_swapper(&release, tmp.path(), &deps)
    );
    assert_eq!(a.unwrap(), b.unwrap());
    assert_eq!(most.load(Ordering::SeqCst), 1);
    assert_eq!(calls.lock().len(), 1);
}

#[tokio::test]
async fn refuses_without_a_checksum_or_from_elsewhere() {
    let tmp = temp();
    let (download, calls, _) = download(0);
    let deps = EnsureAioSwapperDeps { download };
    for (bad, message) in [
        (
            AioRelease {
                sha256: None,
                ..release()
            },
            "checksum",
        ),
        (
            AioRelease {
                url: "https://example.com/a.exe".into(),
                ..release()
            },
            "outside",
        ),
        (
            AioRelease {
                file_name: "..\\evil.exe".into(),
                ..release()
            },
            "file name",
        ),
    ] {
        let err = ensure_aio_swapper(&bad, tmp.path(), &deps)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(message), "{err}");
    }
    assert!(calls.lock().is_empty());
}

// --- addToAioLibrary ---

#[tokio::test]
async fn creates_the_library_with_the_game_and_does_not_add_it_twice() {
    let tmp = temp();
    let file = tmp.path().join("dlss5-swapper").join("library.json");
    assert!(add_to_aio_library(&file, Path::new("D:\\Games\\Foo"))
        .await
        .unwrap());
    let lib = read_json(&file);
    assert_eq!(lib["folders"], json!([]));
    assert_eq!(lib["manual"].as_array().unwrap().len(), 1);
    assert!(!add_to_aio_library(&file, Path::new("d:\\games\\foo\\"))
        .await
        .unwrap());
}

#[tokio::test]
async fn keeps_the_other_fields_and_leaves_broken_files_and_steam_games_alone() {
    let tmp = temp();
    let file = tmp.path().join("library.json");
    std::fs::write(&file, "{\"manual\":[],\"closeToTray\":true}").unwrap();
    add_to_aio_library(&file, Path::new("D:\\Games\\Bar"))
        .await
        .unwrap();
    assert_eq!(read_json(&file)["closeToTray"], json!(true));
    std::fs::write(&file, "{oops").unwrap();
    assert!(!add_to_aio_library(&file, Path::new("D:\\Games\\Bar"))
        .await
        .unwrap());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{oops");
    assert!(!add_to_aio_library(
        &tmp.path().join("x.json"),
        Path::new("D:\\Steam\\steamapps\\common\\Foo")
    )
    .await
    .unwrap());
}

// --- openAioSwapper ---

type Spawns = Arc<Mutex<Vec<(PathBuf, Vec<String>, SpawnDetachedOptions)>>>;

/// A SpawnDetached that notes its calls and fails with `error`, if any.
fn fake_spawn(error: Option<&'static str>) -> (SpawnDetached, Spawns) {
    let spawns: Spawns = Arc::default();
    let noted = spawns.clone();
    let f: SpawnDetached = Arc::new(
        move |file: &Path, args: &[String], options: SpawnDetachedOptions| {
            noted
                .lock()
                .push((file.to_path_buf(), args.to_vec(), options));
            async move {
                match error {
                    Some(message) => Err(anyhow::anyhow!(message)),
                    None => Ok(()),
                }
            }
            .boxed()
        },
    );
    (f, spawns)
}

fn put_exe(dir: &Path) -> PathBuf {
    let exe = dir.join("app.exe");
    std::fs::write(&exe, "exe").unwrap();
    exe
}

#[tokio::test]
async fn starts_the_exe_with_no_arguments_in_its_folder() {
    let tmp = temp();
    let exe = put_exe(tmp.path());
    let library_file = tmp.path().join("library.json");
    let (spawn, spawns) = fake_spawn(None);
    open_aio_swapper(
        &exe,
        Some(Path::new("D:\\Games\\Foo")),
        &OpenAioSwapperDeps {
            spawn_detached: spawn,
            is_app_running: Some(Arc::new(|| async { false }.boxed())),
            library_file: Some(library_file.clone()),
        },
    )
    .await
    .unwrap();
    let cwd = tmp.path().to_path_buf();
    assert_eq!(
        *spawns.lock(),
        [(exe, Vec::<String>::new(), SpawnDetachedOptions { cwd })]
    );
    assert_eq!(
        read_json(&library_file)["manual"].as_array().unwrap().len(),
        1
    );
}

#[tokio::test]
async fn leaves_the_library_alone_while_the_app_runs_or_when_nobody_can_tell() {
    let tmp = temp();
    let exe = put_exe(tmp.path());
    let library_file = tmp.path().join("library.json");
    let game = Path::new("D:\\Games\\Foo");
    open_aio_swapper(
        &exe,
        Some(game),
        &OpenAioSwapperDeps {
            spawn_detached: fake_spawn(None).0,
            is_app_running: Some(Arc::new(|| async { true }.boxed())),
            library_file: Some(library_file.clone()),
        },
    )
    .await
    .unwrap();
    open_aio_swapper(
        &exe,
        Some(game),
        &OpenAioSwapperDeps {
            spawn_detached: fake_spawn(None).0,
            is_app_running: None,
            library_file: Some(library_file.clone()),
        },
    )
    .await
    .unwrap();
    assert!(!library_file.exists());
}

fn only_spawn(spawn: SpawnDetached) -> OpenAioSwapperDeps {
    OpenAioSwapperDeps {
        spawn_detached: spawn,
        is_app_running: None,
        library_file: None,
    }
}

#[tokio::test]
async fn throws_when_the_app_fails_to_start() {
    let tmp = temp();
    let exe = put_exe(tmp.path());
    let (spawn, _) = fake_spawn(Some("spawn EACCES"));
    let err = open_aio_swapper(&exe, None, &only_spawn(spawn))
        .await
        .unwrap_err()
        .to_string();
    let at = err.find("could not start").expect("says it did not start");
    assert!(err[at..].contains("EACCES"), "{err}");
}

#[tokio::test]
async fn throws_when_the_exe_is_missing() {
    let tmp = temp();
    let (spawn, spawns) = fake_spawn(None);
    let err = open_aio_swapper(&tmp.path().join("nope.exe"), None, &only_spawn(spawn))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not downloaded"), "{err}");
    assert!(spawns.lock().is_empty());
}

// --- spawnDetached ---

#[tokio::test]
async fn resolves_once_the_program_has_started_and_rejects_when_it_cannot_start() {
    let tmp = temp();
    let (program, args) = if cfg!(windows) {
        ("cmd.exe", ["/d", "/c", "exit"])
    } else {
        ("/bin/sh", ["-c", ":", "sh"])
    };
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let cwd = std::env::temp_dir();
    spawn_detached(Path::new(program), &args, SpawnDetachedOptions { cwd })
        .await
        .unwrap();
    let cwd = tmp.path().to_path_buf();
    assert!(spawn_detached(
        &tmp.path().join("missing.exe"),
        &[],
        SpawnDetachedOptions { cwd }
    )
    .await
    .is_err());
}
