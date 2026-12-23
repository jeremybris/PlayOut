use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::{FutureExt, StreamExt};
use indexmap::IndexMap;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::download::{
    download_file, fetch_json, fetch_text, safe_file_name, AbortError, Fetch, FetchRequest,
    FetchResponse, HttpDeps, USER_AGENT,
};
use super::types::ResolvedDownload;
use crate::logger::Logger;

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

#[derive(Debug, Clone)]
struct Call {
    #[allow(dead_code)]
    url: String,
    headers: IndexMap<String, String>,
}

type Handler = Box<dyn Fn(&str) -> anyhow::Result<FetchResponse> + Send + Sync>;

fn handler(f: impl Fn(&str) -> anyhow::Result<FetchResponse> + Send + Sync + 'static) -> Handler {
    Box::new(f)
}

/// A fetch answering from a list of handlers, one per call (the last repeats).
fn fake_fetch(handlers: Vec<Handler>) -> (Fetch, Arc<Mutex<Vec<Call>>>) {
    let calls: Arc<Mutex<Vec<Call>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let fetch: Fetch = Arc::new(move |request: FetchRequest| {
        let index = {
            let mut calls = recorded.lock().unwrap();
            calls.push(Call {
                url: request.url.clone(),
                headers: request.headers.clone(),
            });
            calls.len() - 1
        };
        let answer = handlers[index.min(handlers.len() - 1)](&request.url);
        async move { answer }.boxed()
    });
    (fetch, calls)
}

fn deps(fetch: Fetch) -> HttpDeps {
    HttpDeps {
        fetch: Some(fetch),
        signal: None,
        log: Logger::silent(),
        retry_delay_ms: Some(0),
    }
}

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-dl-")
        .tempdir()
        .unwrap()
}

