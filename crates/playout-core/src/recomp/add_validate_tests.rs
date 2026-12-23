// Checking a repository before it is added (the browser's Add → Check), against a fake GitHub: no network.

use std::sync::Arc;

use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::recomp::{RecompHost, RecompRepoCheck, RecompRepoConsole, RecompRepoRefusal};
use serde_json::{json, Value};

use super::add_validate::{check_recomp_repo, guess_game, FetchReleasesFn, RepoCheckDeps};
use super::assets::ReleaseAsset;
use super::http_cache::{CachedFetchDeps, Fetch, FetchFailed, FetchRequest, FetchResponse};
use super::releases::{GhRelease, RepoNotFound};
use crate::logger::Logger;

fn cache() -> CachedFetchDeps {
    CachedFetchDeps {
        dir: std::env::temp_dir().join("playout-never-written"),
        fetch: None,
        log: Logger::silent(),
        signal: None,
        now: None,
        timeout_ms: None,
    }
}

/// A `Response` as the fake GitHub gives it: one is made anew for every request (its body is read once).
#[derive(Clone)]
struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Answer {
    fn response(&self) -> FetchResponse {
        let mut res = FetchResponse::from_bytes(self.status, self.body.clone());
        for (name, value) in &self.headers {
            res = res.with_header(name, value);
        }
        res
    }
}

fn json_response(body: Value, status: u16, headers: &[(&str, &str)]) -> Answer {
    let mut all = vec![("Content-Type".to_string(), "application/json".to_string())];
    for (name, value) in headers {
        all.push((name.to_string(), value.to_string()));
    }
    Answer {
        status,
        headers: all,
        body: body.to_string(),
    }
}

fn repo_info(over: Value) -> Value {
    let mut info = json!({
        "full_name": "Zelda64Recomp/Zelda64Recomp",
        "private": false,
        "visibility": "public",
        "disabled": false,
        "archived": false,
        "fork": false,
        "description": "Static recompilation of Majora’s Mask for PC.",
        "stargazers_count": 5100,
        "license": { "spdx_id": "GPL-3.0" }
    });
    if let (Some(info), Some(over)) = (info.as_object_mut(), over.as_object()) {
        for (key, value) in over {
            info.insert(key.clone(), value.clone());
        }
    }
    info
}

fn release(tag: &str, assets: &[&str]) -> GhRelease {
    GhRelease {
        tag_name: tag.to_string(),
        name: Some(tag.to_string()),
        published_at: Some("2026-11-01T00:00:00Z".to_string()),
        prerelease: false,
        draft: false,
        body: Some(String::new()),
        html_url: format!("https://github.com/x/y/releases/tag/{tag}"),
        assets: assets
            .iter()
            .map(|name| ReleaseAsset {
                name: name.to_string(),
                size: 30_000_000,
                browser_download_url: format!(
                    "https://github.com/x/y/releases/download/{tag}/{name}"
                ),
                digest: None,
            })
            .collect(),
    }
}

type ReleasesAnswer = Arc<dyn Fn() -> anyhow::Result<Vec<GhRelease>> + Send + Sync>;

#[derive(Default)]
struct CheckOptions {
    info: Option<Answer>,
    releases: Option<ReleasesAnswer>,
    listed: Option<Arc<dyn Fn(&str) -> Option<String> + Send + Sync>>,
}

fn with_info(info: Answer) -> CheckOptions {
    CheckOptions {
        info: Some(info),
        ..CheckOptions::default()
    }
}

fn with_releases(
    answer: impl Fn() -> anyhow::Result<Vec<GhRelease>> + Send + Sync + 'static,
) -> CheckOptions {
    CheckOptions {
        releases: Some(Arc::new(answer)),
        ..CheckOptions::default()
    }
}

fn releases_fn<F>(f: F) -> FetchReleasesFn
where
    F: for<'a> Fn(
            RecompHost,
            &'a str,
            &'a CachedFetchDeps,
        ) -> BoxFuture<'a, anyhow::Result<Vec<GhRelease>>>
        + Send
        + Sync
        + 'static,
{
    Arc::new(f)
}

