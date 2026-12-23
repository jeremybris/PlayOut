use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::release::{
    compare_versions, digest_hex, ensure_peer_party, hash_file, parse_checksum, peer_party_asset,
    pick_release, read_install_record, EnsurePeerPartyOptions, EnsuredPeerParty, FileHash,
    ParsedChecksum, ReleaseDeps, APPIMAGE_NAME, RELEASES_URL, UPDATE_CHECK_MS,
};
use crate::achievements::scan_scheduler::date_parse_ms;
use crate::logger::Logger;
use crate::metadata_cloud::github::{Fetch, FetchRequest, FetchResponse};

fn sha(b: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(b.as_ref()))
}

/// `{ dir, platform, log, busy: () => busy, fetch }`.
fn deps(dir: &Path, platform: &str, busy: bool, fetch: Fetch) -> ReleaseDeps {
    ReleaseDeps {
        dir: dir.to_path_buf(),
        platform: Some(platform.to_string()),
        log: Logger::silent(),
        busy: Arc::new(move || async move { busy }.boxed()),
        on_progress: None,
        fetch: Some(fetch),
        now: None,
    }
}

fn force() -> EnsurePeerPartyOptions {
    EnsurePeerPartyOptions {
        force: true,
        game_id: None,
    }
}

/// A fetch from the answers `route` gives by URL.
fn fetch_of(
    route: impl Fn(&str) -> anyhow::Result<FetchResponse> + Send + Sync + 'static,
) -> Fetch {
    Arc::new(move |request: FetchRequest| {
        let answer = route(&request.url);
        async move { answer }.boxed()
    })
}

// --- parseChecksum ----------------------------------------------------------------------------------------------

#[test]
fn reads_both_checksum_forms() {
    let x = sha("exe");
    let only = |sha256: &str| {
        Some(ParsedChecksum {
            sha256: sha256.to_string(),
            size: None,
        })
    };
    assert_eq!(
        parse_checksum(&format!("{x}  peerparty.exe\n"), "peerparty.exe"),
        only(&x)
    );
    assert_eq!(
        parse_checksum(
            &format!("{}  *dist/PeerParty.exe\r\n", x.to_uppercase()),
            "peerparty.exe"
        ),
        only(&x)
    );
    assert_eq!(parse_checksum(&format!("{x}\n"), "peerparty.exe"), only(&x));
    assert_eq!(
        parse_checksum(
            &format!("{}  NOTES.md\n{x}  peerparty.exe\n", sha("n")),
            "peerparty.exe"
        ),
        only(&x)
    );
    assert_eq!(
        parse_checksum(
            &format!(
                "peerparty-release 1\nversion 0.2.0\nfile peerparty.exe\nsize 1234\nsha256 {x}\n"
            ),
            "peerparty.exe"
        ),
        Some(ParsedChecksum {
            sha256: x.clone(),
            size: Some(1234)
        })
    );
}

#[test]
fn refuses_checksums_for_other_files_or_none() {
    let x = sha("exe");
    assert_eq!(
        parse_checksum(&format!("{x}  other.exe\n"), "peerparty.exe"),
        None
    );
    assert_eq!(
        parse_checksum(&format!("file other.exe\nsha256 {x}\n"), "peerparty.exe"),
        None
    );
    assert_eq!(parse_checksum("sha256 1234\n", "peerparty.exe"), None);
    assert_eq!(
        parse_checksum("<html>Not Found</html>", "peerparty.exe"),
        None
    );
    assert_eq!(parse_checksum("", "peerparty.exe"), None);
}

#[test]
fn reads_githubs_digest() {
    let x = sha("exe");
    assert_eq!(
        digest_hex(Some(&format!("sha256:{}", x.to_uppercase()))),
        Some(x)
    );
    assert_eq!(digest_hex(Some("md5:abc")), None);
    assert_eq!(digest_hex(None), None);
}

// --- ensurePeerParty --------------------------------------------------------------------------------------------

/// A scratch folder and the (not yet made) `PeerParty` folder in it.
fn scratch() -> (TempDir, PathBuf) {
    let d = tempfile::Builder::new()
        .prefix("playout-pp-release-")
        .tempdir()
        .expect("temp dir");
    let dir = d.path().join("PeerParty");
    (d, dir)
}

fn exe_bytes() -> Vec<u8> {
    let mut bytes = b"MZ".to_vec();
    bytes.extend(std::iter::repeat(7u8).take(5000));
    bytes
}

