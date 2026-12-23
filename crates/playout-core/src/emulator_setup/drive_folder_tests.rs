//! Port of `src/main/emulator-setup/drive-folder.test.ts`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;
use tempfile::TempDir;

use super::download::{Fetch, FetchResponse, HttpDeps};
use super::drive_folder::{
    download_drive_folder, list_drive_folder, safe_segment, DownloadDriveFolderResult,
    DriveFolderOptions, DriveFolderProgress, DriveFolderSource, DriveTreeFile,
};
use super::junction_tests::{capturing_logger, LogCapture};
use crate::logger::Logger;

#[derive(Debug, Clone)]
struct Entry {
    id: &'static str,
    name: &'static str,
    folder: bool,
}

fn file(id: &'static str, name: &'static str) -> Entry {
    Entry {
        id,
        name,
        folder: false,
    }
}

fn folder(id: &'static str, name: &'static str) -> Entry {
    Entry {
        id,
        name,
        folder: true,
    }
}

type Folders = HashMap<&'static str, Vec<Entry>>;
type Files = HashMap<&'static str, &'static str>;
/// `(url, n) => Response | null`: `n` counts the calls of that URL, this one included.
type Override = Arc<dyn Fn(&str, usize) -> Option<FetchResponse> + Send + Sync>;

struct FakeDrive {
    fetch: Fetch,
    calls: Arc<Mutex<Vec<String>>>,
}

impl FakeDrive {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().clone()
    }
}

