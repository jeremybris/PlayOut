use std::collections::HashMap;
use std::sync::Arc;

use futures::FutureExt;
use regex::Regex;
use serde_json::{json, Value};

use super::download::{Fetch, FetchRequest, FetchResponse, HttpDeps};
use super::sources::resolve_source;
use super::types::{ResolvedDownload, SourceSpec};
use super::update_sources::{
    compare_tags, ini_section, DOLPHIN_DEV, FLYCAST_LIST, MELONDS_NIGHTLIES, MGBA_LATEST,
    PPSSPP_STATUS, RETROARCH_NIGHTLY, RPCS3_UPDATE, RYUJINX_CANARY, SCUMMVM_DAILY,
};
use crate::logger::Logger;

// Shapes as the feeds answered on 2026-11-18 (trimmed).

fn hex() -> String {
    "c3".repeat(32)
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
fn fake(routes: Vec<(&str, Route)>) -> HttpDeps {
    let routes: HashMap<String, Route> = routes
        .into_iter()
        .map(|(url, route)| (url.to_string(), route))
        .collect();
    let fetch: Fetch = Arc::new(move |request: FetchRequest| {
        let answer = match routes.get(&request.url) {
            Some(route) => route(),
            None => FetchResponse::from_bytes(404, "not found"),
        };
        async move { anyhow::Ok(answer) }.boxed()
    });
    HttpDeps {
        fetch: Some(fetch),
        signal: None,
        log: Logger::silent(),
        retry_delay_ms: Some(0),
    }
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

// --- update channels ---

#[tokio::test]
async fn github_tag_the_moving_tag_versioned_by_date_and_digest() {
    let deps = fake(vec![(
        "https://api.github.com/repos/stenzek/duckstation/releases/tags/preview",
        route(|| {
            json_response(json!({
                "tag_name": "preview",
                "published_at": "2026-11-18T12:25:10Z",
                "assets": [
                    {
                        "name": "duckstation-windows-x64-release.zip",
                        "browser_download_url":
                            "https://github.com/x/preview/duckstation-windows-x64-release.zip",
                        "size": 75138316,
                        "digest": format!("sha256:343dcf4c{}", "0".repeat(56)),
                        "updated_at": "2026-11-18T12:25:16Z"
                    }
                ]
            }))
        }),
    )]);
    let out = resolve_source(
        &SourceSpec::GithubTag {
            repo: "stenzek/duckstation".to_string(),
            tag: "preview".to_string(),
            asset: re(r"(?i)^duckstation-windows-x64-release\.zip$"),
        },
        &deps,
    )
    .await
    .unwrap();
    let d = &out[0];
    assert_eq!(d.version, "preview-2026-11-18-343dcf4c");
    assert_eq!(d.size, Some(75138316));
    assert_eq!(d.sha256, Some(format!("343dcf4c{}", "0".repeat(56))));
}

#[tokio::test]
async fn github_newest_the_newest_non_draft_release_by_asset_preference() {
    let deps = fake(vec![(
        "https://api.github.com/repos/azahar-emu/azahar/releases?per_page=20",
        route(|| {
            json_response(json!([
                { "tag_name": "2128.0-rc1", "draft": true, "assets": [] },
                {
                    "tag_name": "2127.0-rc4",
                    "prerelease": true,
                    "assets": [
                        {
                            "name": "azahar-libretro-windows-x86_64-2127.0-rc4.zip",
                            "browser_download_url": "https://g/core"
                        },
                        { "name": "azahar-windows-mxe-2127.0-rc4.zip", "browser_download_url": "https://g/mxe" },
                        { "name": "azahar-windows-msvc-2127.0-rc4.zip", "browser_download_url": "https://g/msvc" }
                    ]
                }
            ]))
        }),
    )]);
    let out = resolve_source(
        &SourceSpec::GithubNewest {
            repo: "azahar-emu/azahar".to_string(),
            asset: vec![
                re(r"(?i)^azahar-windows-msvc-[A-Za-z0-9_.-]+\.zip$"),
                re(r"(?i)^azahar-windows-msys2-[A-Za-z0-9_.-]+\.zip$"),
            ],
        },
        &deps,
    )
    .await
    .unwrap();
    let d = &out[0];
    assert_eq!(d.version, "2127.0-rc4");
    assert_eq!(d.url, "https://g/msvc");
}

#[tokio::test]
async fn rpcs3_the_update_server_with_its_checksum_code_minus_1_still_lists_the_newest_build() {
    let deps = fake(vec![(
        RPCS3_UPDATE,
        route(|| {
            json_response(json!({
                "return_code": -1,
                "latest_build": {
                    "version": "0.0.43-20623",
                    "windows": {
                        "download":
                            "https://github.com/RPCS3/rpcs3-binaries-win/releases/download/b/rpcs3-v0.0.43-20623_win64_msvc.7z",
                        "size": 37315950,
                        "checksum": hex().to_uppercase()
                    }
                }
            }))
        }),
    )]);
    let out = resolve_source(&SourceSpec::Rpcs3, &deps).await.unwrap();
    assert_eq!(
        out[0],
        ResolvedDownload {
            sha256: Some(hex()),
            size: Some(37315950),
            ..download(
                "0.0.43-20623",
                "https://github.com/RPCS3/rpcs3-binaries-win/releases/download/b/rpcs3-v0.0.43-20623_win64_msvc.7z",
                "rpcs3-v0.0.43-20623_win64_msvc.7z"
            )
        }
    );
}

#[tokio::test]
async fn rpcs3_a_server_error_code_fails() {
    let deps = fake(vec![(
        RPCS3_UPDATE,
        route(|| json_response(json!({ "return_code": -2 }))),
    )]);
    let err = resolve_source(&SourceSpec::Rpcs3, &deps).await.unwrap_err();
    assert!(err.to_string().contains("code -2"), "{err}");
}

#[tokio::test]
async fn dolphin_dev_the_windows_x64_artifact_of_the_dev_track() {
    let deps = fake(vec![(
        DOLPHIN_DEV,
        route(|| {
            json_response(json!({
                "shortrev": "2609-289",
                "artifacts": [
                    {
                        "system": "Windows arm64",
                        "url": "https://dl.dolphin-emu.org/builds/a/dolphin-master-2609-289-ARM64.7z"
                    },
                    {
                        "system": "Windows x64",
                        "url": "https://dl.dolphin-emu.org/builds/79/3c/dolphin-master-2609-289-x64.7z"
                    }
                ]
            }))
        }),
    )]);
    let out = resolve_source(&SourceSpec::DolphinDev, &deps)
        .await
        .unwrap();
    assert_eq!(
        out[0],
        download(
            "2609-289",
            "https://dl.dolphin-emu.org/builds/79/3c/dolphin-master-2609-289-x64.7z",
            "dolphin-master-2609-289-x64.7z"
        )
    );
}

#[tokio::test]
async fn ppsspp_dev_the_latest_finished_build_never_the_one_building() {
    let deps = fake(vec![(
        PPSSPP_STATUS,
        route(|| {
            json_response(json!({
                "building": { "description": "v1.20.4-5005-gaaaa" },
                "latest": {
                    "description": "v1.20.4-5015-g9416bbcab0d7",
                    "builds": {
                        "Windows": [
                            "PPSSPPSetup_v1.20.4-5015-g9416bbcab0d7.exe",
                            "ppsspp_win_v1.20.4-5015-g9416bbcab0d7.zip"
                        ]
                    }
                }
            }))
        }),
    )]);
    let out = resolve_source(&SourceSpec::PpssppDev, &deps).await.unwrap();
    assert_eq!(
        out[0],
        download(
            "v1.20.4-5015-g9416bbcab0d7",
            "https://builds.ppsspp.org/builds/v1.20.4-5015-g9416bbcab0d7/ppsspp_win_v1.20.4-5015-g9416bbcab0d7.zip",
            "ppsspp_win_v1.20.4-5015-g9416bbcab0d7.zip"
        )
    );
}

#[tokio::test]
async fn flycast_dev_the_newest_master_key_by_date_keys_are_not_in_date_order() {
    fn entry(sha: &str, at: &str, size: u64) -> String {
        format!(
            "<Contents><Key>win/heads/master-{sha}/flycast.zip</Key><LastModified>{at}</LastModified><ETag>&#34;e9&#34;</ETag><Size>{size}</Size></Contents>"
        )
    }
    let deps = fake(vec![(
        FLYCAST_LIST,
        route(|| {
            text_response(&format!(
                "<ListBucketResult>{}{}<Contents><Key>win/heads/master-{}/flycast.pdb</Key><LastModified>2026-12-01T00:00:00.000Z</LastModified></Contents></ListBucketResult>",
                entry(
                    "3a5267a5e32438026e1c5b97d5de6cd77236f72c",
                    "2026-11-13T12:50:12.000Z",
                    9888652
                ),
                entry(&"0".repeat(40), "2026-10-01T00:00:00.000Z", 1),
                "1".repeat(40)
            ))
        }),
    )]);
    let out = resolve_source(&SourceSpec::FlycastDev, &deps)
        .await
        .unwrap();
    assert_eq!(
        out[0],
        ResolvedDownload {
            size: Some(9888652),
            ..download(
                "master-3a5267a",
                "https://flycast-builds.s3.fr-par.scw.cloud/win/heads/master-3a5267a5e32438026e1c5b97d5de6cd77236f72c/flycast.zip",
                "flycast-master-3a5267a.zip"
            )
        }
    );
}

#[tokio::test]
async fn melonds_nightly_the_first_windows_x86_64_entry_its_commit_and_checksum() {
    let sha = "ab".repeat(32);
    let expected = sha.clone();
    let deps = fake(vec![(
        MELONDS_NIGHTLIES,
        route(move || {
            text_response(&format!(
                r#"
<span class="entrytitle">Commit 361ffa9</span><span class="entrydate">Nov 18th 2026</span>
<table>
<tr><td class="c1"><a href="nightly/44354887100/melonDS-windows-arm64.zip">melonDS-windows-arm64</a></td><td>13 MB</td><td>{}</td></tr>
<tr><td class="c1"><a href="nightly/44354887244/melonDS-windows-x86_64.zip">melonDS-windows-x86_64</a></td><td class="c1">14.08&nbsp;MB</td><td class="c1">{}</td></tr>
</table>
<span class="entrytitle">Commit 1111111</span>
<a href="nightly/1/melonDS-windows-x86_64.zip">old</a>"#,
                "cd".repeat(32),
                sha
            ))
        }),
    )]);
    let out = resolve_source(&SourceSpec::MelondsNightly, &deps)
        .await
        .unwrap();
    assert_eq!(
        out[0],
        ResolvedDownload {
            sha256: Some(expected),
            ..download(
                "nightly-361ffa9",
                "https://melonds.kuribo64.net/nightly/44354887244/melonDS-windows-x86_64.zip",
                "melonDS-nightly-361ffa9-windows-x86_64.zip"
            )
        }
    );
}

#[tokio::test]
async fn mgba_dev_the_win64_dev_build_of_latest_ini_win32_comes_first_with_the_same_keys() {
    let deps = fake(vec![(
        MGBA_LATEST,
        route(|| {
            text_response(
                &[
                    "[meta]".to_string(),
                    "bucket: https://s3.amazonaws.com/mgba/".to_string(),
                    "[platform.win32]".to_string(),
                    "dev.name: build/mGBA-build-2026-11-18-win32-9186-9fcaa88.7z".to_string(),
                    "[platform.win64]".to_string(),
                    "dev.name: build/mGBA-build-2026-11-18-win64-9186-9fcaa882f25de40258f9578480854e590db12699.7z".to_string(),
                    "dev.size: 15573453".to_string(),
                    "dev.rev: 9186".to_string(),
                    "dev.commit: 9fcaa882f25de40258f9578480854e590db12699".to_string(),
                    format!("dev.sha256: {}", hex()),
                    "dev.debug.name: build/mGBA-build-debug.7z".to_string(),
                    "stable.version: 0.10.5".to_string(),
                ]
                .join("\n"),
            )
        }),
    )]);
    let out = resolve_source(&SourceSpec::MgbaDev, &deps).await.unwrap();
    assert_eq!(
        out[0],
        ResolvedDownload {
            sha256: Some(hex()),
            size: Some(15573453),
            ..download(
                "r9186-9fcaa88",
                "https://s3.amazonaws.com/mgba/build/mGBA-build-2026-11-18-win64-9186-9fcaa882f25de40258f9578480854e590db12699.7z",
                "mGBA-build-2026-11-18-win64-9186-9fcaa882f25de40258f9578480854e590db12699.7z"
            )
        }
    );
}

#[test]
fn ini_section_reads_one_section_only() {
    assert_eq!(
        ini_section("[a]\nx: 1\n[b]\nx: 2", "b")
            .get("x")
            .map(String::as_str),
        Some("2")
    );
}

#[tokio::test]
async fn ryujinx_canary_the_update_server_tag_and_link() {
    let deps = fake(vec![(
        RYUJINX_CANARY,
        route(|| {
            json_response(json!({
                "tag": "1.3.354",
                "download_url":
                    "https://git.ryujinx.app/Ryubing/Canary/releases/download/1.3.354/ryujinx-canary-1.3.354-win_x64.zip"
            }))
        }),
    )]);
    let out = resolve_source(&SourceSpec::RyujinxCanary, &deps)
        .await
        .unwrap();
    assert_eq!(out[0].version, "1.3.354");
    assert_eq!(out[0].file_name, "ryujinx-canary-1.3.354-win_x64.zip");
}

#[tokio::test]
async fn ryujinx_canary_refuses_a_non_https_link() {
    let deps = fake(vec![(
        RYUJINX_CANARY,
        route(|| {
            json_response(
                json!({ "tag": "1.3.354", "download_url": "http://x/ryujinx-win_x64.zip" }),
            )
        }),
    )]);
    let err = resolve_source(&SourceSpec::RyujinxCanary, &deps)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("https"), "{err}");
}

#[tokio::test]
async fn scummvm_daily_the_latest_zip_versioned_by_its_date_and_etag() {
    let deps = fake(vec![(
        SCUMMVM_DAILY,
        route(|| {
            FetchResponse::from_bytes(200, "")
                .with_header("last-modified", "Wed, 18 Nov 2026 07:49:31 GMT")
                .with_header("etag", "\"7d91448-660884056c7cd\"")
                .with_header("content-length", "131667016")
        }),
    )]);
    let out = resolve_source(&SourceSpec::ScummvmDaily, &deps)
        .await
        .unwrap();
    assert_eq!(
        out[0],
        ResolvedDownload {
            size: Some(131667016),
            ..download(
                "master-2026-11-18-7d914486",
                SCUMMVM_DAILY,
                "scummvm-windows-x86-64-master-latest.zip"
            )
        }
    );
}

/// Not in the original: `Date.parse` ignores the day's name, so a wrong one still dates the build.
#[tokio::test]
async fn scummvm_daily_a_wrong_day_name_still_dates_the_build() {
    let deps = fake(vec![(
        SCUMMVM_DAILY,
        route(|| {
            FetchResponse::from_bytes(200, "")
                .with_header("last-modified", "Mon, 18 Nov 2026 07:49:31 GMT")
        }),
    )]);
    let out = resolve_source(&SourceSpec::ScummvmDaily, &deps)
        .await
        .unwrap();
    assert_eq!(out[0].version, "master-2026-11-18");
}

#[tokio::test]
async fn retroarch_nightly_the_frontend_update_and_the_cores_dated_by_the_newest_snapshot() {
    let deps = fake(vec![(
        RETROARCH_NIGHTLY,
        route(|| {
            text_response(
                r#"<a href="/nightly/windows/x86_64/2026-11-06_RetroArch.7z">x</a><a href="/nightly/windows/x86_64/2026-11-19_RetroArch.7z">x</a><a href="RetroArch_update.7z">u</a><a href="RetroArch_cores.7z">c</a>"#,
            )
        }),
    )]);
    let out = resolve_source(&SourceSpec::RetroarchNightly, &deps)
        .await
        .unwrap();
    let pairs: Vec<(&str, &str)> = out
        .iter()
        .map(|x| (x.version.as_str(), x.file_name.as_str()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("nightly-2026-11-19", "RetroArch_update.7z"),
            ("nightly-2026-11-19", "RetroArch_cores.7z"),
        ]
    );
}

// --- compareTags ---

#[test]
fn compare_tags_orders_versions_releases_above_their_pre_releases() {
    assert!(compare_tags("v2.9.183", "v2.8.3") > 0.0);
    assert!(compare_tags("2127.0-rc4", "2126.2") > 0.0);
    assert!(compare_tags("2127.0", "2127.0-rc4") > 0.0);
    assert!(compare_tags("2127.0-rc4", "2127.0-rc3") > 0.0);
    assert_eq!(compare_tags("mame0289", "mame0289"), 0.0);
}

// --- github-newest picks by version ---

#[tokio::test]
async fn skips_a_later_hotfix_of_an_older_line_and_a_release_whose_files_are_not_up_yet() {
    fn asset(tag: &str) -> Value {
        json!({
            "name": format!("pcsx2-{tag}-windows-x64-Qt.7z"),
            "browser_download_url": format!("https://g/{tag}")
        })
    }
    let deps = fake(vec![(
        "https://api.github.com/repos/PCSX2/pcsx2/releases?per_page=20",
        route(|| {
            json_response(json!([
                { "tag_name": "v2.9.184", "prerelease": true, "assets": [] },
                { "tag_name": "v2.8.3", "assets": [asset("v2.8.3")] },
                { "tag_name": "v2.9.183", "prerelease": true, "assets": [asset("v2.9.183")] }
            ]))
        }),
    )]);
    let out = resolve_source(
        &SourceSpec::GithubNewest {
            repo: "PCSX2/pcsx2".to_string(),
            asset: vec![re(r"(?i)^pcsx2-v[0-9.]+-windows-x64-Qt\.7z$")],
        },
        &deps,
    )
    .await
    .unwrap();
    assert_eq!(out[0].version, "v2.9.183");
}
