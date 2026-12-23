use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use anyhow::anyhow;
use futures::{FutureExt, StreamExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::http_cache::{
    cache_key, cached_fetch, CachedFetchDeps, CachedFetchOptions, CachedFrom, CachedResult, Fetch,
    FetchFailed, FetchRequest, FetchResponse, Headers, RECOMP_USER_AGENT,
};
use crate::logger::Logger;

const URL_A: &str = "https://api.github.com/repos/zelda64recomp/zelda64recomp/releases?per_page=30";
const URL_B: &str = "https://tanookistudios.com/decomp-buddy/finds.json";
const HOUR: i64 = 60 * 60 * 1000;

#[derive(Debug, Clone)]
struct Call {
    #[allow(dead_code)]
    url: String,
    headers: IndexMap<String, String>,
}

enum Reply {
    Answer {
        status: u16,
        body: Option<&'static str>,
        headers: Vec<(&'static str, &'static str)>,
    },
    Error(&'static str),
    BrokenBody(&'static str),
}

fn status(status: u16) -> Reply {
    Reply::Answer {
        status,
        body: None,
        headers: vec![],
    }
}

fn answer(status: u16, body: &'static str) -> Reply {
    Reply::Answer {
        status,
        body: Some(body),
        headers: vec![],
    }
}

fn answer_with(
    status: u16,
    body: Option<&'static str>,
    headers: &[(&'static str, &'static str)],
) -> Reply {
    Reply::Answer {
        status,
        body,
        headers: headers.to_vec(),
    }
}

type Calls = Arc<Mutex<Vec<Call>>>;

/// A fetch that answers from a queue and records what it was asked.
fn fake_fetch(replies: Vec<Reply>, calls: Calls) -> Fetch {
    let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
    Arc::new(move |request: FetchRequest| {
        calls.lock().push(Call {
            url: request.url.clone(),
            headers: request.headers.clone(),
        });
        let reply = replies.lock().pop_front();
        async move {
            match reply {
                None => Err(anyhow!("no reply queued")),
                Some(Reply::Error(message)) => Err(anyhow!(message)),
                Some(Reply::BrokenBody(message)) => Ok(FetchResponse {
                    status: 200,
                    url: String::new(),
                    headers: Headers::new(),
                    body: Some(futures::stream::once(async move { Err(anyhow!(message)) }).boxed()),
                }),
                Some(Reply::Answer {
                    status,
                    body,
                    headers,
                }) => {
                    let mut res = if status == 304 || status == 204 {
                        FetchResponse {
                            status,
                            url: String::new(),
                            headers: Headers::new(),
                            body: None,
                        }
                    } else {
                        FetchResponse::from_bytes(status, body.unwrap_or("").as_bytes().to_vec())
                    };
                    for (name, value) in headers {
                        res.headers.append(name, value);
                    }
                    Ok(res)
                }
            }
        }
        .boxed()
    })
}

struct Harness {
    tmp: tempfile::TempDir,
    now: Arc<AtomicI64>,
    calls: Calls,
}

impl Harness {
    fn new() -> Self {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-14T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        Harness {
            tmp: tempfile::Builder::new()
                .prefix("recomp-http-cache-")
                .tempdir()
                .unwrap(),
            now: Arc::new(AtomicI64::new(now)),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn dir(&self) -> &Path {
        self.tmp.path()
    }

    fn now(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }

    fn advance(&self, ms: i64) {
        self.now.fetch_add(ms, Ordering::SeqCst);
    }

    fn deps(&self, replies: Vec<Reply>) -> CachedFetchDeps {
        let now = self.now.clone();
        CachedFetchDeps {
            dir: self.dir().to_path_buf(),
            log: Logger::silent(),
            now: Some(Arc::new(move || now.load(Ordering::SeqCst))),
            fetch: Some(fake_fetch(replies, self.calls.clone())),
            signal: None,
            timeout_ms: None,
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().clone()
    }

    fn file(&self, url: &str, suffix: &str) -> PathBuf {
        self.dir().join(format!("{}{suffix}", cache_key(url)))
    }
}

fn max_age(max_age_ms: i64) -> CachedFetchOptions {
    CachedFetchOptions {
        max_age_ms,
        ..CachedFetchOptions::default()
    }
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The FetchFailed a lookup failed with.
fn fetch_failed(result: anyhow::Result<CachedResult>) -> FetchFailed {
    let err = result.expect_err("the lookup fails");
    err.downcast_ref::<FetchFailed>()
        .unwrap_or_else(|| panic!("not a FetchFailed: {err}"))
        .clone()
}

// --- cached_fetch ---

#[tokio::test]
async fn fetches_caches_and_answers_from_the_cache_while_fresh() {
    let h = Harness::new();
    let first = cached_fetch(
        URL_A,
        &h.deps(vec![answer_with(200, Some("[1]"), &[("etag", "\"abc\"")])]),
        max_age(HOUR),
    )
    .await
    .unwrap();
    assert_eq!(
        first,
        CachedResult {
            body: "[1]".to_string(),
            from: CachedFrom::Network,
            fetched_at: h.now()
        }
    );
    let calls = h.calls();
    assert_eq!(
        calls[0].headers.get("User-Agent").map(String::as_str),
        Some(RECOMP_USER_AGENT)
    );
    assert!(!calls[0].headers.contains_key("If-None-Match"));

    h.advance(HOUR - 1);
    let second = cached_fetch(URL_A, &h.deps(vec![]), max_age(HOUR))
        .await
        .unwrap();
    assert_eq!(
        second,
        CachedResult {
            body: "[1]".to_string(),
            from: CachedFrom::Cache,
            fetched_at: first.fetched_at
        }
    );
    assert_eq!(h.calls().len(), 1);

    assert_eq!(
        names_in(h.dir()),
        vec![
            format!("{}.body", cache_key(URL_A)),
            format!("{}.meta.json", cache_key(URL_A))
        ]
    );
}

#[tokio::test]
async fn revalidates_a_stale_copy_with_its_etag_and_last_modified_and_a_304_refreshes_it() {
    let h = Harness::new();
    let t0 = h.now();
    cached_fetch(
        URL_A,
        &h.deps(vec![answer_with(
            200,
            Some("old"),
            &[
                ("etag", "\"v1\""),
                ("last-modified", "Fri, 13 Nov 2026 10:00:00 GMT"),
            ],
        )]),
        max_age(HOUR),
    )
    .await
    .unwrap();
    h.advance(2 * HOUR);
    let res = cached_fetch(URL_A, &h.deps(vec![status(304)]), max_age(HOUR))
        .await
        .unwrap();
    assert_eq!(
        res,
        CachedResult {
            body: "old".to_string(),
            from: CachedFrom::Revalidated,
            fetched_at: h.now()
        }
    );
    let calls = h.calls();
    assert_eq!(
        calls[1].headers.get("If-None-Match").map(String::as_str),
        Some("\"v1\"")
    );
    assert_eq!(
        calls[1]
            .headers
            .get("If-Modified-Since")
            .map(String::as_str),
        Some("Fri, 13 Nov 2026 10:00:00 GMT")
    );
    // The 304 counts as a fresh confirmation: the next lookup within the hour stays local.
    h.advance(HOUR / 2);
    assert_eq!(
        cached_fetch(URL_A, &h.deps(vec![]), max_age(HOUR))
            .await
            .unwrap()
            .from,
        CachedFrom::Cache
    );
    assert!(t0 < h.now());
}

#[tokio::test]
async fn replaces_the_copy_when_the_host_sends_a_new_one() {
    let h = Harness::new();
    cached_fetch(
        URL_A,
        &h.deps(vec![answer_with(200, Some("v1"), &[("etag", "\"1\"")])]),
        max_age(0),
    )
    .await
    .unwrap();
    let res = cached_fetch(
        URL_A,
        &h.deps(vec![answer_with(200, Some("v2"), &[("etag", "\"2\"")])]),
        max_age(0),
    )
    .await
    .unwrap();
    assert_eq!(res.body, "v2");
    assert_eq!(res.from, CachedFrom::Network);
    let meta: Value =
        serde_json::from_str(&std::fs::read_to_string(h.file(URL_A, ".meta.json")).unwrap())
            .unwrap();
    assert_eq!(meta["url"], URL_A);
    assert_eq!(meta["etag"], "\"2\"");
    assert_eq!(meta["fetchedAt"], h.now());
}

#[tokio::test]
async fn revalidates_a_fresh_copy_when_forced() {
    let h = Harness::new();
    cached_fetch(
        URL_A,
        &h.deps(vec![answer_with(200, Some("x"), &[("etag", "\"e\"")])]),
        max_age(HOUR),
    )
    .await
    .unwrap();
    let res = cached_fetch(
        URL_A,
        &h.deps(vec![status(304)]),
        CachedFetchOptions {
            max_age_ms: HOUR,
            force: Some(true),
            ..CachedFetchOptions::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(res.from, CachedFrom::Revalidated);
    assert_eq!(h.calls().len(), 2);
}

#[tokio::test]
async fn sends_extra_headers() {
    let h = Harness::new();
    cached_fetch(
        URL_A,
        &h.deps(vec![answer(200, "")]),
        CachedFetchOptions {
            max_age_ms: 0,
            headers: Some(IndexMap::from([(
                "Accept".to_string(),
                "application/vnd.github+json".to_string(),
            )])),
            ..CachedFetchOptions::default()
        },
    )
    .await
    .unwrap();
    let calls = h.calls();
    assert_eq!(
        calls[0].headers.get("Accept").map(String::as_str),
        Some("application/vnd.github+json")
    );
    assert_eq!(
        calls[0].headers.get("User-Agent").map(String::as_str),
        Some(RECOMP_USER_AGENT)
    );
}

#[tokio::test]
async fn uses_the_cached_copy_of_any_age_when_the_host_cannot_be_reached() {
    let h = Harness::new();
    let t0 = h.now();
    cached_fetch(URL_B, &h.deps(vec![answer(200, "catalog")]), max_age(HOUR))
        .await
        .unwrap();
    h.advance(30 * 24 * HOUR);
    let res = cached_fetch(
        URL_B,
        &h.deps(vec![Reply::Error("ECONNRESET")]),
        max_age(HOUR),
    )
    .await
    .unwrap();
    assert_eq!(
        res,
        CachedResult {
            body: "catalog".to_string(),
            from: CachedFrom::Offline,
            fetched_at: t0
        }
    );
}

#[tokio::test]
async fn uses_the_cached_copy_when_the_host_answers_with_an_error() {
    let h = Harness::new();
    cached_fetch(URL_B, &h.deps(vec![answer(200, "catalog")]), max_age(0))
        .await
        .unwrap();
    let res = cached_fetch(URL_B, &h.deps(vec![answer(502, "bad gateway")]), max_age(0))
        .await
        .unwrap();
    assert_eq!(res.from, CachedFrom::Offline);
    assert_eq!(res.body, "catalog");
}

#[tokio::test]
async fn throws_fetch_failed_when_the_host_fails_and_nothing_is_cached() {
    let h = Harness::new();
    let err = fetch_failed(
        cached_fetch(
            URL_B,
            &h.deps(vec![Reply::Error("getaddrinfo ENOTFOUND")]),
            max_age(0),
        )
        .await,
    );
    assert_eq!(
        err.message,
        "tanookistudios.com could not be reached: getaddrinfo ENOTFOUND"
    );
    assert_eq!(err.to_string(), err.message);
    assert_eq!(err.status, None);
    assert!(!err.rate_limited);

    let http = fetch_failed(cached_fetch(URL_B, &h.deps(vec![status(500)]), max_age(0)).await);
    assert_eq!(http.message, "tanookistudios.com answered HTTP 500");
    assert_eq!(http.status, Some(500));
}

#[tokio::test]
async fn recognizes_githubs_rate_limit() {
    let h = Harness::new();
    let err = fetch_failed(
        cached_fetch(
            URL_A,
            &h.deps(vec![answer_with(
                403,
                None,
                &[("x-ratelimit-remaining", "0")],
            )]),
            max_age(0),
        )
        .await,
    );
    assert!(err.rate_limited);
    assert!(Regex::new("GitHub's limit").unwrap().is_match(&err.message));

    let forbidden = fetch_failed(cached_fetch(URL_A, &h.deps(vec![status(403)]), max_age(0)).await);
    assert!(!forbidden.rate_limited);

    let other = fetch_failed(cached_fetch(URL_B, &h.deps(vec![status(429)]), max_age(0)).await);
    assert!(other.rate_limited);
    assert_eq!(
        other.message,
        "tanookistudios.com is turning away requests for now; try again later"
    );
}

#[tokio::test]
async fn caches_a_404_as_an_empty_body_a_repo_without_a_readme() {
    let h = Harness::new();
    let res = cached_fetch(
        URL_A,
        &h.deps(vec![answer(404, "Not Found")]),
        max_age(HOUR),
    )
    .await
    .unwrap();
    assert_eq!(
        res,
        CachedResult {
            body: String::new(),
            from: CachedFrom::Network,
            fetched_at: h.now()
        }
    );
    assert_eq!(
        cached_fetch(URL_A, &h.deps(vec![]), max_age(HOUR))
            .await
            .unwrap()
            .body,
        ""
    );
}

#[tokio::test]
async fn treats_a_404_as_a_failure_when_asked_keeping_the_cached_copy() {
    let h = Harness::new();
    let not_found_is_error = || CachedFetchOptions {
        max_age_ms: 0,
        not_found_is_error: Some(true),
        ..CachedFetchOptions::default()
    };
    cached_fetch(URL_B, &h.deps(vec![answer(200, "catalog")]), max_age(0))
        .await
        .unwrap();
    let res = cached_fetch(URL_B, &h.deps(vec![status(404)]), not_found_is_error())
        .await
        .unwrap();
    assert_eq!(res.body, "catalog");
    assert_eq!(res.from, CachedFrom::Offline);
    assert_eq!(
        std::fs::read_to_string(h.file(URL_B, ".body")).unwrap(),
        "catalog"
    );

    std::fs::remove_file(h.file(URL_B, ".body")).unwrap();
    let err =
        fetch_failed(cached_fetch(URL_B, &h.deps(vec![status(404)]), not_found_is_error()).await);
    assert_eq!(err.status, Some(404));
}

#[tokio::test]
async fn falls_back_to_the_cache_when_the_body_breaks_off_mid_download() {
    let h = Harness::new();
    cached_fetch(URL_B, &h.deps(vec![answer(200, "catalog")]), max_age(0))
        .await
        .unwrap();
    let res = cached_fetch(
        URL_B,
        &h.deps(vec![Reply::BrokenBody("terminated")]),
        max_age(0),
    )
    .await
    .unwrap();
    assert_eq!(res.body, "catalog");
    assert_eq!(res.from, CachedFrom::Offline);

    std::fs::remove_file(h.file(URL_B, ".body")).unwrap();
    fetch_failed(
        cached_fetch(
            URL_B,
            &h.deps(vec![Reply::BrokenBody("terminated")]),
            max_age(0),
        )
        .await,
    );
}

#[tokio::test]
async fn passes_a_caller_abort_through_instead_of_falling_back() {
    let h = Harness::new();
    cached_fetch(URL_B, &h.deps(vec![answer(200, "catalog")]), max_age(0))
        .await
        .unwrap();
    let signal = CancellationToken::new();
    signal.cancel();
    let mut deps = h.deps(vec![Reply::Error("aborted")]);
    deps.signal = Some(signal);
    let err = cached_fetch(URL_B, &deps, max_age(0))
        .await
        .expect_err("the abort is passed on");
    // The fetch's own error, not a FetchFailed and not the cached copy.
    assert!(err.downcast_ref::<FetchFailed>().is_none());
    assert_eq!(err.to_string(), "aborted");
}

#[tokio::test]
async fn ignores_a_corrupt_cache_entry() {
    let h = Harness::new();
    std::fs::write(h.file(URL_B, ".meta.json"), "{not json").unwrap();
    std::fs::write(h.file(URL_B, ".body"), "stale").unwrap();
    let res = cached_fetch(URL_B, &h.deps(vec![answer(200, "new")]), max_age(HOUR))
        .await
        .unwrap();
    assert_eq!(res.body, "new");
    assert_eq!(res.from, CachedFrom::Network);
}

#[tokio::test]
async fn keeps_two_urls_apart_and_leaves_no_temp_files_behind() {
    let h = Harness::new();
    let (deps_1, deps_2, deps_3) = (
        h.deps(vec![answer(200, "a")]),
        h.deps(vec![answer(200, "a")]),
        h.deps(vec![answer(200, "b")]),
    );
    let (one, two, three) = tokio::join!(
        cached_fetch(URL_A, &deps_1, max_age(HOUR)),
        cached_fetch(URL_A, &deps_2, max_age(HOUR)),
        cached_fetch(URL_B, &deps_3, max_age(HOUR))
    );
    one.unwrap();
    two.unwrap();
    three.unwrap();
    assert_eq!(
        cached_fetch(URL_A, &h.deps(vec![]), max_age(HOUR))
            .await
            .unwrap()
            .body,
        "a"
    );
    assert_eq!(
        cached_fetch(URL_B, &h.deps(vec![]), max_age(HOUR))
            .await
            .unwrap()
            .body,
        "b"
    );
    let left: Vec<String> = names_in(h.dir())
        .into_iter()
        .filter(|f| f.ends_with(".tmp"))
        .collect();
    assert_eq!(left, Vec::<String>::new());
}

#[tokio::test]
async fn makes_the_cache_folder_on_first_write() {
    let h = Harness::new();
    let nested = h.dir().join("a").join("b");
    let mut deps = h.deps(vec![answer(200, "x")]);
    deps.dir = nested.clone();
    cached_fetch(URL_A, &deps, max_age(HOUR)).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(nested.join(format!("{}.body", cache_key(URL_A)))).unwrap(),
        "x"
    );
}

// --- cache_key ---

#[test]
fn is_stable_short_and_differs_per_url() {
    assert_eq!(cache_key(URL_A), cache_key(URL_A));
    assert!(Regex::new("^[0-9a-f]{20}$")
        .unwrap()
        .is_match(&cache_key(URL_A)));
    assert_ne!(cache_key(URL_A), cache_key(URL_B));
}