/// A fake public Drive: folder id -> entries, file id -> content. Answers like embeddedfolderview / usercontent.
fn fake_drive(folders: Folders, files: Files, forced: Option<Override>) -> FakeDrive {
    let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let fetch: Fetch = Arc::new(move |request| {
        let url = request.url.clone();
        let n = {
            let mut calls = recorded.lock();
            calls.push(url.clone());
            calls.iter().filter(|c| **c == url).count()
        };
        let answer = (|| {
            if let Some(forced) = forced.as_ref().and_then(|forced| forced(&url, n)) {
                return forced;
            }
            let id = url::Url::parse(&url)
                .ok()
                .and_then(|u| {
                    u.query_pairs()
                        .find(|(k, _)| k == "id")
                        .map(|(_, v)| v.into_owned())
                })
                .unwrap_or_default();
            if url.starts_with("https://drive.google.com/embeddedfolderview?") {
                let Some(entries) = folders.get(id.as_str()) else {
                    return FetchResponse::from_bytes(404, "not found");
                };
                let html: String = entries
                    .iter()
                    .map(|e| {
                        let href = if e.folder {
                            format!("drive/folders/{}", e.id)
                        } else {
                            format!("file/d/{}/view?usp=drive_web", e.id)
                        };
                        format!(
                            concat!(
                                r#"<div class="flip-entry" id="entry-{id}" tabindex="0" role="link"><div class="flip-entry-info">"#,
                                r#"<a href="https://drive.google.com/{href}" target="_blank">"#,
                                r#"<div aria-label="{label}"></div><div class="flip-entry-title">{name}</div></a></div></div>"#
                            ),
                            id = e.id,
                            href = href,
                            label = if e.folder { "Folder" } else { "Binary" },
                            name = e.name
                        )
                    })
                    .collect();
                return FetchResponse::from_bytes(
                    200,
                    format!(r#"<html><div class="flip-entries">{html}</div></html>"#),
                )
                .with_header("content-type", "text/html");
            }
            if url.starts_with("https://drive.usercontent.google.com/download?") {
                let Some(body) = files.get(id.as_str()) else {
                    return FetchResponse::from_bytes(404, "nope");
                };
                return FetchResponse::from_bytes(200, *body)
                    .with_header("content-type", "application/octet-stream")
                    .with_header("content-length", &body.len().to_string());
            }
            FetchResponse::from_bytes(500, "?")
        })();
        async move { Ok(answer) }.boxed()
    });
    FakeDrive { fetch, calls }
}

fn forced(
    f: impl Fn(&str, usize) -> Option<FetchResponse> + Send + Sync + 'static,
) -> Option<Override> {
    Some(Arc::new(f))
}

struct Fixture {
    _tmp: TempDir,
    dir: PathBuf,
    log: Logger,
    logs: LogCapture,
}

fn setup() -> Fixture {
    let tmp = tempfile::Builder::new()
        .prefix("playout-drive-folder-")
        .tempdir()
        .expect("temp dir");
    let dir = tmp.path().to_path_buf();
    let (log, logs) = capturing_logger("drive-folder-test");
    Fixture {
        _tmp: tmp,
        dir,
        log,
        logs,
    }
}

impl Fixture {
    fn deps(&self, drive: &FakeDrive) -> HttpDeps {
        HttpDeps {
            fetch: Some(drive.fetch.clone()),
            signal: None,
            log: self.log.clone(),
            retry_delay_ms: Some(0),
        }
    }
}

/// The RPCS3-like tree used by most tests.
fn tree_folders() -> Folders {
    HashMap::from([
        (
            "top",
            vec![
                folder("cfg", "config"),
                folder("df", "dev_flash"),
                folder("logs", "log"),
                file("exe", "rpcs3.exe"),
                file("qt", "Qt6Core.dll"),
            ],
        ),
        (
            "cfg",
            vec![file("vfs", "vfs.yml"), file("cfgyml", "config.yml")],
        ),
        ("df", vec![folder("vsh", "vsh")]),
        (
            "vsh",
            vec![
                folder("mod", "module"),
                // A nested folder named like a skipped top-level one is kept.
                folder("nlog", "log"),
            ],
        ),
        ("mod", vec![file("self", "vsh.self")]),
        ("nlog", vec![file("nl", "keep.txt")]),
        ("logs", vec![file("l1", "RPCS3.log")]),
    ])
}

fn tree_files() -> Files {
    HashMap::from([
        ("exe", "MZ-exe"),
        ("qt", "qt"),
        ("vfs", "/dev_hdd0/: x\n"),
        ("cfgyml", "Core: {}\n"),
        ("self", "SCE"),
        ("nl", "n"),
        ("l1", "old log"),
    ])
}

fn source() -> DriveFolderSource {
    DriveFolderSource {
        folder_id: "top".to_string(),
        skip: Some(vec!["LOG".to_string()]),
    }
}

fn tree(root: &Path) -> BTreeMap<String, String> {
    fn walk(d: &Path, rel: &str, out: &mut BTreeMap<String, String>) {
        for e in std::fs::read_dir(d).expect("readdir") {
            let e = e.expect("entry");
            let name = e.file_name().to_string_lossy().into_owned();
            let r = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            if e.file_type().expect("type").is_dir() {
                walk(&e.path(), &r, out);
            } else {
                let text = String::from_utf8(std::fs::read(e.path()).expect("read")).expect("utf8");
                out.insert(r, text);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, "", &mut out);
    out
}

fn expected_tree(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn read(p: impl AsRef<Path>) -> String {
    String::from_utf8(std::fs::read(p).expect("read")).expect("utf8")
}

fn attempts(n: u32) -> Option<DriveFolderOptions> {
    Some(DriveFolderOptions {
        attempts: Some(n),
        ..DriveFolderOptions::default()
    })
}

// --- safeSegment ---

#[test]
fn keeps_ordinary_names_and_makes_the_rest_safe_for_windows() {
    assert_eq!(safe_segment("Qt6Core.dll").as_deref(), Some("Qt6Core.dll"));
    assert_eq!(safe_segment("a:b*c?.txt").as_deref(), Some("a_b_c_.txt"));
    assert_eq!(safe_segment("../evil").as_deref(), Some(".._evil"));
    assert_eq!(safe_segment("..\\evil").as_deref(), Some(".._evil"));
    assert_eq!(safe_segment("name. ").as_deref(), Some("name"));
    assert_eq!(safe_segment("CON").as_deref(), Some("_CON"));
    assert_eq!(safe_segment("nul.txt").as_deref(), Some("_nul.txt"));
    assert_eq!(safe_segment("console.txt").as_deref(), Some("console.txt"));
    assert_eq!(safe_segment(".."), None);
    assert_eq!(safe_segment("."), None);
    assert_eq!(safe_segment("   "), None);
}

// --- listDriveFolder ---

#[tokio::test]
async fn walks_subfolders_told_apart_from_files_by_their_link_and_leaves_out_skipped_top_level_entries(
) {
    let f = setup();
    let drive = fake_drive(tree_folders(), tree_files(), None);
    let files = list_drive_folder(&source(), &f.deps(&drive), None)
        .await
        .unwrap();
    let mut paths: Vec<String> = files.iter().map(|f| f.path.replace('\\', "/")).collect();
    paths.sort();
    assert_eq!(
        paths,
        vec![
            "Qt6Core.dll",
            "config/config.yml",
            "config/vfs.yml",
            "dev_flash/vsh/log/keep.txt",
            "dev_flash/vsh/module/vsh.self",
            "rpcs3.exe"
        ]
    );
    assert_eq!(
        files
            .iter()
            .find(|f| f.path == "rpcs3.exe")
            .map(|f| f.id.as_str()),
        Some("exe")
    );
}

#[tokio::test]
async fn skips_unusable_and_duplicate_names_and_sanitises_the_others() {
    let f = setup();
    let drive = fake_drive(
        HashMap::from([(
            "top",
            vec![
                file("a", ".."),
                file("b", "../../escape.dll"),
                file("c", "dup.txt"),
                file("d", "DUP.txt"),
                file("e", "aux"),
            ],
        )]),
        HashMap::new(),
        None,
    );
    let files = list_drive_folder(&source(), &f.deps(&drive), None)
        .await
        .unwrap();
    let tree_file = |id: &str, path: &str| DriveTreeFile {
        id: id.to_string(),
        path: path.to_string(),
    };
    assert_eq!(
        files,
        vec![
            tree_file("b", ".._.._escape.dll"),
            tree_file("c", "dup.txt"),
            tree_file("e", "_aux")
        ]
    );
    let warnings = f.logs.warns();
    assert!(warnings.iter().any(|w| w.contains("cannot be used")));
    assert!(warnings
        .iter()
        .any(|w| w.contains("second entry named DUP.txt")));
}

#[tokio::test]
async fn retries_a_429_or_5xx_listing_and_fails_at_once_on_a_404() {
    let f = setup();
    let flaky = fake_drive(
        tree_folders(),
        tree_files(),
        forced(|url, n| {
            (url.contains("embeddedfolderview?id=cfg") && n <= 2)
                .then(|| FetchResponse::from_bytes(if n == 1 { 429 } else { 503 }, "slow down"))
        }),
    );
    assert_eq!(
        list_drive_folder(&source(), &f.deps(&flaky), None)
            .await
            .unwrap()
            .len(),
        6
    );
    assert_eq!(
        flaky
            .calls()
            .iter()
            .filter(|c| c.contains("id=cfg"))
            .count(),
        3
    );

    let missing = fake_drive(HashMap::new(), HashMap::new(), None);
    let err = list_drive_folder(&source(), &f.deps(&missing), None)
        .await
        .expect_err("the folder is not there");
    assert!(err.to_string().contains("HTTP 404"), "unexpected: {err}");
    assert_eq!(missing.calls().len(), 1);
}

#[tokio::test]
async fn gives_up_after_the_attempts_run_out() {
    let f = setup();
    let down = fake_drive(
        tree_folders(),
        tree_files(),
        forced(|_url, _n| Some(FetchResponse::from_bytes(500, ""))),
    );
    let err = list_drive_folder(&source(), &f.deps(&down), attempts(3))
        .await
        .expect_err("the listing keeps failing");
    assert!(err.to_string().contains("HTTP 500"), "unexpected: {err}");
    assert_eq!(down.calls().len(), 3);
}

#[tokio::test]
async fn refuses_a_page_that_is_not_a_folder_listing_not_shared_publicly() {
    let f = setup();
    let sign_in = fake_drive(
        tree_folders(),
        tree_files(),
        forced(|_url, _n| Some(FetchResponse::from_bytes(200, "<html>Sign in</html>"))),
    );
    let err = list_drive_folder(&source(), &f.deps(&sign_in), None)
        .await
        .expect_err("not a listing");
    assert!(
        err.to_string().contains("shared publicly"),
        "unexpected: {err}"
    );
}

#[tokio::test]
async fn stops_at_the_file_folder_and_depth_caps() {
    let f = setup();
    let drive = fake_drive(tree_folders(), tree_files(), None);
    let deps = f.deps(&drive);
    let err = list_drive_folder(
        &source(),
        &deps,
        Some(DriveFolderOptions {
            max_files: Some(3),
            ..DriveFolderOptions::default()
        }),
    )
    .await
    .expect_err("too many files");
    assert!(
        err.to_string().contains("more than 3 files"),
        "unexpected: {err}"
    );
    let err = list_drive_folder(
        &source(),
        &deps,
        Some(DriveFolderOptions {
            max_depth: Some(2),
            ..DriveFolderOptions::default()
        }),
    )
    .await
    .expect_err("too deep");
    assert!(
        err.to_string().contains("more than 2 folders deep"),
        "unexpected: {err}"
    );
    let err = list_drive_folder(
        &source(),
        &deps,
        Some(DriveFolderOptions {
            max_folders: Some(3),
            ..DriveFolderOptions::default()
        }),
    )
    .await
    .expect_err("too many folders");
    assert!(
        err.to_string().contains("more than 3 folders"),
        "unexpected: {err}"
    );
    // A folder that contains itself never loops: the depth cap ends it.
    let looped = fake_drive(
        HashMap::from([("top", vec![folder("top", "again")])]),
        HashMap::new(),
        None,
    );
    let err = list_drive_folder(&source(), &f.deps(&looped), None)
        .await
        .expect_err("a folder inside itself");
    let text = err.to_string();
    assert!(
        text.contains("deep") || text.contains("folders"),
        "unexpected: {err}"
    );
}

// --- downloadDriveFolder ---

#[tokio::test]
async fn downloads_the_tree_into_the_folder_reporting_files_done() {
    let f = setup();
    let drive = fake_drive(tree_folders(), tree_files(), None);
    let dest = f.dir.join("out");
    let progress: Arc<Mutex<Vec<DriveFolderProgress>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = progress.clone();
    let on_progress = move |p: DriveFolderProgress| seen.lock().push(p);
    let result = download_drive_folder(&source(), &dest, &f.deps(&drive), Some(&on_progress), None)
        .await
        .unwrap();
    assert_eq!(
        result,
        DownloadDriveFolderResult {
            files: 6,
            downloaded: 6
        }
    );
    assert_eq!(
        tree(&dest),
        expected_tree(&[
            ("Qt6Core.dll", "qt"),
            ("config/config.yml", "Core: {}\n"),
            ("config/vfs.yml", "/dev_hdd0/: x\n"),
            ("dev_flash/vsh/log/keep.txt", "n"),
            ("dev_flash/vsh/module/vsh.self", "SCE"),
            ("rpcs3.exe", "MZ-exe"),
        ])
    );
    let last = *progress.lock().last().expect("progress was reported");
    assert_eq!((last.files_done, last.files_total), (6, 6));
    let bytes: usize = tree_files()
        .iter()
        .filter(|(id, _)| **id != "l1")
        .map(|(_, body)| body.len())
        .sum();
    assert_eq!(last.bytes_done, bytes as i64);
}

#[tokio::test]
async fn resumes_files_already_there_are_kept_a_leftover_partial_file_is_downloaded_again() {
    let f = setup();
    let dest = f.dir.join("out");
    std::fs::create_dir_all(dest.join("config")).unwrap();
    std::fs::write(dest.join("rpcs3.exe"), "MZ-exe").unwrap();
    std::fs::write(dest.join("config").join("vfs.yml.playout-part"), "half").unwrap();
    let drive = fake_drive(tree_folders(), tree_files(), None);
    let result = download_drive_folder(&source(), &dest, &f.deps(&drive), None, None)
        .await
        .unwrap();
    assert_eq!(
        result,
        DownloadDriveFolderResult {
            files: 6,
            downloaded: 5
        }
    );
    assert!(!drive.calls().iter().any(|c| c.contains("download?id=exe")));
    assert_eq!(read(dest.join("config").join("vfs.yml")), "/dev_hdd0/: x\n");
    let names: Vec<String> = std::fs::read_dir(dest.join("config"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!names.contains(&"vfs.yml.playout-part".to_string()));
}

#[tokio::test]
async fn retries_a_short_or_refused_file_download_and_leaves_no_partial_file_after_a_failure() {
    let f = setup();
    let short = fake_drive(
        tree_folders(),
        tree_files(),
        forced(|url, n| {
            if url.contains("download?id=qt") && n == 1 {
                Some(FetchResponse::from_bytes(200, "q").with_header("content-length", "2"))
            } else if url.contains("download?id=self") && n == 1 {
                Some(FetchResponse::from_bytes(429, "").with_header("retry-after", "1"))
            } else {
                None
            }
        }),
    );
    let dest = f.dir.join("out");
    download_drive_folder(&source(), &dest, &f.deps(&short), None, None)
        .await
        .unwrap();
    assert_eq!(read(dest.join("Qt6Core.dll")), "qt");
    assert_eq!(
        read(
            dest.join("dev_flash")
                .join("vsh")
                .join("module")
                .join("vsh.self")
        ),
        "SCE"
    );

    // Drive's download-limit page (HTML for a binary) is an error once the attempts run out.
    let limited = fake_drive(
        tree_folders(),
        tree_files(),
        forced(|url, _n| {
            url.contains("download?id=exe").then(|| {
                FetchResponse::from_bytes(200, "<html>quota</html>")
                    .with_header("content-type", "text/html")
            })
        }),
    );
    let dest2 = f.dir.join("out2");
    let err = download_drive_folder(&source(), &dest2, &f.deps(&limited), None, attempts(2))
        .await
        .expect_err("the download limit page");
    assert!(
        err.to_string().contains("web page instead of the file"),
        "unexpected: {err}"
    );
    assert_eq!(
        limited
            .calls()
            .iter()
            .filter(|c| c.contains("download?id=exe"))
            .count(),
        2
    );
    let left: Vec<String> = tree(&dest2).into_keys().collect();
    assert!(!left.iter().any(|p| p.ends_with(".playout-part")));
    assert!(!left.contains(&"rpcs3.exe".to_string()));
}

#[tokio::test]
async fn takes_a_compressed_answer_whose_content_length_is_the_size_on_the_wire() {
    let f = setup();
    // fetch decompresses it; the header still gives the compressed size.
    let drive = fake_drive(
        tree_folders(),
        tree_files(),
        forced(|url, _n| {
            url.contains("download?id=cfgyml").then(|| {
                FetchResponse::from_bytes(200, "Core: {}\n")
                    .with_header("content-encoding", "gzip")
                    .with_header("content-length", "3")
            })
        }),
    );
    let dest = f.dir.join("out");
    download_drive_folder(&source(), &dest, &f.deps(&drive), None, attempts(2))
        .await
        .unwrap();
    assert_eq!(read(dest.join("config").join("config.yml")), "Core: {}\n");
    assert_eq!(
        drive
            .calls()
            .iter()
            .filter(|c| c.contains("download?id=cfgyml"))
            .count(),
        1
    );
}

#[tokio::test]
async fn fails_for_an_empty_folder() {
    let f = setup();
    let drive = fake_drive(HashMap::from([("top", Vec::new())]), HashMap::new(), None);
    let err = download_drive_folder(&source(), f.dir.join("out"), &f.deps(&drive), None, None)
        .await
        .expect_err("an empty folder");
    assert!(err.to_string().contains("empty"), "unexpected: {err}");
}