async fn check(input: &str, opts: CheckOptions) -> (RecompRepoCheck, Vec<String>) {
    let urls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let info = opts
        .info
        .unwrap_or_else(|| json_response(repo_info(json!({})), 200, &[]));
    let fetch: Fetch = {
        let urls = urls.clone();
        Arc::new(move |request: FetchRequest| {
            urls.lock().push(request.url);
            let res = info.response();
            async move { Ok(res) }.boxed()
        })
    };
    let answer: ReleasesAnswer = opts.releases.unwrap_or_else(|| {
        Arc::new(|| {
            Ok(vec![release(
                "v1.4.0",
                &["Zelda64Recompiled-v1.4.0-Windows.zip"],
            )])
        })
    });
    let fetch_releases = {
        let urls = urls.clone();
        releases_fn(move |_host, repo, _cache| {
            urls.lock().push(format!("releases:{repo}"));
            let answer = answer();
            async move { answer }.boxed()
        })
    };
    let deps = RepoCheckDeps {
        cache: cache(),
        fetch: Some(fetch),
        fetch_releases: Some(fetch_releases),
        listed: opts.listed.unwrap_or_else(|| Arc::new(|_: &str| None)),
        now: None,
    };
    let result = check_recomp_repo(input, &deps).await;
    let urls = urls.lock().clone();
    (result, urls)
}

fn reason_of(result: &RecompRepoCheck) -> Option<RecompRepoRefusal> {
    match result {
        RecompRepoCheck::Refused(refused) => Some(refused.reason),
        RecompRepoCheck::Ok(_) => None,
    }
}

// checkRecompRepo

#[tokio::test]
async fn takes_a_public_repository_with_a_windows_download_under_the_name_github_spells_it_with() {
    let (result, urls) = check(
        "github.com/zelda64recomp/zelda64recomp/releases",
        CheckOptions::default(),
    )
    .await;
    let RecompRepoCheck::Ok(ok) = &result else {
        panic!("not ok: {result:?}");
    };
    assert_eq!(ok.id, "github:zelda64recomp/zelda64recomp");
    assert_eq!(ok.repo, "Zelda64Recomp/Zelda64Recomp");
    assert_eq!(
        ok.repo_url,
        "https://github.com/Zelda64Recomp/Zelda64Recomp"
    );
    assert_eq!(ok.stars, Some(5100));
    assert_eq!(ok.license.as_deref(), Some("GPL-3.0"));
    assert!(!ok.archived);
    assert!(!ok.fork);
    assert_eq!(ok.tag, "v1.4.0");
    assert_eq!(ok.asset.name, "Zelda64Recompiled-v1.4.0-Windows.zip");
    assert_eq!(ok.asset.size, 30_000_000);
    assert_eq!(ok.game, "Zelda64");
    assert_eq!(
        ok.consoles.last(),
        Some(&RecompRepoConsole {
            id: "other".into(),
            name: "Other".into()
        })
    );
    assert_eq!(
        urls,
        vec![
            "https://api.github.com/repos/zelda64recomp/zelda64recomp",
            "releases:Zelda64Recomp/Zelda64Recomp"
        ]
    );
}

#[tokio::test]
async fn warns_about_forks_and_archived_repositories_and_still_takes_them() {
    let (result, _) = check(
        "a/b",
        with_info(json_response(
            repo_info(json!({ "archived": true, "fork": true })),
            200,
            &[],
        )),
    )
    .await;
    let RecompRepoCheck::Ok(ok) = &result else {
        panic!("not ok: {result:?}");
    };
    assert!(ok.archived);
    assert!(ok.fork);
}

#[tokio::test]
async fn refuses_links_it_cannot_use_without_asking_github() {
    for (input, reason) in [
        ("https://gitlab.com/a/b", RecompRepoRefusal::NotGithub),
        ("not a link", RecompRepoRefusal::BadUrl),
        ("https://github.com/a", RecompRepoRefusal::BadUrl),
    ] {
        let (result, urls) = check(input, CheckOptions::default()).await;
        assert_eq!(reason_of(&result), Some(reason), "{input}");
        assert!(urls.is_empty(), "{input}");
    }
}