fn program(head: &[u8], fill: u8, count: usize) -> Vec<u8> {
    let mut bytes = head.to_vec();
    bytes.extend(std::iter::repeat(fill).take(count));
    bytes
}

/// Download files left in the folder.
fn leftovers(dir: &Path) -> Vec<String> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|f| f.ends_with(".download"))
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// The options of [`github`]. `checksum` and `digest`: None as the TS `undefined` (the right one), Some(None) as
/// `null` (none at all).
#[derive(Default, Clone)]
struct GithubOptions {
    tag: Option<String>,
    exe: Option<Vec<u8>>,
    checksum: Option<Option<String>>,
    digest: Option<Option<String>>,
    size: Option<i64>,
}

type Calls = Arc<Mutex<Vec<String>>>;

fn github(options: GithubOptions) -> (Fetch, Calls) {
    let exe = options.exe.clone().unwrap_or_else(exe_bytes);
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let mut assets = vec![json!({
        "name": "peerparty.exe",
        "browser_download_url": "https://dl/peerparty.exe",
        "size": options.size.unwrap_or(exe.len() as i64),
        "digest": match &options.digest {
            None => Value::String(format!("sha256:{}", sha(&exe))),
            Some(None) => Value::Null,
            Some(Some(digest)) => Value::String(digest.clone()),
        }
    })];
    if options.checksum != Some(None) {
        assets.push(json!({
            "name": "peerparty.exe.sha256",
            "browser_download_url": "https://dl/peerparty.exe.sha256",
            "size": 80
        }));
    }
    let seen = calls.clone();
    let http = fetch_of(move |url| {
        seen.lock().push(url.to_string());
        if url == RELEASES_URL {
            return Ok(FetchResponse::new(
                200,
                json!([
                    // The rolling nightly is listed first and never taken.
                    { "tag_name": "nightly", "prerelease": true, "published_at": "2026-12-19T00:00:00Z", "assets": assets },
                    { "tag_name": options.tag.clone().unwrap_or_else(|| "v0.5.1".to_string()), "published_at": "2026-12-01T00:00:00Z", "assets": assets }
                ])
                .to_string(),
            ));
        }
        if url.ends_with(".sha256") {
            let text = match &options.checksum {
                Some(Some(text)) => text.clone(),
                _ => format!("{}  peerparty.exe\n", sha(&exe)),
            };
            return Ok(FetchResponse::new(200, text));
        }
        if url.ends_with("peerparty.exe") {
            return Ok(FetchResponse::new(200, exe.clone()));
        }
        Ok(FetchResponse::new(404, ""))
    });
    (http, calls)
}

#[tokio::test]
async fn hashes_the_file_on_disk() {
    let (_keep, dir) = scratch();
    let file = PathBuf::from(format!("{}.bin", dir.display()));
    std::fs::write(&file, exe_bytes()).unwrap();
    assert_eq!(
        hash_file(&file, None).await.unwrap(),
        FileHash {
            sha: sha(exe_bytes()),
            size: exe_bytes().len() as i64,
            head: b"MZ".to_vec()
        }
    );
}

#[tokio::test]
async fn gives_each_download_its_own_file_so_two_at_once_both_install_checked_bytes() {
    let (_keep, dir) = scratch();
    let deps = deps(&dir, "win32", false, github(GithubOptions::default()).0);
    let (a, b) = tokio::join!(
        ensure_peer_party(&deps, EnsurePeerPartyOptions::default()),
        ensure_peer_party(&deps, EnsurePeerPartyOptions::default())
    );
    assert_eq!(a.unwrap().tag, "v0.5.1");
    assert_eq!(b.unwrap().tag, "v0.5.1");
    assert_eq!(
        std::fs::read(dir.join("peerparty.exe")).unwrap(),
        exe_bytes()
    );
    assert_eq!(leftovers(&dir), Vec::<String>::new());
}

