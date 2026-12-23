use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use regex::Regex;
use serde_json::{json, Value};

use super::download::{Fetch, FetchRequest, FetchResponse, HttpDeps};
use super::sources::{js_source, resolve_source, stable_versions};
use super::types::{ResolvedDownload, SourceSpec};
use crate::logger::Logger;

fn hex() -> String {
    "ab".repeat(32)
}

type Route = Box<dyn Fn() -> FetchResponse + Send + Sync>;

fn route(f: impl Fn() -> FetchResponse + Send + Sync + 'static) -> Route {
    Box::new(f)
}

/// `Response.json(value)`.
fn json_response(value: Value) -> FetchResponse {
    FetchResponse::from_bytes(200, value.to_string())
}

/// `new Response(text)`.
fn text_response(text: &str) -> FetchResponse {
    FetchResponse::from_bytes(200, text.to_string())
}

/// A fetch answering by URL from a table; unknown URLs are 404.
fn fake(routes: Vec<(&str, Route)>) -> (HttpDeps, Arc<Mutex<Vec<String>>>) {
    let routes: HashMap<String, Route> = routes
        .into_iter()
        .map(|(url, route)| (url.to_string(), route))
        .collect();
    let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let fetch: Fetch = Arc::new(move |request: FetchRequest| {
        recorded.lock().unwrap().push(request.url.clone());
        let answer = match routes.get(&request.url) {
            Some(route) => route(),
            None => FetchResponse::from_bytes(404, "not found"),
        };
        async move { anyhow::Ok(answer) }.boxed()
    });
    let deps = HttpDeps {
        fetch: Some(fetch),
        signal: None,
        log: Logger::silent(),
        retry_delay_ms: Some(0),
    };
    (deps, calls)
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap()
}

fn download(version: &str, url: &str, file_name: &str) -> ResolvedDownload {
    ResolvedDownload {
        version: version.to_string(),
        url: url.to_string(),
        file_name: file_name.to_string(),
        sha256: None,
        size: None,
    }
}

#[tokio::test]
async fn github_first_matching_asset_with_digest_size_and_tag() {
    let (deps, calls) = fake(vec![(
        "https://api.github.com/repos/PCSX2/pcsx2/releases/latest",
        route(|| {
            json_response(json!({
                "tag_name": "v2.6.3",
                "assets": [
                    {
                        "name": "pcsx2-v2.6.3-linux.AppImage",
                        "browser_download_url": "https://gh/linux",
                        "size": 1
                    },
                    {
                        "name": "pcsx2-v2.6.3-windows-x64-Qt.7z",
                        "browser_download_url": "https://gh/win.7z",
                        "size": 1234,
                        "digest": format!("sha256:{}", hex().to_uppercase())
                    }
                ]
            }))
        }),
    )]);
    let out = resolve_source(
        &SourceSpec::Github {
            repo: "PCSX2/pcsx2".to_string(),
            asset: re(r"(?i)^pcsx2-v[0-9.]+-windows-x64-Qt\.7z$"),
        },
        &deps,
    )
    .await
    .unwrap();
    assert_eq!(
        out,
        vec![ResolvedDownload {
            sha256: Some(hex()),
            size: Some(1234),
            ..download(
                "v2.6.3",
                "https://gh/win.7z",
                "pcsx2-v2.6.3-windows-x64-Qt.7z"
            )
        }]
    );
    assert_eq!(
        *calls.lock().unwrap(),
        vec!["https://api.github.com/repos/PCSX2/pcsx2/releases/latest"]
    );
}

#[tokio::test]
async fn github_no_matching_asset_names_the_repo() {
    let (deps, _) = fake(vec![(
        "https://api.github.com/repos/o/r/releases/latest",
        route(|| {
            json_response(json!({
                "tag_name": "v1",
                "assets": [{ "name": "src.tar.gz", "browser_download_url": "https://x" }]
            }))
        }),
    )]);
    let err = resolve_source(
        &SourceSpec::Github {
            repo: "o/r".to_string(),
            asset: re(r"win\.zip$"),
        },
        &deps,
    )
    .await
    .unwrap_err();
    assert!(
        re(r"GitHub release of o/r: .*no file matching").is_match(&err.to_string()),
        "{err}"
    );
}

