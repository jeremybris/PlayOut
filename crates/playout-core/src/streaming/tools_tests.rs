// Port of src/main/streaming/tools.test.ts.

use std::path::Path;
use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::tools::{
    ensure_github_tool, find_tool_file, read_installed_tool, sha256_from_digest, GithubToolOptions,
    GithubToolSpec,
};
use crate::emulator_setup::download::{Fetch, FetchRequest, FetchResponse};
use crate::logger::Logger;
use crate::util::hash::crc32_update;

/// A stored (uncompressed) zip of the given files.
fn make_zip(files: &[(&str, &str)]) -> Vec<u8> {
    fn put16(buf: &mut [u8], at: usize, value: usize) {
        buf[at..at + 2].copy_from_slice(&(value as u16).to_le_bytes());
    }
    fn put32(buf: &mut [u8], at: usize, value: u32) {
        buf[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    let mut out: Vec<u8> = Vec::new();
    let mut dir: Vec<u8> = Vec::new();
    for (name, text) in files {
        let data = text.as_bytes();
        let offset = out.len();
        let crc = crc32_update(0, data);
        let mut local = [0u8; 30];
        put32(&mut local, 0, 0x0403_4b50);
        put16(&mut local, 4, 20);
        put32(&mut local, 14, crc);
        put32(&mut local, 18, data.len() as u32);
        put32(&mut local, 22, data.len() as u32);
        put16(&mut local, 26, name.len());
        out.extend_from_slice(&local);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        let mut central = [0u8; 46];
        put32(&mut central, 0, 0x0201_4b50);
        put16(&mut central, 4, 20);
        put16(&mut central, 6, 20);
        put32(&mut central, 16, crc);
        put32(&mut central, 20, data.len() as u32);
        put32(&mut central, 24, data.len() as u32);
        put16(&mut central, 28, name.len());
        put32(&mut central, 42, offset as u32);
        dir.extend_from_slice(&central);
        dir.extend_from_slice(name.as_bytes());
    }
    let mut eocd = [0u8; 22];
    put32(&mut eocd, 0, 0x0605_4b50);
    put16(&mut eocd, 8, files.len());
    put16(&mut eocd, 10, files.len());
    put32(&mut eocd, 12, dir.len() as u32);
    put32(&mut eocd, 16, out.len() as u32);
    out.extend_from_slice(&dir);
    out.extend_from_slice(&eocd);
    out
}

fn tool_zip() -> Vec<u8> {
    make_zip(&[("Tool/tool.exe", "exe"), ("Tool/readme.txt", "hi")])
}

fn sha(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// What GitHub says of the asset's digest.
#[derive(Clone, Default)]
enum FakeDigest {
    /// The zip's own.
    #[default]
    Right,
    None,
    Other(String),
}

#[derive(Clone, Default)]
struct FakeGithub {
    zip: Vec<u8>,
    tag: Option<&'static str>,
    digest: FakeDigest,
    api_status: Option<u16>,
}

struct FakeServer {
    fetch: Fetch,
    calls: Arc<Mutex<Vec<String>>>,
}

impl FakeServer {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().clone()
    }

    fn downloads(&self) -> usize {
        self.calls
            .lock()
            .iter()
            .filter(|u| u.starts_with("https://dl/"))
            .count()
    }
}

/// GitHub's API and download host, answering from memory.
fn fake_github(opts: FakeGithub) -> FakeServer {
    const NAME: &str = "Tool-x64.zip";
    let calls: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = calls.clone();
    let fetch: Fetch = Arc::new(move |request: FetchRequest| {
        let url = request.url;
        seen.lock().push(url.clone());
        let answer = if url.starts_with("https://api.github.com/") {
            if let Some(status) = opts.api_status {
                FetchResponse::from_bytes(status, "rate limited".as_bytes().to_vec())
            } else {
                let digest = match &opts.digest {
                    FakeDigest::Right => json!(format!("sha256:{}", sha(&opts.zip))),
                    FakeDigest::None => Value::Null,
                    FakeDigest::Other(digest) => json!(digest),
                };
                let release = json!({
                    "tag_name": opts.tag.unwrap_or("v1.0.0"),
                    "assets": [
                        { "name": "Tool-arm64.zip", "browser_download_url": "https://dl/arm", "size": 1 },
                        {
                            "name": NAME,
                            "browser_download_url": format!("https://dl/{NAME}"),
                            "size": opts.zip.len(),
                            "digest": digest
                        }
                    ]
                });
                FetchResponse::from_bytes(200, release.to_string().into_bytes())
            }
        } else if url.contains(NAME) {
            FetchResponse::from_bytes(200, opts.zip.clone())
                .with_header("content-length", &opts.zip.len().to_string())
        } else {
            FetchResponse::from_bytes(404, "not found".as_bytes().to_vec())
        };
        async move { Ok(answer) }.boxed()
    });
    FakeServer { fetch, calls }
}

fn options(root: &Path, server: &FakeServer) -> GithubToolOptions {
    GithubToolOptions {
        spec: GithubToolSpec {
            repo: "owner/tool".to_string(),
            asset_pattern: Regex::new(r"^Tool-x64\.zip$").unwrap(),
            pinned_tag: None,
            pinned_asset: None,
            expected_sha256: None,
        },
        root: root.to_path_buf(),
        fetch: Some(server.fetch.clone()),
        on_progress: None,
        log: Logger::silent(),
        required_file: None,
    }
}

fn read_dir(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

// --- ensureGithubTool ---

#[tokio::test]
async fn downloads_verifies_against_the_api_digest_extracts_and_records_the_release() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let zip = tool_zip();
    let server = fake_github(FakeGithub {
        zip: zip.clone(),
        ..Default::default()
    });
    let progress: Arc<Mutex<Vec<u64>>> = Arc::default();
    let seen = progress.clone();
    let installed = ensure_github_tool(GithubToolOptions {
        on_progress: Some(Arc::new(move |done, _total| seen.lock().push(done))),
        ..options(root, &server)
    })
    .await
    .unwrap();
    assert_eq!(installed.tag, "v1.0.0");
    assert_eq!(installed.sha256, sha(&zip));
    assert_eq!(installed.dir, root.join("v1.0.0"));
    let exe = installed.dir.join("Tool").join("tool.exe");
    assert_eq!(std::fs::read_to_string(exe).unwrap(), "exe");
    assert_eq!(progress.lock().last(), Some(&(zip.len() as u64)));
    assert_eq!(
        server.calls()[0],
        "https://api.github.com/repos/owner/tool/releases/latest"
    );
    let marker: Value =
        serde_json::from_slice(&std::fs::read(root.join("installed.json")).unwrap()).unwrap();
    assert_eq!(marker["tag"], "v1.0.0");
    assert_eq!(marker["asset"], "Tool-x64.zip");
    assert_eq!(marker["sha256"], json!(sha(&zip)));
    // No zip or staging folder is left behind.
    assert_eq!(read_dir(root), ["installed.json", "v1.0.0"]);
}

#[tokio::test]
async fn does_nothing_when_the_release_is_already_installed() {
    let temp = tempfile::tempdir().unwrap();
    let server = fake_github(FakeGithub {
        zip: tool_zip(),
        ..Default::default()
    });
    ensure_github_tool(options(temp.path(), &server))
        .await
        .unwrap();
    let again = ensure_github_tool(options(temp.path(), &server))
        .await
        .unwrap();
    assert_eq!(again.tag, "v1.0.0");
    assert_eq!(server.calls().len(), 2);
}

#[tokio::test]
async fn shares_one_download_between_callers() {
    let temp = tempfile::tempdir().unwrap();
    let server = fake_github(FakeGithub {
        zip: tool_zip(),
        ..Default::default()
    });
    let (a, b) = tokio::join!(
        ensure_github_tool(options(temp.path(), &server)),
        ensure_github_tool(options(temp.path(), &server))
    );
    assert_eq!(a.unwrap(), b.unwrap());
    assert_eq!(server.downloads(), 1);
}

#[tokio::test]
async fn downloads_again_when_the_required_file_is_gone_from_the_installed_release() {
    let temp = tempfile::tempdir().unwrap();
    let server = fake_github(FakeGithub {
        zip: tool_zip(),
        ..Default::default()
    });
    let with_exe = || GithubToolOptions {
        required_file: Some("tool.exe".to_string()),
        ..options(temp.path(), &server)
    };
    let first = ensure_github_tool(with_exe()).await.unwrap();
    // What Windows Defender quarantining the exe looks like: marker and folder stay.
    std::fs::remove_file(first.dir.join("Tool").join("tool.exe")).unwrap();
    let again = ensure_github_tool(with_exe()).await.unwrap();
    let exe = again.dir.join("Tool").join("tool.exe");
    assert_eq!(std::fs::read_to_string(exe).unwrap(), "exe");
    assert_eq!(server.downloads(), 2);
    // While it is there, nothing is downloaded.
    ensure_github_tool(with_exe()).await.unwrap();
    assert_eq!(server.downloads(), 2);
}

#[tokio::test]
async fn asks_for_the_pinned_tag_and_replaces_an_older_release() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let zip = tool_zip();
    let old = fake_github(FakeGithub {
        zip: zip.clone(),
        tag: Some("v0.9"),
        ..Default::default()
    });
    ensure_github_tool(options(root, &old)).await.unwrap();
    let server = fake_github(FakeGithub {
        zip: zip.clone(),
        tag: Some("v1.0.0"),
        ..Default::default()
    });
    let mut opts = options(root, &server);
    opts.spec.pinned_tag = Some("v1.0.0".to_string());
    opts.spec.expected_sha256 = Some(sha(&zip));
    let installed = ensure_github_tool(opts).await.unwrap();
    assert_eq!(
        server.calls()[0],
        "https://api.github.com/repos/owner/tool/releases/tags/v1.0.0"
    );
    assert_eq!(installed.tag, "v1.0.0");
    assert_eq!(read_installed_tool(root).await.unwrap().tag, "v1.0.0");
    assert!(!read_dir(root).contains(&"v0.9".to_string()));
}

#[tokio::test]
async fn refuses_a_download_whose_checksum_does_not_match() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let server = fake_github(FakeGithub {
        zip: tool_zip(),
        ..Default::default()
    });
    let mut opts = options(root, &server);
    opts.spec.expected_sha256 = Some("a".repeat(64));
    let err = ensure_github_tool(opts).await.unwrap_err().to_string();
    assert!(err.contains("different checksum"), "{err}");
    let wrong = fake_github(FakeGithub {
        zip: tool_zip(),
        digest: FakeDigest::Other(format!("sha256:{}", "b".repeat(64))),
        ..Default::default()
    });
    let err = ensure_github_tool(options(root, &wrong))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("checksum mismatch"), "{err}");
    assert_eq!(read_installed_tool(root).await, None);
    assert_eq!(read_dir(root), Vec::<String>::new());
}