#[tokio::test]
async fn downloads_checks_and_installs_the_latest_release_then_trusts_it_for_a_day() {
    let (_keep, dir) = scratch();
    let progress: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let now = Arc::new(AtomicI64::new(
        date_parse_ms("2026-11-24T10:00:00Z").unwrap(),
    ));
    let (http, calls) = github(GithubOptions::default());
    let seen = progress.clone();
    let clock = now.clone();
    let deps = ReleaseDeps {
        now: Some(Arc::new(move || clock.load(Ordering::SeqCst))),
        on_progress: Some(Arc::new(move |p| {
            seen.lock().push(p.phase.as_str().to_string())
        })),
        ..deps(&dir, "win32", false, http)
    };
    assert_eq!(
        ensure_peer_party(
            &deps,
            EnsurePeerPartyOptions {
                force: false,
                game_id: Some("g".to_string())
            }
        )
        .await
        .unwrap(),
        EnsuredPeerParty {
            exe: dir.join("peerparty.exe"),
            tag: "v0.5.1".to_string()
        }
    );
    assert_eq!(
        std::fs::read(dir.join("peerparty.exe")).unwrap(),
        exe_bytes()
    );
    assert_eq!(leftovers(&dir), Vec::<String>::new());
    assert_eq!(
        *progress.lock(),
        ["checking", "downloading", "verifying", "installing"]
    );
    assert_eq!(
        read_install_record(&dir).await.map(|r| r.sha256),
        Some(sha(exe_bytes()))
    );
    calls.lock().clear();
    now.fetch_add(UPDATE_CHECK_MS - 1, Ordering::SeqCst);
    ensure_peer_party(&deps, EnsurePeerPartyOptions::default())
        .await
        .unwrap();
    assert_eq!(*calls.lock(), Vec::<String>::new());
    now.fetch_add(2, Ordering::SeqCst);
    ensure_peer_party(&deps, EnsurePeerPartyOptions::default())
        .await
        .unwrap();
    assert_eq!(*calls.lock(), [RELEASES_URL]);
}

#[tokio::test]
async fn refuses_a_download_whose_hash_or_size_does_not_match_or_that_is_not_a_program() {
    let (_keep, dir) = scratch();
    let bad = |o: GithubOptions| {
        let deps = deps(&dir, "win32", false, github(o).0);
        async move {
            ensure_peer_party(&deps, EnsurePeerPartyOptions::default())
                .await
                .expect_err("the download is refused")
                .to_string()
        }
    };
    let said = bad(GithubOptions {
        checksum: Some(Some(format!("{}  peerparty.exe", sha("other")))),
        ..GithubOptions::default()
    })
    .await;
    assert!(said.contains("failed its check"), "{said}");
    let said = bad(GithubOptions {
        digest: Some(Some(format!("sha256:{}", sha("other")))),
        ..GithubOptions::default()
    })
    .await;
    assert!(said.contains("GitHub"), "{said}");
    let said = bad(GithubOptions {
        size: Some(10),
        ..GithubOptions::default()
    })
    .await;
    assert!(said.contains("bytes"), "{said}");
    let said = bad(GithubOptions {
        exe: Some(b"not a program".to_vec()),
        ..GithubOptions::default()
    })
    .await;
    assert!(said.contains("Windows program"), "{said}");
    assert!(!dir.join("peerparty.exe").exists());
    assert_eq!(leftovers(&dir), Vec::<String>::new());
}

#[tokio::test]
async fn accepts_the_digest_alone_and_refuses_when_nothing_can_check_the_download() {
    let (_keep, dir) = scratch();
    let none = github(GithubOptions {
        checksum: Some(None),
        digest: Some(None),
        ..GithubOptions::default()
    })
    .0;
    let err = ensure_peer_party(
        &deps(&dir, "win32", false, none),
        EnsurePeerPartyOptions::default(),
    )
    .await
    .expect_err("nothing can check the download");
    assert!(
        err.to_string()
            .contains("Could not check the PeerParty download"),
        "{err}"
    );
    let digest_only = github(GithubOptions {
        checksum: Some(None),
        ..GithubOptions::default()
    })
    .0;
    assert_eq!(
        ensure_peer_party(
            &deps(&dir, "win32", false, digest_only),
            EnsurePeerPartyOptions::default()
        )
        .await
        .unwrap()
        .tag,
        "v0.5.1"
    );
}

