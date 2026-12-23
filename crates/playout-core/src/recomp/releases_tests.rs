use std::sync::Arc;

use anyhow::anyhow;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::json;
use tempfile::TempDir;

use playout_shared::recomp::{RecompHost, RecompRelease, RecompReleaseAsset};

use super::assets::{AssetHint, ReleaseAsset};
use super::http_cache::{CachedFetchDeps, Fetch, FetchRequest, FetchResponse};
use super::releases::{
    fetch_readme, fetch_releases, is_newer, is_republished, latest_release, newest_release,
    pin_for, replaces_side_piece, sha256_from_digest, to_recomp_release, version_key,
    FetchReleasesOptions, GhRelease, InstalledRelease, LatestReleaseOptions, RepoNotFound,
};
use crate::logger::Logger;

const HEX: &str = "d02b95f1cf5e4d44d6587fa6136c6db521f61aa41ba8700c05f91bea8b0a26d0";

fn rel(tag: &str, published_at: Option<&str>, assets: &[&str]) -> GhRelease {
    GhRelease {
        tag_name: tag.to_string(),
        name: Some(tag.to_string()),
        published_at: published_at.map(str::to_string),
        prerelease: false,
        draft: false,
        body: Some(format!("notes for {tag}")),
        html_url: format!("https://github.com/o/r/releases/tag/{tag}"),
        assets: assets
            .iter()
            .map(|name| ReleaseAsset {
                name: name.to_string(),
                size: 10,
                browser_download_url: format!(
                    "https://github.com/o/r/releases/download/{tag}/{name}"
                ),
                digest: Some(format!("sha256:{}", HEX.to_uppercase())),
            })
            .collect(),
    }
}

#[derive(Debug, Clone)]
struct Call {
    url: String,
    headers: IndexMap<String, String>,
}

type Calls = Arc<Mutex<Vec<Call>>>;

/// A cache folder of its own and the record of what the fake fetch was asked.
struct Fixture {
    dir: TempDir,
    calls: Calls,
}