#[tokio::test]
async fn refuses_to_install_without_any_checksum() {
    let temp = tempfile::tempdir().unwrap();
    let server = fake_github(FakeGithub {
        zip: tool_zip(),
        digest: FakeDigest::None,
        ..Default::default()
    });
    let err = ensure_github_tool(options(temp.path(), &server))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("no checksum"), "{err}");
}

#[tokio::test]
async fn falls_back_to_the_pinned_download_when_the_api_is_unavailable() {
    let temp = tempfile::tempdir().unwrap();
    let zip = tool_zip();
    let server = fake_github(FakeGithub {
        zip: zip.clone(),
        api_status: Some(403),
        ..Default::default()
    });
    let mut opts = options(temp.path(), &server);
    opts.spec.pinned_tag = Some("v1.0.0".to_string());
    opts.spec.pinned_asset = Some("Tool-x64.zip".to_string());
    opts.spec.expected_sha256 = Some(sha(&zip));
    let installed = ensure_github_tool(opts).await.unwrap();
    assert_eq!(installed.tag, "v1.0.0");
    assert_eq!(
        server.calls()[1],
        "https://github.com/owner/tool/releases/download/v1.0.0/Tool-x64.zip"
    );
}

#[tokio::test]
async fn reports_a_failed_lookup_without_a_pinned_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let server = fake_github(FakeGithub {
        zip: tool_zip(),
        api_status: Some(500),
        ..Default::default()
    });
    let err = ensure_github_tool(options(temp.path(), &server))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("HTTP 500"), "{err}");
}