#[tokio::test]
async fn updates_only_while_no_peerparty_runs_and_keeps_the_old_copy_offline_or_on_a_bad_update() {
    let (_keep, dir) = scratch();
    ensure_peer_party(
        &deps(&dir, "win32", false, github(GithubOptions::default()).0),
        EnsurePeerPartyOptions::default(),
    )
    .await
    .unwrap();
    let newer = program(b"MZ", 9, 100);
    let update = || GithubOptions {
        tag: Some("v0.6.0".to_string()),
        exe: Some(newer.clone()),
        ..GithubOptions::default()
    };
    let busy_run = ensure_peer_party(&deps(&dir, "win32", true, github(update()).0), force())
        .await
        .unwrap();
    assert_eq!(busy_run.tag, "v0.5.1");
    assert_eq!(
        std::fs::read(dir.join("peerparty.exe")).unwrap(),
        exe_bytes()
    );
    let offline = fetch_of(|_| Err(anyhow::anyhow!("offline")));
    assert_eq!(
        ensure_peer_party(&deps(&dir, "win32", false, offline), force())
            .await
            .unwrap()
            .tag,
        "v0.5.1"
    );
    let bad_update = ensure_peer_party(
        &deps(
            &dir,
            "win32",
            false,
            github(GithubOptions {
                checksum: Some(Some(format!("{}  peerparty.exe", sha("x")))),
                ..update()
            })
            .0,
        ),
        force(),
    )
    .await
    .unwrap();
    assert_eq!(bad_update.tag, "v0.5.1");
    assert_eq!(
        std::fs::read(dir.join("peerparty.exe")).unwrap(),
        exe_bytes()
    );
    let good = ensure_peer_party(&deps(&dir, "win32", false, github(update()).0), force())
        .await
        .unwrap();
    assert_eq!(good.tag, "v0.6.0");
    assert_eq!(std::fs::read(dir.join("peerparty.exe")).unwrap(), newer);
    assert!(!dir.join("peerparty.exe.old").exists());
}

#[tokio::test]
async fn never_replaces_an_installed_2_0_beta_with_an_older_1_x_release() {
    let (_keep, dir) = scratch();
    let beta = github(GithubOptions {
        tag: Some("v2.0.0-beta.1".to_string()),
        ..GithubOptions::default()
    })
    .0;
    ensure_peer_party(
        &deps(&dir, "win32", false, beta),
        EnsurePeerPartyOptions::default(),
    )
    .await
    .unwrap();
    let (later, later_calls) = github(GithubOptions {
        tag: Some("v1.5.5".to_string()),
        exe: Some(program(b"MZ", 1, 99)),
        ..GithubOptions::default()
    });
    assert_eq!(
        ensure_peer_party(&deps(&dir, "win32", false, later), force())
            .await
            .unwrap(),
        EnsuredPeerParty {
            exe: dir.join("peerparty.exe"),
            tag: "v2.0.0-beta.1".to_string()
        }
    );
    assert_eq!(*later_calls.lock(), [RELEASES_URL]);
    assert_eq!(
        std::fs::read(dir.join("peerparty.exe")).unwrap(),
        exe_bytes()
    );
    assert_eq!(
        read_install_record(&dir).await.map(|r| r.tag),
        Some("v2.0.0-beta.1".to_string())
    );
}

#[tokio::test]
async fn fails_without_a_copy_when_github_cannot_be_reached() {
    let (_keep, dir) = scratch();
    let offline = fetch_of(|_| {
        Ok(FetchResponse::new(
            403,
            r#"{"message":"API rate limit exceeded"}"#,
        ))
    });
    let err = ensure_peer_party(
        &deps(&dir, "win32", false, offline),
        EnsurePeerPartyOptions::default(),
    )
    .await
    .expect_err("no copy and no GitHub");
    assert!(err.to_string().contains("limiting requests"), "{err}");
}

// --- pickRelease ------------------------------------------------------------------------------------------------

fn rel(tag: &str, published: &str, extra: Value) -> Value {
    let mut release = json!({ "tag_name": tag, "published_at": published, "assets": [] });
    if let (Some(into), Some(extra)) = (release.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            into.insert(key.clone(), value.clone());
        }
    }
    release
}

fn picked(list: &Value, asset: Option<&str>) -> Option<String> {
    pick_release(list, asset).map(|r| r.tag_name)
}

fn tag(name: &str) -> Option<String> {
    Some(name.to_string())
}

#[test]
fn takes_the_newest_release_that_is_neither_a_draft_nor_the_nightly_betas_included() {
    let list = vec![
        rel(
            "nightly",
            "2026-12-19T00:00:00Z",
            json!({ "prerelease": true }),
        ),
        rel(
            "v2.1.0-beta.1",
            "2026-12-18T00:00:00Z",
            json!({ "draft": true }),
        ),
        rel("v2.0.0-beta.1", "2026-12-15T00:00:00Z", json!({})),
        rel("v1.5.4", "2026-12-03T00:00:00Z", json!({})),
    ];
    assert_eq!(
        picked(&Value::Array(list.clone()), None),
        tag("v2.0.0-beta.1")
    );
    let mut with_newer = vec![rel(
        "v2.0.0-beta.2",
        "2026-12-20T00:00:00Z",
        json!({ "prerelease": true }),
    )];
    with_newer.extend(list);
    assert_eq!(
        picked(&Value::Array(with_newer), None),
        tag("v2.0.0-beta.2")
    );
}