impl Fixture {
    fn new() -> Self {
        Fixture {
            dir: tempfile::Builder::new()
                .prefix("recomp-releases-")
                .tempdir()
                .expect("a temp dir"),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn deps(
        &self,
        respond: impl Fn(&str) -> anyhow::Result<FetchResponse> + Send + Sync + 'static,
    ) -> CachedFetchDeps {
        let calls = self.calls.clone();
        let fetch: Fetch = Arc::new(move |request: FetchRequest| {
            calls.lock().push(Call {
                url: request.url.clone(),
                headers: request.headers.clone(),
            });
            let answer = respond(&request.url);
            async move { answer }.boxed()
        });
        let mut deps = CachedFetchDeps::new(self.dir.path(), Logger::silent());
        deps.fetch = Some(fetch);
        deps
    }

    fn call(&self, i: usize) -> Call {
        self.calls.lock()[i].clone()
    }

    fn count(&self) -> usize {
        self.calls.lock().len()
    }
}

fn response(status: u16, body: impl Into<String>) -> anyhow::Result<FetchResponse> {
    Ok(FetchResponse::from_bytes(status, body.into()))
}

fn no_opts() -> FetchReleasesOptions {
    FetchReleasesOptions::default()
}

// ---------------------------------------------------------------------------------------------------------------
// fetchReleases

#[tokio::test]
async fn reads_github_release_lists_and_caches_them() {
    let fx = Fixture::new();
    let body = serde_json::to_string(&json!([
        rel(
            "v1.2.2",
            Some("2025-08-27T00:58:35Z"),
            &["Zelda64Recompiled-v1.2.2-Windows.zip"]
        ),
        { "junk": true }
    ]))
    .expect("json");
    let d = fx.deps(move |_| response(200, body.clone()));
    let list = fetch_releases(
        RecompHost::Github,
        "Zelda64Recomp/Zelda64Recomp",
        &d,
        no_opts(),
    )
    .await
    .expect("releases");
    assert_eq!(list.len(), 1);
    assert_eq!(
        list[0].assets[0].name,
        "Zelda64Recompiled-v1.2.2-Windows.zip"
    );
    assert_eq!(
        fx.call(0).url,
        "https://api.github.com/repos/Zelda64Recomp/Zelda64Recomp/releases?per_page=30"
    );
    assert_eq!(
        fx.call(0).headers.get("Accept").map(String::as_str),
        Some("application/vnd.github+json")
    );
    // Fresh in the cache: no second request.
    fetch_releases(
        RecompHost::Github,
        "Zelda64Recomp/Zelda64Recomp",
        &d,
        no_opts(),
    )
    .await
    .expect("releases");
    assert_eq!(fx.count(), 1);
}

#[tokio::test]
async fn maps_gitlab_releases() {
    let fx = Fixture::new();
    let body = serde_json::to_string(&json!([
        {
            "tag_name": "v2.0",
            "name": "Two",
            "released_at": "2026-01-02T00:00:00Z",
            "description": "gitlab notes",
            "upcoming_release": false,
            "_links": { "self": "https://gitlab.com/g/p/-/releases/v2.0" },
            "assets": {
                "sources": [{ "format": "zip", "url": "https://gitlab.com/g/p/-/archive/v2.0/p-v2.0.zip" }],
                "links": [
                    {
                        "name": "Game-windows.zip",
                        "url": "https://gitlab.com/g/p/-/package_files/1/download",
                        "direct_asset_url": "https://gitlab.com/g/p/-/releases/v2.0/downloads/Game-windows.zip"
                    }
                ]
            }
        },
        { "tag_name": "v3.0", "upcoming_release": true, "assets": { "links": [] } }
    ]))
    .expect("json");
    let list = fetch_releases(
        RecompHost::Gitlab,
        "g/p",
        &fx.deps(move |_| response(200, body.clone())),
        no_opts(),
    )
    .await
    .expect("releases");
    assert_eq!(
        fx.call(0).url,
        "https://gitlab.com/api/v4/projects/g%2Fp/releases?per_page=30"
    );
    assert_eq!(
        list[0],
        GhRelease {
            tag_name: "v2.0".to_string(),
            name: Some("Two".to_string()),
            published_at: Some("2026-01-02T00:00:00Z".to_string()),
            prerelease: false,
            draft: false,
            body: Some("gitlab notes".to_string()),
            html_url: "https://gitlab.com/g/p/-/releases/v2.0".to_string(),
            assets: vec![ReleaseAsset {
                name: "Game-windows.zip".to_string(),
                size: 0,
                browser_download_url:
                    "https://gitlab.com/g/p/-/releases/v2.0/downloads/Game-windows.zip".to_string(),
                digest: None,
            }],
        }
    );
    assert!(list[1].draft);
}

#[tokio::test]
async fn reads_codeberg_forgejo_releases() {
    let fx = Fixture::new();
    let body = serde_json::to_string(&json!([rel(
        "1.0",
        Some("2026-01-01T00:00:00Z"),
        &["Game-win64.zip"]
    )]))
    .expect("json");
    let list = fetch_releases(
        RecompHost::Codeberg,
        "o/r",
        &fx.deps(move |_| response(200, body.clone())),
        no_opts(),
    )
    .await
    .expect("releases");
    assert_eq!(
        fx.call(0).url,
        "https://codeberg.org/api/v1/repos/o/r/releases?limit=30"
    );
    assert_eq!(list[0].tag_name, "1.0");
}

#[tokio::test]
async fn says_a_repository_is_gone_on_a_404_also_when_cached_and_fails_when_nothing_is_cached() {
    let fx = Fixture::new();
    let gone = fx.deps(|_| response(404, ""));
    let err = fetch_releases(RecompHost::Github, "o/gone", &gone, no_opts())
        .await
        .expect_err("gone");
    assert_eq!(
        err.downcast_ref::<RepoNotFound>(),
        Some(&RepoNotFound::new(RecompHost::Github, "o/gone"))
    );
    let err = fetch_releases(RecompHost::Github, "o/gone", &gone, no_opts())
        .await
        .expect_err("gone");
    assert!(err
        .to_string()
        .contains("o/gone was not found on GitHub (removed, renamed or made private)"));
    assert_eq!(fx.count(), 1); // the 404 was cached
    assert_eq!(
        fetch_releases(
            RecompHost::Github,
            "o/empty",
            &fx.deps(|_| response(200, "[]")),
            no_opts()
        )
        .await
        .expect("releases"),
        vec![]
    );
    assert!(fetch_releases(
        RecompHost::Github,
        "o/down",
        &fx.deps(|_| response(500, "")),
        no_opts()
    )
    .await
    .is_err());
}

// ---------------------------------------------------------------------------------------------------------------
// latestRelease / isNewer

fn list() -> Vec<GhRelease> {
    vec![
        GhRelease {
            prerelease: true,
            ..rel(
                "v1.3.0-beta1",
                Some("2026-03-01T00:00:00Z"),
                &["Game-v1.3.0-beta1-Windows.zip"],
            )
        },
        rel(
            "v1.2.2",
            Some("2026-02-01T00:00:00Z"),
            &["Game-v1.2.2-Linux.zip"],
        ),
        rel(
            "v1.2.1",
            Some("2026-01-15T00:00:00Z"),
            &["Game-v1.2.1-Windows.zip"],
        ),
        rel(
            "v1.2.0",
            Some("2026-01-01T00:00:00Z"),
            &["Game-v1.2.0-Windows.zip"],
        ),
        GhRelease {
            draft: true,
            ..rel(
                "v1.1.0",
                Some("2025-12-01T00:00:00Z"),
                &["Game-v1.1.0-Windows.zip"],
            )
        },
    ]
}

fn hint() -> AssetHint {
    AssetHint {
        pattern: Some("Game-*-Windows.zip".to_string()),
        ..AssetHint::default()
    }
}

fn no_pattern() -> AssetHint {
    AssetHint {
        pattern: None,
        ..AssetHint::default()
    }
}

/// `latestRelease(list, installedTag, hint)?.tag_name`.
fn latest_tag(
    releases: &[GhRelease],
    installed_tag: Option<&str>,
    hint: &AssetHint,
) -> Option<String> {
    latest_release(
        releases,
        installed_tag,
        hint,
        LatestReleaseOptions::default(),
    )
    .map(|r| r.tag_name.clone())
}

fn newest_tag(releases: &[GhRelease], hint: &AssetHint) -> Option<String> {
    newest_release(releases, hint).map(|r| r.tag_name.clone())
}

#[test]
fn offers_the_newest_stable_release_with_a_windows_build() {
    let list = list();
    let hint = hint();
    assert_eq!(latest_tag(&list, None, &hint).as_deref(), Some("v1.2.1"));
    assert_eq!(
        latest_tag(&list, Some("v1.2.0"), &hint).as_deref(),
        Some("v1.2.1")
    );
    assert_eq!(
        latest_tag(&list, Some("1.2.1"), &hint).as_deref(),
        Some("v1.2.1")
    );
}

#[test]
fn newest_release_pin_for_the_newest_installable_release_and_the_pin_a_chosen_release_leaves() {
    let list = list();
    let hint = hint();
    assert_eq!(newest_tag(&list, &hint).as_deref(), Some("v1.2.1"));
    // Only pre-releases have a Windows build: the newest pre-release.
    let pre_only = vec![
        list[0].clone(),
        rel(
            "v1.2.2",
            Some("2026-02-01T00:00:00Z"),
            &["Game-v1.2.2-Linux.zip"],
        ),
    ];
    assert_eq!(
        newest_tag(&pre_only, &hint).as_deref(),
        Some("v1.3.0-beta1")
    );
    assert_eq!(newest_tag(&[list[1].clone()], &hint), None);
    // Older than the newest: kept. The newest, or a pre-release newer than it: follows updates again.
    assert_eq!(pin_for(&list, "v1.2.0", &hint).as_deref(), Some("v1.2.0"));
    assert_eq!(pin_for(&list, "v1.2.1", &hint), None);
    assert_eq!(pin_for(&list, "v1.3.0-beta1", &hint), None);
    assert_eq!(pin_for(&[list[1].clone()], "v1.2.2", &hint), None);
}

#[test]
fn offers_pre_releases_to_a_player_on_a_pre_release() {
    let mut with_older_pre = list();
    with_older_pre.push(GhRelease {
        prerelease: true,
        ..rel(
            "v1.0.0-rc1",
            Some("2025-01-01T00:00:00Z"),
            &["Game-v1.0.0-rc1-Windows.zip"],
        )
    });
    assert_eq!(
        latest_tag(&with_older_pre, Some("v1.0.0-rc1"), &hint()).as_deref(),
        Some("v1.3.0-beta1")
    );
}

#[test]
fn never_offers_something_older_than_the_installed_release() {
    let list = list();
    let hint = hint();
    // On a pre-release that has no Windows build any more: the older stable releases are not offered.
    let mut pre_gone = vec![GhRelease {
        prerelease: true,
        ..rel(
            "v1.3.0-beta1",
            Some("2026-03-01T00:00:00Z"),
            &["Game-v1.3.0-beta1-Linux.zip"],
        )
    }];
    pre_gone.extend(list[1..].iter().cloned());
    assert_eq!(latest_tag(&pre_gone, Some("v1.3.0-beta1"), &hint), None);
    let only_old = vec![list[3].clone()];
    assert_eq!(latest_tag(&only_old, Some("v2.0.0"), &hint), None);
}

#[test]
fn ignores_test_uploads() {
    let mut tests = vec![GhRelease {
        name: Some("Test build only".to_string()),
        ..rel("v9", Some("2027-01-01T00:00:00Z"), &["Game-v9-Windows.zip"])
    }];
    tests.extend(list());
    assert_eq!(latest_tag(&tests, None, &hint()).as_deref(), Some("v1.2.1"));
}

#[test]
fn compares_by_date_list_order_then_version_numbers() {
    let list = list();
    assert!(is_newer("v1.2.1", "v1.2.0", &list));
    assert!(!is_newer("v1.2.0", "v1.2.1", &list));
    assert!(!is_newer("V1.2.0", "v1.2.0", &list));
    let undated = vec![rel("b", None, &[]), rel("a", None, &[])];
    assert!(is_newer("b", "a", &undated));
    assert!(!is_newer("a", "b", &undated));
    // Installed tag no longer listed: version numbers decide.
    assert!(is_newer("v1.2.1", "v1.0.9", &list));
    assert!(!is_newer("v1.2.1", "v1.10.0", &list));
    assert!(is_newer("1.0.0", "1.0.0-rc2", &[]));
    assert!(!is_newer("nightly", "stable", &[]));
}

#[test]
fn never_offers_a_backport_published_after_a_higher_version() {
    let hint = hint();
    let backport = vec![
        rel(
            "v1.9.5",
            Some("2026-02-01T00:00:00Z"),
            &["Game-v1.9.5-Windows.zip"],
        ),
        rel(
            "v2.0.0",
            Some("2026-01-01T00:00:00Z"),
            &["Game-v2.0.0-Windows.zip"],
        ),
    ];
    assert!(!is_newer("v1.9.5", "v2.0.0", &backport));
    assert!(is_newer("v2.0.0", "v1.9.5", &backport));
    assert_eq!(
        latest_tag(&backport, None, &hint).as_deref(),
        Some("v2.0.0")
    );
    assert_eq!(
        latest_tag(&backport, Some("v2.0.0"), &hint).as_deref(),
        Some("v2.0.0")
    );
    // Tags numbered differently ("geometrywars3-v1" / "splitsecond-v2") still go by date.
    let mixed = vec![
        rel(
            "splitsecond-v1",
            Some("2026-02-01T00:00:00Z"),
            &["Game-a-Windows.zip"],
        ),
        rel(
            "geometrywars3-v2",
            Some("2026-01-01T00:00:00Z"),
            &["Game-b-Windows.zip"],
        ),
    ];
    assert!(is_newer("splitsecond-v1", "geometrywars3-v2", &mixed));
}

#[test]
fn tells_a_rolling_tag_published_again_from_the_installed_build() {
    let hint = hint();
    let nightly = |at: &str, size: u64, digest: &str| -> GhRelease {
        GhRelease {
            assets: vec![ReleaseAsset {
                name: "Game-nightly-Windows.zip".to_string(),
                size,
                browser_download_url: "https://github.com/o/r/releases/download/nightly/x.zip"
                    .to_string(),
                digest: Some(format!("sha256:{digest}")),
            }],
            ..rel("nightly", Some(at), &["Game-nightly-Windows.zip"])
        }
    };
    let installed = InstalledRelease {
        tag: "nightly".to_string(),
        asset: Some("Game-nightly-Windows.zip".to_string()),
        download_bytes: Some(10),
        sha256: Some(HEX.to_string()),
        published_at: Some("2026-01-01T00:00:00Z".to_string()),
    };
    assert!(!is_republished(
        &nightly("2026-01-01T00:00:00Z", 10, HEX),
        &installed,
        &hint
    ));
    assert!(is_republished(
        &nightly("2026-02-01T00:00:00Z", 10, HEX),
        &installed,
        &hint
    ));
    assert!(!is_republished(
        &rel("v1", Some("2027-01-01T00:00:00Z"), &[]),
        &installed,
        &hint
    ));
    // An older record without a publish date: the same file by checksum, else size.
    let old = InstalledRelease {
        published_at: None,
        ..installed.clone()
    };
    assert!(!is_republished(
        &nightly("2026-02-01T00:00:00Z", 10, HEX),
        &old,
        &hint
    ));
    assert!(is_republished(
        &nightly("2026-02-01T00:00:00Z", 10, &"a".repeat(64)),
        &old,
        &hint
    ));
    assert!(is_republished(
        &nightly("2026-02-01T00:00:00Z", 11, ""),
        &InstalledRelease {
            sha256: Some(String::new()),
            ..old.clone()
        },
        &hint
    ));
    assert!(!is_newer(
        "nightly",
        "nightly",
        &[nightly("2026-02-01T00:00:00Z", 10, HEX)]
    ));
}

#[test]
fn builds_version_keys() {
    assert_eq!(
        version_key("v1.2.3"),
        Some(vec![1.0, 2.0, 3.0, 0.0, 1.0, 0.0])
    );
    assert_eq!(
        version_key("1.2.0-beta2"),
        Some(vec![1.0, 2.0, 0.0, 0.0, 0.0, 2.0])
    );
    assert_eq!(version_key("nightly"), None);
}

// ---------------------------------------------------------------------------------------------------------------
// toRecompRelease / sha256FromDigest

#[test]
fn describes_a_release_with_its_windows_file() {
    let r = to_recomp_release(
        &rel(
            "v1.2.2",
            Some("2025-08-27T00:58:35Z"),
            &["Z-v1.2.2-macOS.zip", "Z-v1.2.2-Windows.zip"],
        ),
        &no_pattern(),
    );
    assert_eq!(
        r,
        RecompRelease {
            tag: "v1.2.2".to_string(),
            name: "v1.2.2".to_string(),
            published_at: Some("2025-08-27T00:58:35Z".to_string()),
            prerelease: false,
            notes: "notes for v1.2.2".to_string(),
            url: "https://github.com/o/r/releases/tag/v1.2.2".to_string(),
            asset: Some(RecompReleaseAsset {
                name: "Z-v1.2.2-Windows.zip".to_string(),
                size: 10,
                sha256: Some(HEX.to_string()),
            }),
            newest: None,
            pins: None,
        }
    );
    assert_eq!(
        to_recomp_release(&rel("x", None, &["Z-Linux.zip"]), &no_pattern()).asset,
        None
    );
}

#[test]
fn reads_github_digests() {
    assert_eq!(
        sha256_from_digest(Some(&format!("sha256:{HEX}"))).as_deref(),
        Some(HEX)
    );
    assert_eq!(sha256_from_digest(Some("sha1:abc")), None);
    // null and undefined are both None.
    assert_eq!(sha256_from_digest(None), None);
}

// ---------------------------------------------------------------------------------------------------------------
// fetchReadme

#[tokio::test]
async fn reads_the_raw_readme_cut_at_200_kb() {
    let fx = Fixture::new();
    let big = "#".repeat(300 * 1024);
    let text = fetch_readme(
        RecompHost::Github,
        "o/r",
        &fx.deps(move |_| response(200, big.clone())),
    )
    .await;
    assert_eq!(text.encode_utf16().count(), 200 * 1024);
    assert_eq!(fx.call(0).url, "https://api.github.com/repos/o/r/readme");
    assert_eq!(
        fx.call(0).headers.get("Accept").map(String::as_str),
        Some("application/vnd.github.raw")
    );
}

#[tokio::test]
async fn is_empty_when_there_is_none_or_github_cannot_be_reached() {
    let fx = Fixture::new();
    assert_eq!(
        fetch_readme(
            RecompHost::Github,
            "o/none",
            &fx.deps(|_| response(404, ""))
        )
        .await,
        ""
    );
    assert_eq!(
        fetch_readme(
            RecompHost::Github,
            "o/down",
            &fx.deps(|_| Err(anyhow!("offline")))
        )
        .await,
        ""
    );
}

// ---------------------------------------------------------------------------------------------------------------
// replacesSidePiece

#[test]
fn offers_the_game_even_at_the_same_tag_to_an_install_of_the_games_server() {
    let release = rel(
        "v0.4.2",
        Some("2026-11-22T01:13:27Z"),
        &[
            "ProjectAvalanche-server-windows-x64.zip",
            "ProjectAvalanche-windows-x64.zip",
        ],
    );
    let hint = no_pattern();
    let server = InstalledRelease {
        tag: "v0.4.2".to_string(),
        asset: Some("ProjectAvalanche-server-windows-x64.zip".to_string()),
        ..InstalledRelease::default()
    };
    assert!(replaces_side_piece(&release, &server, &hint));
    assert!(!replaces_side_piece(
        &release,
        &InstalledRelease {
            asset: Some("ProjectAvalanche-windows-x64.zip".to_string()),
            ..server.clone()
        },
        &hint
    ));
    // Nothing better in the release: no offer.
    assert!(!replaces_side_piece(
        &rel("v0.4.2", None, &["ProjectAvalanche-server-windows-x64.zip"]),
        &server,
        &hint
    ));
}