#[tokio::test]
async fn refuses_a_release_tag_that_is_not_a_plain_folder_name() {
    let temp = tempfile::tempdir().unwrap();
    let server = fake_github(FakeGithub {
        zip: tool_zip(),
        tag: Some("../evil"),
        ..Default::default()
    });
    let err = ensure_github_tool(options(temp.path(), &server))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("unusable release tag"), "{err}");
}

// --- helpers ---

#[test]
fn reads_github_digests() {
    assert_eq!(
        sha256_from_digest(Some(&format!("sha256:{}", "AB".repeat(32)))),
        Some("ab".repeat(32))
    );
    assert_eq!(sha256_from_digest(Some("sha512:abc")), None);
    assert_eq!(sha256_from_digest(None), None);
}

#[tokio::test]
async fn finds_a_file_at_any_of_the_first_levels_case_insensitively() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = root.join("a").join("b");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Moonlight.exe"), "").unwrap();
    assert_eq!(
        find_tool_file(root, "moonlight.exe", None).await,
        Some(dir.join("Moonlight.exe"))
    );
    assert_eq!(find_tool_file(root, "moonlight.exe", Some(1)).await, None);
}

#[tokio::test]
async fn ignores_a_marker_whose_folder_is_gone() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("installed.json"), r#"{"tag":"v1"}"#).unwrap();
    assert_eq!(read_installed_tool(temp.path()).await, None);
}