/// Not in the original: messages show the pattern as the TypeScript catalog spelled it (`asset.source`).
#[test]
fn js_source_gives_the_original_pattern_text() {
    for (pattern, source) in [
        (
            r"(?i)^pcsx2-v[0-9.]+-windows-x64-Qt\.7z$",
            r"^pcsx2-v[\d.]+-windows-x64-Qt\.7z$",
        ),
        (
            r"(?i)^flycast-win64-[A-Za-z0-9_.-]+\.zip$",
            r"^flycast-win64-[\w.-]+\.zip$",
        ),
        (
            r"(?i)^mame[0-9]+b_(?:x64|64bit)\.exe$",
            r"^mame\d+b_(?:x64|64bit)\.exe$",
        ),
        (r"win\.zip$", r"win\.zip$"),
    ] {
        assert_eq!(js_source(&re(pattern)), source);
    }
}

#[tokio::test]
async fn github_a_403_rate_limit_is_reported_as_such() {
    let (deps, _) = fake(vec![(
        "https://api.github.com/repos/o/r/releases/latest",
        route(|| FetchResponse::from_bytes(403, "{}").with_header("x-ratelimit-remaining", "0")),
    )]);
    let err = resolve_source(
        &SourceSpec::Github {
            repo: "o/r".to_string(),
            asset: re("x"),
        },
        &deps,
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("GitHub release of o/r: GitHub's API rate limit"),
        "{err}"
    );
}

#[tokio::test]
async fn forgejo_asset_without_digest() {
    let api = "https://git.ryujinx.app/api/v1/repos/ryubing/ryujinx/releases/latest";
    let (deps, _) = fake(vec![(
        api,
        route(|| {
            json_response(json!({
                "tag_name": "1.3.3",
                "assets": [
                    {
                        "name": "ryujinx-1.3.3-win_x64.zip",
                        "browser_download_url": "https://git/r.zip",
                        "size": 99
                    }
                ]
            }))
        }),
    )]);
    let out = resolve_source(
        &SourceSpec::Forgejo {
            api: api.to_string(),
            asset: re(r"win_x64\.zip$"),
        },
        &deps,
    )
    .await
    .unwrap();
    assert_eq!(
        out,
        vec![ResolvedDownload {
            sha256: None,
            size: Some(99),
            ..download("1.3.3", "https://git/r.zip", "ryujinx-1.3.3-win_x64.zip")
        }]
    );
}

#[tokio::test]
async fn dolphin_the_windows_x64_artifact_version_shortrev() {
    let (deps, _) = fake(vec![(
        "https://dolphin-emu.org/update/latest/beta/",
        route(|| {
            json_response(json!({
                "shortrev": "2609b",
                "hash": "abc",
                "artifacts": [
                    {
                        "system": "macOS",
                        "url": "https://dl.dolphin-emu.org/releases/2609b/dolphin-2609b-universal.dmg"
                    },
                    {
                        "system": "Windows x64",
                        "url": "https://dl.dolphin-emu.org/releases/2609b/dolphin-2609b-x64.7z"
                    }
                ]
            }))
        }),
    )]);
    assert_eq!(
        resolve_source(&SourceSpec::Dolphin, &deps).await.unwrap(),
        vec![download(
            "2609b",
            "https://dl.dolphin-emu.org/releases/2609b/dolphin-2609b-x64.7z",
            "dolphin-2609b-x64.7z"
        )]
    );
}

#[tokio::test]
async fn dolphin_tolerates_a_changed_json_shape() {
    let (deps, _) = fake(vec![(
        "https://dolphin-emu.org/update/latest/beta/",
        route(|| {
            json_response(json!({
                "builds": {
                    "win": { "link": "https://dl.dolphin-emu.org/releases/2610/dolphin-2610-x64.7z" }
                }
            }))
        }),
    )]);
    let out = resolve_source(&SourceSpec::Dolphin, &deps).await.unwrap();
    let d = &out[0];
    assert_eq!(d.version, "2610");
    assert_eq!(d.file_name, "dolphin-2610-x64.7z");
}