#[test]
fn goes_by_publication_skips_a_release_named_nightly_and_gives_null_for_nothing_usable() {
    assert_eq!(
        picked(
            &json!([
                rel("v1.5.4", "2026-12-03T00:00:00Z", json!({})),
                rel("v2.0.0-beta.1", "2026-12-15T00:00:00Z", json!({})),
                rel(
                    "build-77",
                    "2026-12-19T00:00:00Z",
                    json!({ "name": "Nightly build" })
                )
            ]),
            None
        ),
        tag("v2.0.0-beta.1")
    );
    assert_eq!(
        pick_release(
            &json!([rel("nightly", "2026-12-19T00:00:00Z", json!({}))]),
            None
        ),
        None
    );
    assert_eq!(
        pick_release(&json!({ "tag_name": "v1.0.0", "assets": [] }), None),
        None
    );
    assert_eq!(pick_release(&Value::Null, None), None);
}

#[test]
fn goes_by_version_so_a_1_x_patch_published_after_the_2_0_beta_does_not_replace_it() {
    let list = vec![
        rel(
            "v1.5.5",
            "2026-12-20T00:00:00Z",
            json!({ "assets": [{ "name": "peerparty.exe" }] }),
        ),
        rel(
            "v2.0.0-beta.1",
            "2026-12-15T00:00:00Z",
            json!({
                "prerelease": true,
                "assets": [{ "name": "peerparty.exe" }, { "name": "PeerParty-Linux-SteamOS.AppImage" }]
            }),
        ),
        rel(
            "v1.5.4",
            "2026-12-03T00:00:00Z",
            json!({ "assets": [{ "name": "peerparty.exe" }] }),
        ),
    ];
    let all = Value::Array(list.clone());
    assert_eq!(picked(&all, None), tag("v2.0.0-beta.1"));
    assert_eq!(picked(&all, Some("peerparty.exe")), tag("v2.0.0-beta.1"));
    assert_eq!(
        picked(&all, Some("PeerParty-Linux-SteamOS.AppImage")),
        tag("v2.0.0-beta.1")
    );
    // The 2.0 release itself outranks its betas.
    let mut with_release = vec![rel("v2.0.0", "2026-12-01T00:00:00Z", json!({}))];
    with_release.extend(list);
    assert_eq!(picked(&Value::Array(with_release), None), tag("v2.0.0"));
}

#[test]
fn skips_releases_without_this_systems_file() {
    let list = json!([
        rel(
            "v2.1.0",
            "2026-12-20T00:00:00Z",
            json!({ "assets": [{ "name": "peerparty.exe" }] })
        ),
        rel(
            "v2.0.0-beta.1",
            "2026-12-15T00:00:00Z",
            json!({ "assets": [{ "name": "PeerParty-Linux-SteamOS.AppImage" }] })
        )
    ]);
    assert_eq!(
        picked(&list, Some("PeerParty-Linux-SteamOS.AppImage")),
        tag("v2.0.0-beta.1")
    );
    assert_eq!(picked(&list, Some("peerparty.exe")), tag("v2.1.0"));
    assert_eq!(pick_release(&list, Some("other.bin")), None);
}

// --- compareVersions --------------------------------------------------------------------------------------------

#[test]
fn orders_tags_by_semver_betas_before_their_release() {
    assert!(compare_versions("v1.5.5", "v2.0.0-beta.1").unwrap() < 0.0);
    assert!(compare_versions("v2.0.0-beta.1", "v2.0.0-beta.2").unwrap() < 0.0);
    assert!(compare_versions("v2.0.0-beta.10", "v2.0.0-beta.2").unwrap() > 0.0);
    assert!(compare_versions("v2.0.0-beta.1", "v2.0.0").unwrap() < 0.0);
    assert!(compare_versions("v2.0.0-alpha", "v2.0.0-beta").unwrap() < 0.0);
    assert_eq!(compare_versions("2.0.0", "v2.0.0"), Some(0.0));
    assert_eq!(compare_versions("nightly", "v2.0.0"), None);
}

// --- ensurePeerParty on Linux -----------------------------------------------------------------------------------