#[tokio::test]
async fn refuses_missing_private_and_disabled_repositories_as_not_found() {
    for info in [
        json_response(json!({ "message": "Not Found" }), 404, &[]),
        json_response(
            repo_info(json!({ "private": true, "visibility": "private" })),
            200,
            &[],
        ),
        json_response(repo_info(json!({ "disabled": true })), 200, &[]),
    ] {
        let (result, _) = check("a/b", with_info(info)).await;
        assert_eq!(reason_of(&result), Some(RecompRepoRefusal::NotFound));
    }
    let (gone, _) = check(
        "a/b",
        with_releases(|| Err(RepoNotFound::new(RecompHost::Github, "a/b").into())),
    )
    .await;
    assert_eq!(reason_of(&gone), Some(RecompRepoRefusal::NotFound));
}

#[tokio::test]
async fn says_when_github_limited_the_checks_with_the_time_it_opens_again() {
    // Date.UTC(2026, 10, 27, 14, 5) / 1000
    let reset = chrono::NaiveDate::from_ymd_opt(2026, 11, 27)
        .and_then(|d| d.and_hms_opt(14, 5, 0))
        .expect("a date")
        .and_utc()
        .timestamp();
    let limited = json_response(
        json!({ "message": "API rate limit exceeded" }),
        403,
        &[
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", &reset.to_string()),
        ],
    );
    let (result, _) = check("a/b", with_info(limited)).await;
    assert_eq!(reason_of(&result), Some(RecompRepoRefusal::RateLimited));
    let (via_releases, _) = check(
        "a/b",
        with_releases(|| Err(FetchFailed::new("limited", Some(403), true).into())),
    )
    .await;
    assert_eq!(
        reason_of(&via_releases),
        Some(RecompRepoRefusal::RateLimited)
    );
}

#[tokio::test]
async fn refuses_a_repository_without_releases_or_without_a_windows_download() {
    let (none, _) = check("a/b", with_releases(|| Ok(vec![]))).await;
    assert_eq!(reason_of(&none), Some(RecompRepoRefusal::NoReleases));
    let (draft, _) = check(
        "a/b",
        with_releases(|| {
            Ok(vec![GhRelease {
                draft: true,
                ..release("v1", &["x.zip"])
            }])
        }),
    )
    .await;
    assert_eq!(reason_of(&draft), Some(RecompRepoRefusal::NoReleases));
    let (no_windows, _) = check(
        "a/b",
        with_releases(|| {
            Ok(vec![release(
                "v1",
                &["game-linux-x64.tar.gz", "game-macos.dmg"],
            )])
        }),
    )
    .await;
    assert_eq!(reason_of(&no_windows), Some(RecompRepoRefusal::NoWindows));
}

#[tokio::test]
async fn says_a_listed_repository_is_listed_with_the_recompilation_to_show() {
    let (result, urls) = check(
        "a/b",
        CheckOptions {
            listed: Some(Arc::new(|id: &str| {
                (id == "github:zelda64recomp/zelda64recomp")
                    .then(|| "github:zelda64recomp/zelda64recomp#mm".to_string())
            })),
            ..CheckOptions::default()
        },
    )
    .await;
    let RecompRepoCheck::Refused(refused) = &result else {
        panic!("not refused: {result:?}");
    };
    assert_eq!(refused.reason, RecompRepoRefusal::AlreadyListed);
    assert_eq!(
        refused.existing_id.as_deref(),
        Some("github:zelda64recomp/zelda64recomp#mm")
    );
    // Its releases were not asked for.
    assert_eq!(urls.len(), 1);
}

// guessGame

#[test]
fn splits_a_repository_name_into_the_game_it_is_probably_of() {
    assert_eq!(guess_game("Zelda64Recomp"), "Zelda64");
    assert_eq!(guess_game("sm64-port"), "Sm64");
    assert_eq!(guess_game("perfect_dark-decomp"), "Perfect dark");
    assert_eq!(guess_game("recomp"), "Recomp");
}