fn readdir(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

const BODY: &[u8] = b"emulator archive bytes";

fn ok() -> FetchResponse {
    FetchResponse::from_bytes(200, BODY).with_header("content-length", &BODY.len().to_string())
}

fn ok_handler() -> Handler {
    handler(|_| Ok(ok()))
}

fn status(code: u16, text: &'static str) -> Handler {
    handler(move |_| Ok(FetchResponse::from_bytes(code, text)))
}

fn download(url: &str, file_name: &str) -> ResolvedDownload {
    ResolvedDownload {
        version: "1".to_string(),
        url: url.to_string(),
        file_name: file_name.to_string(),
        sha256: None,
        size: None,
    }
}

#[tokio::test]
async fn download_file_streams_verifies_the_hash_and_size_and_renames_into_place() {
    let dir = temp_dir();
    let (fetch, calls) = fake_fetch(vec![ok_handler()]);
    let progress: Arc<Mutex<Vec<(u64, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = progress.clone();
    let on_bytes = move |done: u64, total: u64| seen.lock().unwrap().push((done, total));
    let path = download_file(
        &ResolvedDownload {
            sha256: Some(sha(BODY).to_uppercase()),
            size: Some(BODY.len() as u64),
            ..download("https://host/a.7z", "a.7z")
        },
        dir.path(),
        &deps(fetch),
        Some(&on_bytes),
    )
    .await
    .unwrap();
    assert_eq!(path, dir.path().join("a.7z"));
    assert_eq!(std::fs::read(&path).unwrap(), BODY);
    assert_eq!(
        progress.lock().unwrap().last().copied(),
        Some((BODY.len() as u64, BODY.len() as u64))
    );
    assert_eq!(readdir(dir.path()), ["a.7z"]);
    assert_eq!(
        calls.lock().unwrap()[0]
            .headers
            .get("User-Agent")
            .map(String::as_str),
        Some(USER_AGENT)
    );
    assert!(!USER_AGENT.contains("Mozilla"));
}

#[tokio::test]
async fn download_file_rejects_a_checksum_mismatch_without_retrying_and_leaves_no_part() {
    let dir = temp_dir();
    let (fetch, calls) = fake_fetch(vec![ok_handler()]);
    let err = download_file(
        &ResolvedDownload {
            sha256: Some("0".repeat(64)),
            ..download("https://host/a.7z", "a.7z")
        },
        dir.path(),
        &deps(fetch),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("checksum mismatch"), "{err}");
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert_eq!(readdir(dir.path()), Vec::<String>::new());
}

#[tokio::test]
async fn download_file_rejects_a_size_mismatch() {
    let dir = temp_dir();
    let (fetch, _calls) = fake_fetch(vec![ok_handler()]);
    let err = download_file(
        &ResolvedDownload {
            size: Some(3),
            ..download("https://host/a.7z", "a.7z")
        },
        dir.path(),
        &deps(fetch),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("expected 3"), "{err}");
    assert_eq!(readdir(dir.path()), Vec::<String>::new());
}

#[tokio::test]
async fn download_file_retries_5xx_and_network_errors_then_succeeds() {
    let dir = temp_dir();
    let (fetch, calls) = fake_fetch(vec![
        status(503, "busy"),
        handler(|_| Err(anyhow::anyhow!("fetch failed"))),
        ok_handler(),
    ]);
    let path = download_file(
        &download("https://host/a.zip", "a.zip"),
        dir.path(),
        &deps(fetch),
        None,
    )
    .await
    .unwrap();
    assert_eq!(calls.lock().unwrap().len(), 3);
    assert_eq!(std::fs::read(&path).unwrap(), BODY);
}

#[tokio::test]
async fn download_file_gives_up_after_three_attempts() {
    let dir = temp_dir();
    let (fetch, calls) = fake_fetch(vec![status(500, "down")]);
    let err = download_file(
        &download("https://host/a.zip", "a.zip"),
        dir.path(),
        &deps(fetch),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("HTTP 500"), "{err}");
    assert_eq!(calls.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn download_file_does_not_retry_a_404() {
    let dir = temp_dir();
    let (fetch, calls) = fake_fetch(vec![status(404, "gone")]);
    let err = download_file(
        &download("https://host/a.zip", "a.zip"),
        dir.path(),
        &deps(fetch),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("HTTP 404 from host"), "{err}");
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn download_file_refuses_http_urls_also_after_a_redirect() {
    let dir = temp_dir();
    let (fetch, calls) = fake_fetch(vec![ok_handler()]);
    let err = download_file(
        &download("http://host/a.zip", "a.zip"),
        dir.path(),
        &deps(fetch),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("non-https"), "{err}");
    assert_eq!(calls.lock().unwrap().len(), 0);
    let (redirected, redirected_calls) = fake_fetch(vec![handler(|_| {
        let mut res = ok();
        res.url = "http://evil/a.zip".to_string();
        Ok(res)
    })]);
    let err = download_file(
        &download("https://host/a.zip", "a.zip"),
        dir.path(),
        &deps(redirected),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("non-https"), "{err}");
    assert_eq!(redirected_calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn download_file_sanitizes_the_file_name() {
    let dir = temp_dir();
    let (fetch, _calls) = fake_fetch(vec![ok_handler()]);
    let path: PathBuf = download_file(
        &download("https://host/a.zip", "..\\..\\evil/x:y.zip"),
        dir.path(),
        &deps(fetch),
        None,
    )
    .await
    .unwrap();
    assert_eq!(path, dir.path().join("x_y.zip"));
    assert_eq!(safe_file_name("../.."), "download");
}

#[tokio::test]
async fn download_file_honors_a_cancelled_signal() {
    let dir = temp_dir();
    let signal = CancellationToken::new();
    signal.cancel();
    let (fetch, calls) = fake_fetch(vec![handler(|_| Err(AbortError.into()))]);
    let result = download_file(
        &download("https://host/a.zip", "a.zip"),
        dir.path(),
        &HttpDeps {
            signal: Some(signal),
            ..deps(fetch)
        },
        None,
    )
    .await;
    assert!(result.is_err());
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert_eq!(readdir(dir.path()), Vec::<String>::new());
}

#[tokio::test]
async fn fetch_json_fetch_text_sends_the_github_accept_header_to_the_github_api_only() {
    let (fetch, calls) = fake_fetch(vec![handler(|_| {
        Ok(FetchResponse::from_bytes(200, r#"{"a":1}"#)
            .with_header("content-type", "application/json"))
    })]);
    let deps = deps(fetch);
    assert_eq!(
        fetch_json::<Value>(
            "https://api.github.com/repos/x/y/releases/latest",
            &deps,
            None
        )
        .await
        .unwrap(),
        json!({ "a": 1 })
    );
    assert_eq!(
        calls.lock().unwrap()[0]
            .headers
            .get("Accept")
            .map(String::as_str),
        Some("application/vnd.github+json")
    );
    fetch_json::<Value>("https://dolphin-emu.org/update/latest/beta/", &deps, None)
        .await
        .unwrap();
    assert_eq!(calls.lock().unwrap()[1].headers.get("Accept"), None);
}

#[tokio::test]
async fn fetch_json_fetch_text_names_github_rate_limiting() {
    let (fetch, calls) = fake_fetch(vec![handler(|_| {
        Ok(FetchResponse::from_bytes(403, "limit").with_header("x-ratelimit-remaining", "0"))
    })]);
    let err = fetch_json::<Value>(
        "https://api.github.com/repos/x/y/releases/latest",
        &deps(fetch),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("rate limit"), "{err}");
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn fetch_json_fetch_text_fetches_text_and_refuses_http() {
    let (fetch, _calls) = fake_fetch(vec![handler(|_| {
        Ok(FetchResponse::from_bytes(200, "<html>"))
    })]);
    let deps = deps(fetch);
    assert_eq!(
        fetch_text("https://buildbot.libretro.com/stable/", &deps)
            .await
            .unwrap(),
        "<html>"
    );
    let err = fetch_text("http://buildbot.libretro.com/stable/", &deps)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("non-https"), "{err}");
}

// Below: behaviour the original got from the Fetch API and `pipeline`, which the Rust code does itself.

#[tokio::test]
async fn download_file_stops_when_cancelled_while_data_keeps_coming() {
    let dir = temp_dir();
    let signal = CancellationToken::new();
    let (fetch, calls) = fake_fetch(vec![handler(|_| {
        let mut res = ok();
        res.body = Some(
            futures::stream::iter((0..3).map(|_| Ok(bytes::Bytes::from_static(BODY)))).boxed(),
        );
        Ok(res)
    })]);
    let chunks = Arc::new(Mutex::new(0u32));
    let (seen, cancel) = (chunks.clone(), signal.clone());
    let on_bytes = move |_done: u64, _total: u64| {
        *seen.lock().unwrap() += 1;
        cancel.cancel();
    };
    let err = download_file(
        &download("https://host/a.zip", "a.zip"),
        dir.path(),
        &HttpDeps {
            signal: Some(signal),
            ..deps(fetch)
        },
        Some(&on_bytes),
    )
    .await
    .unwrap_err();
    assert!(err.downcast_ref::<AbortError>().is_some(), "{err}");
    assert_eq!(*chunks.lock().unwrap(), 1);
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert_eq!(readdir(dir.path()), Vec::<String>::new());
}

#[tokio::test]
async fn fetch_json_fetch_text_drops_a_byte_order_mark() {
    let (fetch, _calls) = fake_fetch(vec![handler(|_| {
        Ok(FetchResponse::from_bytes(200, "\u{feff}{\"a\":1}"))
    })]);
    let deps = deps(fetch);
    assert_eq!(
        fetch_json::<Value>("https://host/a.json", &deps, None)
            .await
            .unwrap(),
        json!({ "a": 1 })
    );
    assert_eq!(
        fetch_text("https://host/a.json", &deps).await.unwrap(),
        "{\"a\":1}"
    );
}