fn elf() -> Vec<u8> {
    program(&[0x7f, 0x45, 0x4c, 0x46], 3, 3000)
}

/// `checksum`: None for the right one.
fn app_image_release(body: Vec<u8>, checksum: Option<String>, newer: Vec<Value>) -> Fetch {
    let checksum = checksum.unwrap_or_else(|| format!("{}  {APPIMAGE_NAME}\n", sha(&body)));
    fetch_of(move |url| {
        if url == RELEASES_URL {
            let mut list = newer.clone();
            list.push(json!({
                "tag_name": "v2.0.0-beta.1",
                "assets": [
                    {
                        "name": "peerparty.exe",
                        "browser_download_url": "https://dl/peerparty.exe",
                        "size": 9
                    },
                    {
                        "name": APPIMAGE_NAME,
                        "browser_download_url": format!("https://dl/{APPIMAGE_NAME}"),
                        "size": body.len(),
                        "digest": format!("sha256:{}", sha(&body))
                    },
                    {
                        "name": format!("{APPIMAGE_NAME}.sha256"),
                        "browser_download_url": format!("https://dl/{APPIMAGE_NAME}.sha256"),
                        "size": 120
                    }
                ]
            }));
            return Ok(FetchResponse::new(200, Value::Array(list).to_string()));
        }
        if url.ends_with(".sha256") {
            return Ok(FetchResponse::new(200, checksum.clone()));
        }
        if url.ends_with(APPIMAGE_NAME) {
            return Ok(FetchResponse::new(200, body.clone()));
        }
        Ok(FetchResponse::new(404, ""))
    })
}

fn linux_scratch() -> (TempDir, PathBuf) {
    let d = tempfile::Builder::new()
        .prefix("playout-pp-linux-")
        .tempdir()
        .expect("temp dir");
    let dir = d.path().join("PeerParty");
    (d, dir)
}

#[tokio::test]
async fn installs_the_checked_appimage_and_makes_it_executable() {
    let (_keep, dir) = linux_scratch();
    let got = ensure_peer_party(
        &deps(&dir, "linux", false, app_image_release(elf(), None, vec![])),
        EnsurePeerPartyOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        got,
        EnsuredPeerParty {
            exe: dir.join(APPIMAGE_NAME),
            tag: "v2.0.0-beta.1".to_string()
        }
    );
    assert_eq!(std::fs::read(dir.join(APPIMAGE_NAME)).unwrap(), elf());
    assert!(!dir.join("peerparty.exe").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join(APPIMAGE_NAME))
            .unwrap()
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0);
    }
}

#[tokio::test]
async fn installs_the_2_0_beta_appimage_when_a_windows_only_1_x_patch_was_published_after_it() {
    let (_keep, dir) = linux_scratch();
    let patch = json!({
        "tag_name": "v1.5.5",
        "published_at": "2026-12-20T00:00:00Z",
        "assets": [{ "name": "peerparty.exe", "browser_download_url": "https://dl/peerparty.exe", "size": 9 }]
    });
    let got = ensure_peer_party(
        &deps(
            &dir,
            "linux",
            false,
            app_image_release(elf(), None, vec![patch]),
        ),
        EnsurePeerPartyOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(got.tag, "v2.0.0-beta.1");
    assert_eq!(std::fs::read(dir.join(APPIMAGE_NAME)).unwrap(), elf());
}

#[tokio::test]
async fn refuses_an_appimage_that_is_not_a_linux_program_or_fails_its_checksum() {
    let (_keep, dir) = linux_scratch();
    let exe = program(b"MZ", 3, 3000);
    let err = ensure_peer_party(
        &deps(&dir, "linux", false, app_image_release(exe, None, vec![])),
        EnsurePeerPartyOptions::default(),
    )
    .await
    .expect_err("not a Linux program");
    assert!(err.to_string().contains("Linux program"), "{err}");
    let err = ensure_peer_party(
        &deps(
            &dir,
            "linux",
            false,
            app_image_release(
                elf(),
                Some(format!("{}  {APPIMAGE_NAME}", sha("other"))),
                vec![],
            ),
        ),
        EnsurePeerPartyOptions::default(),
    )
    .await
    .expect_err("the checksum does not match");
    assert!(err.to_string().contains("failed its check"), "{err}");
    assert_eq!(peer_party_asset(Some("linux")).name, APPIMAGE_NAME);
    assert_eq!(peer_party_asset(Some("win32")).name, "peerparty.exe");
}