#[tokio::test]
async fn dolphin_no_build_is_an_error_naming_dolphin() {
    let (deps, _) = fake(vec![(
        "https://dolphin-emu.org/update/latest/beta/",
        route(|| json_response(json!({ "artifacts": [] }))),
    )]);
    let err = resolve_source(&SourceSpec::Dolphin, &deps)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Dolphin update service"), "{err}");
}

#[tokio::test]
async fn retroarch_highest_stable_folder_frontend_and_cores() {
    const HTML: &str = concat!(
        r#"<a href="/stable/1.9.0/">1.9.0</a><a href="/stable/1.22.2/">1.22.2</a><a href="1.21.0/">x</a>"#,
        r#"<a href="/stable/1.3.6/">"#
    );
    let (deps, _) = fake(vec![(
        "https://buildbot.libretro.com/stable/",
        route(|| text_response(HTML)),
    )]);
    assert_eq!(
        resolve_source(&SourceSpec::Retroarch, &deps).await.unwrap(),
        vec![
            download(
                "1.22.2",
                "https://buildbot.libretro.com/stable/1.22.2/windows/x86_64/RetroArch.7z",
                "RetroArch.7z"
            ),
            download(
                "1.22.2",
                "https://buildbot.libretro.com/stable/1.22.2/windows/x86_64/RetroArch_cores.7z",
                "RetroArch_cores.7z"
            ),
        ]
    );
    assert_eq!(
        stable_versions(HTML),
        vec!["1.3.6", "1.9.0", "1.21.0", "1.22.2"]
    );
}

#[tokio::test]
async fn retroarch_an_empty_index_is_an_error() {
    let (deps, _) = fake(vec![(
        "https://buildbot.libretro.com/stable/",
        route(|| text_response("<html></html>")),
    )]);
    let err = resolve_source(&SourceSpec::Retroarch, &deps)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("libretro buildbot"), "{err}");
}

#[tokio::test]
async fn scummvm_tag_without_v_downloads_scummvm_org_url_and_its_sha256() {
    let url =
        "https://downloads.scummvm.org/frs/scummvm/2026.4.0/scummvm-2026.4.0-win32-x86_64.zip";
    let sha_url = format!("{url}.sha256");
    let (deps, _) = fake(vec![
        (
            "https://api.github.com/repos/scummvm/scummvm/releases/latest",
            route(|| json_response(json!({ "tag_name": "v2026.4.0" }))),
        ),
        (
            sha_url.as_str(),
            route(|| {
                text_response(&format!(
                    "{}  scummvm-2026.4.0-win32-x86_64.zip\n",
                    hex().to_uppercase()
                ))
            }),
        ),
    ]);
    assert_eq!(
        resolve_source(&SourceSpec::Scummvm, &deps).await.unwrap(),
        vec![ResolvedDownload {
            sha256: Some(hex()),
            ..download("2026.4.0", url, "scummvm-2026.4.0-win32-x86_64.zip")
        }]
    );
}

#[tokio::test]
async fn scummvm_a_missing_sha256_is_tolerated() {
    let (deps, _) = fake(vec![(
        "https://api.github.com/repos/scummvm/scummvm/releases/latest",
        route(|| json_response(json!({ "tag_name": "v2026.4.0" }))),
    )]);
    let out = resolve_source(&SourceSpec::Scummvm, &deps).await.unwrap();
    assert_eq!(out[0].sha256, None);
}

#[tokio::test]
async fn fixed_returned_as_is() {
    let (deps, calls) = fake(vec![]);
    let out = resolve_source(
        &SourceSpec::Fixed {
            url: "https://host/m2.7z".to_string(),
            version: "1.1a".to_string(),
            sha256: hex(),
            file_name: "m2.7z".to_string(),
        },
        &deps,
    )
    .await
    .unwrap();
    assert_eq!(
        out,
        vec![ResolvedDownload {
            sha256: Some(hex()),
            ..download("1.1a", "https://host/m2.7z", "m2.7z")
        }]
    );
    assert!(calls.lock().unwrap().is_empty());
}
