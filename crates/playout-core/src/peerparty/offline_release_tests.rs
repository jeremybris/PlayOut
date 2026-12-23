//! Port of `src/main/peerparty/offline-release.test.ts`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;

use flate2::write::GzEncoder;
use flate2::Compression;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::peerparty::PeerPartyProgress;
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::offline_release::{
    ensure_offline_peer_party, offline_asset, read_offline_record, release_commit,
    EnsuredOfflinePeerParty, OfflineAssetKind, OfflineEnsureOptions, OfflineEnsureReason,
    OfflineReleaseDeps, OFFLINE_RECORD_NAME, OFFLINE_RELEASE_URL,
};
use super::release::UPDATE_CHECK_MS;
use crate::logger::Logger;
use crate::metadata_cloud::github::{Fetch, FetchRequest, FetchResponse};
use crate::util::fs::RenameFn;
use crate::util::tar_fixture::{tar, TarEntry};

fn sha(b: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(b.as_ref()))
}

fn exe_bytes() -> Vec<u8> {
    let mut bytes = b"MZ".to_vec();
    bytes.extend(std::iter::repeat_n(7u8, 4000));
    bytes
}

fn elf_bytes() -> Vec<u8> {
    let mut bytes = vec![0x7f, 0x45, 0x4c, 0x46];
    bytes.extend(std::iter::repeat_n(3u8, 3000));
    bytes
}

/// A newer Windows build.
fn newer_exe() -> Vec<u8> {
    let mut bytes = b"MZ".to_vec();
    bytes.extend(std::iter::repeat_n(9u8, 4100));
    bytes
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes).expect("gzip");
    encoder.finish().expect("gzip")
}

fn tarball(entries: Option<Vec<TarEntry>>) -> Vec<u8> {
    let entries = entries.unwrap_or_else(|| {
        vec![
            TarEntry::of_type("peerparty-linux-x86_64/", '5'),
            TarEntry::file("peerparty-linux-x86_64/peerparty", elf_bytes()),
            TarEntry::file("peerparty-linux-x86_64/peerparty.exe", exe_bytes()),
            TarEntry::file("peerparty-linux-x86_64/THIRD-PARTY-NOTICES.md", "# notices"),
        ]
    });
    gzip(&tar(&entries, None))
}

/// What the fake GitHub answers with. `checksum` / `digest`: None = the right one, `Some(None)` = none at all.
#[derive(Default, Clone)]
struct GithubOptions {
    platform: Option<&'static str>,
    asset: Option<Vec<u8>>,
    name: Option<&'static str>,
    checksum: Option<Option<String>>,
    digest: Option<Option<String>>,
    size: Option<i64>,
    draft: Option<bool>,
    status: Option<u16>,
}

type Calls = Arc<Mutex<Vec<String>>>;

/// A fake GitHub with the fork's nightly release (one asset for the system, its .sha256 and the notices).
fn github(options: GithubOptions) -> (Fetch, Calls) {
    let kind = offline_asset(Some(options.platform.unwrap_or("win32")));
    let bytes = options.asset.clone().unwrap_or_else(|| {
        if kind.kind == OfflineAssetKind::Tar {
            tarball(None)
        } else {
            exe_bytes()
        }
    });
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let http: Fetch = Arc::new(move |request: FetchRequest| {
        let url = request.url;
        seen.lock().push(url.clone());
        let answer: anyhow::Result<FetchResponse> = (|| {
            if url == OFFLINE_RELEASE_URL {
                if let Some(status) = options.status {
                    return Ok(FetchResponse::new(status, "{}"));
                }
                let mut assets = vec![json!({
                    "name": kind.name,
                    "browser_download_url": format!("https://dl/{}", kind.name),
                    "size": options.size.unwrap_or(bytes.len() as i64),
                    "digest": match &options.digest {
                        None => Value::String(format!("sha256:{}", sha(&bytes))),
                        Some(None) => Value::Null,
                        Some(Some(digest)) => Value::String(digest.clone()),
                    }
                })];
                if options.checksum != Some(None) {
                    assets.push(json!({
                        "name": kind.checksum,
                        "browser_download_url": format!("https://dl/{}", kind.checksum),
                        "size": 96
                    }));
                }
                assets.push(json!({
                    "name": "THIRD-PARTY-NOTICES.md",
                    "browser_download_url": "https://dl/n",
                    "size": 9
                }));
                return Ok(FetchResponse::new(
                    200,
                    json!({
                        "tag_name": "nightly",
                        "name": options.name.unwrap_or("PeerParty Nightly (111f72c)"),
                        "prerelease": true,
                        "draft": options.draft.unwrap_or(false),
                        "assets": assets
                    })
                    .to_string(),
                ));
            }
            if url.ends_with(".sha256") {
                let text = match &options.checksum {
                    Some(Some(text)) => text.clone(),
                    _ => format!("{}  {}\n", sha(&bytes), kind.name),
                };
                return Ok(FetchResponse::new(200, text));
            }
            if url == format!("https://dl/{}", kind.name) {
                return Ok(FetchResponse::new(200, bytes.clone()));
            }
            Ok(FetchResponse::new(404, ""))
        })();
        async move { answer }.boxed()
    });
    (http, calls)
}

/// A scratch folder (removed when dropped) and the `PeerPartyOffline` path inside it (not made yet).
fn scratch() -> (TempDir, PathBuf) {
    let tmp = tempfile::Builder::new()
        .prefix("playout-pp-offline-")
        .tempdir()
        .expect("a temp folder");
    let dir = tmp.path().join("PeerPartyOffline");
    (tmp, dir)
}

fn names(dir: &Path) -> Vec<String> {
    match fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|e| {
                e.expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Download or unpacked part files left in the folder.
fn leftovers(dir: &Path) -> Vec<String> {
    let pattern = Regex::new(r"\.(download|part|old)$").expect("pattern");
    names(dir)
        .into_iter()
        .filter(|f| pattern.is_match(f))
        .collect()
}

fn busy_fn(busy: bool) -> super::release::BusyFn {
    Arc::new(move || async move { busy }.boxed())
}

fn deps(dir: &Path, platform: &str, busy: bool, fetch: Fetch) -> OfflineReleaseDeps {
    OfflineReleaseDeps {
        dir: dir.to_path_buf(),
        platform: Some(platform.to_string()),
        log: Logger::silent(),
        busy: busy_fn(busy),
        on_progress: None,
        fetch: Some(fetch),
        now: None,
        rename: None,
    }
}

/// The same, on a clock the test moves.
fn deps_at(dir: &Path, busy: bool, fetch: Fetch, clock: &Arc<AtomicI64>) -> OfflineReleaseDeps {
    let clock = clock.clone();
    OfflineReleaseDeps {
        now: Some(Arc::new(move || clock.load(Ordering::SeqCst))),
        ..deps(dir, "win32", busy, fetch)
    }
}

fn refresh() -> OfflineEnsureOptions {
    OfflineEnsureOptions {
        reason: OfflineEnsureReason::Refresh,
        force: None,
        game_id: None,
    }
}

fn forced() -> OfflineEnsureOptions {
    OfflineEnsureOptions {
        force: Some(true),
        ..refresh()
    }
}

fn play(game_id: Option<&str>) -> OfflineEnsureOptions {
    OfflineEnsureOptions {
        reason: OfflineEnsureReason::Play,
        force: None,
        game_id: game_id.map(str::to_string),
    }
}

/// `new Date(ms).toISOString()`.
fn iso(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .expect("a time")
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `Date.parse('2026-12-20T10:00:00Z')`.
fn start_time() -> i64 {
    chrono::DateTime::parse_from_rfc3339("2026-12-20T10:00:00Z")
        .expect("a time")
        .timestamp_millis()
}

fn count(calls: &Calls, url: &str) -> usize {
    calls.lock().iter().filter(|u| u.as_str() == url).count()
}

const EXE_URL: &str = "https://dl/peerparty.exe";

// describe('releaseCommit')

#[test]
fn reads_the_commit_from_the_release_name() {
    assert_eq!(
        release_commit(Some("PeerParty Nightly (111f72c)")).as_deref(),
        Some("111f72c")
    );
    assert_eq!(release_commit(Some("PeerParty Nightly")), None);
    assert_eq!(release_commit(None), None);
}

// describe('ensureOfflinePeerParty on Windows')

#[tokio::test]
async fn downloads_checks_checksum_file_and_digest_and_installs_the_nightly_build() {
    let (_tmp, dir) = scratch();
    let progress: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (http, calls) = github(GithubOptions::default());
    let phases = progress.clone();
    let got = ensure_offline_peer_party(
        &OfflineReleaseDeps {
            on_progress: Some(Arc::new(move |p: PeerPartyProgress| {
                phases.lock().push(p.phase.as_str().to_string())
            })),
            ..deps(&dir, "win32", false, http.clone())
        },
        play(Some("g")),
    )
    .await
    .expect("installed");
    assert_eq!(
        got,
        EnsuredOfflinePeerParty {
            exe: dir.join("peerparty.exe"),
            name: Some("PeerParty Nightly (111f72c)".to_string()),
        }
    );
    assert_eq!(
        fs::read(dir.join("peerparty.exe")).expect("the exe"),
        exe_bytes()
    );
    assert_eq!(
        *progress.lock(),
        ["checking", "downloading", "verifying", "installing"]
    );
    let record = read_offline_record(&dir).await.expect("a record");
    assert_eq!(record.tag, "nightly");
    assert_eq!(record.commit.as_deref(), Some("111f72c"));
    assert_eq!(record.asset_sha256, sha(exe_bytes()));
    assert_eq!(record.sha256, sha(exe_bytes()));
    assert_eq!(record.size, exe_bytes().len() as i64);
    assert_eq!(leftovers(&dir), Vec::<String>::new());
    // Play with a copy there never asks GitHub.
    calls.lock().clear();
    ensure_offline_peer_party(&deps(&dir, "win32", false, http), play(None))
        .await
        .expect("the copy there");
    assert_eq!(*calls.lock(), Vec::<String>::new());
}

/// `it.each(...)('refuses %s (nothing installed)')`.
async fn refuses_nothing_installed(options: GithubOptions, message: &str) {
    let (_tmp, dir) = scratch();
    let (http, _calls) = github(options);
    let err = ensure_offline_peer_party(&deps(&dir, "win32", false, http), refresh())
        .await
        .expect_err("refused");
    assert!(
        Regex::new(message)
            .expect("pattern")
            .is_match(&err.to_string()),
        "{err}"
    );
    assert!(!dir.join("peerparty.exe").exists());
    assert_eq!(leftovers(&dir), Vec::<String>::new());
}

#[tokio::test]
async fn refuses_a_github_digest_that_does_not_match_nothing_installed() {
    refuses_nothing_installed(
        GithubOptions {
            digest: Some(Some(format!("sha256:{}", sha("other")))),
            ..Default::default()
        },
        "GitHub",
    )
    .await;
}

#[tokio::test]
async fn refuses_a_checksum_file_that_does_not_match_nothing_installed() {
    refuses_nothing_installed(
        GithubOptions {
            checksum: Some(Some(format!("{}  peerparty.exe\n", sha("other")))),
            ..Default::default()
        },
        "sha256",
    )
    .await;
}

#[tokio::test]
async fn refuses_a_size_that_does_not_match_nothing_installed() {
    refuses_nothing_installed(
        GithubOptions {
            size: Some(exe_bytes().len() as i64 + 1),
            ..Default::default()
        },
        "bytes",
    )
    .await;
}

#[tokio::test]
async fn refuses_no_checksum_at_all_nothing_installed() {
    refuses_nothing_installed(
        GithubOptions {
            checksum: Some(None),
            digest: Some(None),
            ..Default::default()
        },
        "Could not check",
    )
    .await;
}

#[tokio::test]
async fn refuses_a_file_that_is_not_a_windows_program_nothing_installed() {
    refuses_nothing_installed(
        GithubOptions {
            asset: Some(b"ELF?not-a-program".to_vec()),
            ..Default::default()
        },
        "Windows",
    )
    .await;
}

#[tokio::test]
async fn refuses_a_draft_and_a_failed_lookup_when_nothing_is_there() {
    let (_tmp, dir) = scratch();
    let (draft, _) = github(GithubOptions {
        draft: Some(true),
        ..Default::default()
    });
    let err = ensure_offline_peer_party(&deps(&dir, "win32", false, draft), refresh())
        .await
        .expect_err("a draft");
    assert!(err.to_string().contains("not published"), "{err}");
    let (_tmp2, dir2) = scratch();
    let (failing, _) = github(GithubOptions {
        status: Some(500),
        ..Default::default()
    });
    let err = ensure_offline_peer_party(&deps(&dir2, "win32", false, failing), play(None))
        .await
        .expect_err("a failed lookup");
    assert!(err.to_string().contains("HTTP 500"), "{err}");
}

#[tokio::test]
async fn checks_at_most_daily_the_same_build_only_writes_the_check_time_a_new_one_replaces_it() {
    let (_tmp, dir) = scratch();
    let now = Arc::new(AtomicI64::new(start_time()));
    let (first_http, _) = github(GithubOptions::default());
    ensure_offline_peer_party(&deps_at(&dir, false, first_http, &now), refresh())
        .await
        .expect("installed");
    let first = read_offline_record(&dir).await.expect("a record");

    // Within a day: no call at all, unless forced.
    let (same, same_calls) = github(GithubOptions::default());
    now.fetch_add(UPDATE_CHECK_MS - 1, Ordering::SeqCst);
    ensure_offline_peer_party(&deps_at(&dir, false, same.clone(), &now), refresh())
        .await
        .expect("kept");
    assert_eq!(*same_calls.lock(), Vec::<String>::new());
    ensure_offline_peer_party(&deps_at(&dir, false, same, &now), forced())
        .await
        .expect("checked");
    assert_eq!(count(&same_calls, EXE_URL), 0);
    let checked = read_offline_record(&dir).await.expect("a record");
    assert_eq!(checked.checked_at, iso(now.load(Ordering::SeqCst)));
    assert_eq!(checked.installed_at, first.installed_at);

    // A day later the nightly was rebuilt: another digest, so it is downloaded.
    now.fetch_add(UPDATE_CHECK_MS, Ordering::SeqCst);
    let (rebuilt, _) = github(GithubOptions {
        asset: Some(newer_exe()),
        name: Some("PeerParty Nightly (2222222)"),
        ..Default::default()
    });
    let got = ensure_offline_peer_party(&deps_at(&dir, false, rebuilt, &now), refresh())
        .await
        .expect("updated");
    assert_eq!(got.name.as_deref(), Some("PeerParty Nightly (2222222)"));
    assert_eq!(
        fs::read(dir.join("peerparty.exe")).expect("the exe"),
        newer_exe()
    );
    assert_eq!(
        read_offline_record(&dir)
            .await
            .expect("a record")
            .commit
            .as_deref(),
        Some("2222222")
    );
    assert_eq!(leftovers(&dir), Vec::<String>::new());
}

#[tokio::test]
async fn keeps_the_copy_there_while_busy_when_a_check_fails_and_when_a_new_build_fails_its_check() {
    let (_tmp, dir) = scratch();
    let now = Arc::new(AtomicI64::new(start_time()));
    let (first_http, _) = github(GithubOptions::default());
    ensure_offline_peer_party(&deps_at(&dir, false, first_http, &now), refresh())
        .await
        .expect("installed");
    now.fetch_add(UPDATE_CHECK_MS * 2, Ordering::SeqCst);
    let (busy_http, busy_calls) = github(GithubOptions {
        asset: Some(newer_exe()),
        ..Default::default()
    });
    ensure_offline_peer_party(&deps_at(&dir, true, busy_http, &now), refresh())
        .await
        .expect("kept");
    assert_eq!(count(&busy_calls, EXE_URL), 0);
    assert_eq!(
        fs::read(dir.join("peerparty.exe")).expect("the exe"),
        exe_bytes()
    );

    let (failing, _) = github(GithubOptions {
        status: Some(503),
        ..Default::default()
    });
    let got = ensure_offline_peer_party(&deps_at(&dir, false, failing, &now), forced())
        .await
        .expect("kept");
    assert_eq!(got.exe, dir.join("peerparty.exe"));
    let (bad_digest, _) = github(GithubOptions {
        asset: Some(newer_exe()),
        digest: Some(Some(format!("sha256:{}", sha("x")))),
        ..Default::default()
    });
    let got = ensure_offline_peer_party(&deps_at(&dir, false, bad_digest, &now), forced())
        .await
        .expect("kept");
    assert_eq!(got.exe, dir.join("peerparty.exe"));
    assert_eq!(
        fs::read(dir.join("peerparty.exe")).expect("the exe"),
        exe_bytes()
    );
    assert_eq!(leftovers(&dir), Vec::<String>::new());
}

#[tokio::test]
async fn never_replaces_the_build_a_game_started_from_while_the_update_downloaded() {
    let (_tmp, dir) = scratch();
    let now = Arc::new(AtomicI64::new(start_time()));
    let (first_http, _) = github(GithubOptions::default());
    ensure_offline_peer_party(&deps_at(&dir, false, first_http, &now), refresh())
        .await
        .expect("installed");
    let before = read_offline_record(&dir).await;
    now.fetch_add(UPDATE_CHECK_MS * 2, Ordering::SeqCst);
    // Not busy when the check starts; a Play starts the copy there during the download.
    let busy = Arc::new(AtomicBool::new(false));
    let (base, _) = github(GithubOptions {
        asset: Some(newer_exe()),
        name: Some("PeerParty Nightly (2222222)"),
        ..Default::default()
    });
    let http: Fetch = {
        let busy = busy.clone();
        let base = base.clone();
        Arc::new(move |request: FetchRequest| {
            if request.url == EXE_URL {
                busy.store(true, Ordering::SeqCst);
            }
            base(request)
        })
    };
    let busy_deps = |fetch: Fetch| {
        let busy = busy.clone();
        OfflineReleaseDeps {
            busy: Arc::new(move || {
                let busy = busy.load(Ordering::SeqCst);
                async move { busy }.boxed()
            }),
            ..deps_at(&dir, false, fetch, &now)
        }
    };
    let got = ensure_offline_peer_party(&busy_deps(http), refresh())
        .await
        .expect("kept");
    assert_eq!(got.name.as_deref(), Some("PeerParty Nightly (111f72c)"));
    assert_eq!(
        fs::read(dir.join("peerparty.exe")).expect("the exe"),
        exe_bytes()
    );
    assert_eq!(read_offline_record(&dir).await, before);
    assert_eq!(leftovers(&dir), Vec::<String>::new());
    assert_eq!(
        names(&dir)
            .into_iter()
            .filter(|f| f.ends_with(".download"))
            .count(),
        0
    );
    // Once the game ended, the next check installs it.
    busy.store(false, Ordering::SeqCst);
    ensure_offline_peer_party(&busy_deps(base), refresh())
        .await
        .expect("updated");
    assert_eq!(
        fs::read(dir.join("peerparty.exe")).expect("the exe"),
        newer_exe()
    );
}

#[tokio::test]
async fn a_build_that_fails_its_check_waits_a_day_a_checksum_and_digest_that_disagree_are_not_downloaded(
) {
    let (_tmp, dir) = scratch();
    let now = Arc::new(AtomicI64::new(start_time()));
    let (first_http, _) = github(GithubOptions::default());
    ensure_offline_peer_party(&deps_at(&dir, false, first_http, &now), refresh())
        .await
        .expect("installed");
    now.fetch_add(UPDATE_CHECK_MS * 2, Ordering::SeqCst);
    let newer = newer_exe();
    // The asset is not the size GitHub gives: downloaded once, refused, and the check time written.
    let (broken, broken_calls) = github(GithubOptions {
        asset: Some(newer.clone()),
        size: Some(newer.len() as i64 + 5),
        ..Default::default()
    });
    ensure_offline_peer_party(&deps_at(&dir, false, broken.clone(), &now), refresh())
        .await
        .expect("kept");
    assert_eq!(count(&broken_calls, EXE_URL), 1);
    assert_eq!(
        read_offline_record(&dir)
            .await
            .expect("a record")
            .checked_at,
        iso(now.load(Ordering::SeqCst))
    );
    // An Offline Mode session ends an hour later: no new download.
    now.fetch_add(60 * 60_000, Ordering::SeqCst);
    ensure_offline_peer_party(&deps_at(&dir, false, broken, &now), refresh())
        .await
        .expect("kept");
    assert_eq!(count(&broken_calls, EXE_URL), 1);

    // A day later the .sha256 file and GitHub's digest disagree: known without downloading.
    now.fetch_add(UPDATE_CHECK_MS * 2, Ordering::SeqCst);
    let (half_uploaded, half_calls) = github(GithubOptions {
        asset: Some(newer),
        checksum: Some(Some(format!("{}  peerparty.exe\n", sha("old")))),
        ..Default::default()
    });
    ensure_offline_peer_party(&deps_at(&dir, false, half_uploaded, &now), refresh())
        .await
        .expect("kept");
    assert_eq!(count(&half_calls, EXE_URL), 0);
    assert_eq!(
        read_offline_record(&dir)
            .await
            .expect("a record")
            .checked_at,
        iso(now.load(Ordering::SeqCst))
    );
    assert_eq!(
        fs::read(dir.join("peerparty.exe")).expect("the exe"),
        exe_bytes()
    );
}

#[tokio::test]
async fn keeps_the_installed_builds_name_when_the_release_was_renamed_before_its_files_were_replaced(
) {
    let (_tmp, dir) = scratch();
    let now = Arc::new(AtomicI64::new(start_time()));
    let (first_http, _) = github(GithubOptions::default());
    ensure_offline_peer_party(&deps_at(&dir, false, first_http, &now), refresh())
        .await
        .expect("installed");
    now.fetch_add(UPDATE_CHECK_MS * 2, Ordering::SeqCst);
    // The new name is up, the old asset (same digest) still there.
    let (renamed, _) = github(GithubOptions {
        name: Some("PeerParty Nightly (3333333)"),
        ..Default::default()
    });
    let got = ensure_offline_peer_party(&deps_at(&dir, false, renamed, &now), refresh())
        .await
        .expect("kept");
    assert_eq!(got.name.as_deref(), Some("PeerParty Nightly (111f72c)"));
    let record = read_offline_record(&dir).await.expect("a record");
    assert_eq!(record.name, "PeerParty Nightly (111f72c)");
    assert_eq!(record.commit.as_deref(), Some("111f72c"));
    assert_eq!(record.checked_at, iso(now.load(Ordering::SeqCst)));
}

#[tokio::test]
async fn an_install_whose_record_cannot_be_written_is_still_used_and_the_record_is_rebuilt_next_time(
) {
    let (_tmp, dir) = scratch();
    // The record's place is taken by a folder: writing it fails.
    fs::create_dir_all(dir.join(OFFLINE_RECORD_NAME)).expect("the folder");
    let (http, _) = github(GithubOptions::default());
    let got = ensure_offline_peer_party(&deps(&dir, "win32", false, http), play(Some("g")))
        .await
        .expect("installed");
    assert_eq!(got.exe, dir.join("peerparty.exe"));
    assert_eq!(
        fs::read(dir.join("peerparty.exe")).expect("the exe"),
        exe_bytes()
    );
    // The same build: not downloaded again (the record is rebuilt from the program's hash).
    fs::remove_dir_all(dir.join(OFFLINE_RECORD_NAME)).expect("removed");
    let (again, again_calls) = github(GithubOptions::default());
    let second = ensure_offline_peer_party(&deps(&dir, "win32", false, again), refresh())
        .await
        .expect("kept");
    assert_eq!(count(&again_calls, EXE_URL), 0);
    assert_eq!(second.name.as_deref(), Some("PeerParty Nightly (111f72c)"));
    let record = read_offline_record(&dir).await.expect("a record");
    assert_eq!(record.asset_sha256, sha(exe_bytes()));
    assert_eq!(record.commit.as_deref(), Some("111f72c"));
}

#[tokio::test]
async fn removes_part_files_left_by_a_download_that_never_finished() {
    let (_tmp, dir) = scratch();
    fs::create_dir_all(&dir).expect("the folder");
    let stale = [
        "peerparty.exe.4242-0a1b2c3d4e5f.download".to_string(),
        "peerparty.1234-abcdef012345.part".to_string(),
        format!("{OFFLINE_RECORD_NAME}.99-0011aabb.tmp"),
        "peerparty.exe.old".to_string(),
    ];
    for f in &stale {
        fs::write(dir.join(f), "x").expect("write");
    }
    fs::write(dir.join("keep.txt"), "mine").expect("write");
    let (http, _) = github(GithubOptions::default());
    ensure_offline_peer_party(&deps(&dir, "win32", false, http), refresh())
        .await
        .expect("installed");
    for f in &stale {
        assert!(!dir.join(f).exists(), "{f}");
    }
    assert!(dir.join("keep.txt").exists());
}

#[tokio::test]
async fn runs_one_download_at_a_time_a_second_call_shares_it() {
    let (_tmp, dir) = scratch();
    let (http, calls) = github(GithubOptions::default());
    let d = deps(&dir, "win32", false, http);
    let (a, b) = tokio::join!(
        ensure_offline_peer_party(&d, refresh()),
        ensure_offline_peer_party(&d, play(Some("g")))
    );
    assert_eq!(a.expect("installed"), b.expect("shared"));
    assert_eq!(count(&calls, OFFLINE_RELEASE_URL), 1);
    assert_eq!(count(&calls, EXE_URL), 1);
}

/// Rust only: a TS promise runs without anyone waiting for it, a Rust future does not unless it is a task.
#[tokio::test]
async fn a_download_nobody_waits_for_any_more_still_ends() {
    let (_tmp, dir) = scratch();
    let (http, calls) = github(GithubOptions::default());
    let d = deps(&dir, "win32", false, http);
    // Asked, then dropped before the answer.
    assert!(ensure_offline_peer_party(&d, refresh())
        .now_or_never()
        .is_none());
    for _ in 0..1000 {
        if read_offline_record(&dir).await.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(read_offline_record(&dir).await.is_some());
    assert_eq!(
        fs::read(dir.join("peerparty.exe")).expect("the exe"),
        exe_bytes()
    );
    assert_eq!(count(&calls, EXE_URL), 1);
}

// describe('ensureOfflinePeerParty on Linux')

fn linux(asset: Option<Vec<u8>>) -> Fetch {
    github(GithubOptions {
        platform: Some("linux"),
        asset,
        ..Default::default()
    })
    .0
}

#[tokio::test]
async fn unpacks_peerparty_and_peerparty_exe_side_by_side_executable_with_the_notices() {
    let (_tmp, dir) = scratch();
    let got = ensure_offline_peer_party(&deps(&dir, "linux", false, linux(None)), refresh())
        .await
        .expect("installed");
    assert_eq!(got.exe, dir.join("peerparty"));
    assert_eq!(
        fs::read(dir.join("peerparty")).expect("the launcher"),
        elf_bytes()
    );
    assert_eq!(
        fs::read(dir.join("peerparty.exe")).expect("the exe"),
        exe_bytes()
    );
    assert_eq!(
        fs::read_to_string(dir.join("THIRD-PARTY-NOTICES.md")).expect("the notices"),
        "# notices"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |file: &str| {
            fs::metadata(dir.join(file))
                .expect("the file")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("peerparty"), 0o755);
        assert_eq!(mode("peerparty.exe"), 0o755);
    }
    let record = read_offline_record(&dir).await.expect("a record");
    assert_eq!(record.asset_sha256, sha(tarball(None)));
    assert_eq!(record.sha256, sha(elf_bytes()));
    assert_eq!(leftovers(&dir), Vec::<String>::new());
    assert!(!dir.join("peerparty-linux-x86_64").exists());
}

#[tokio::test]
async fn refuses_a_tarball_whose_program_is_not_a_linux_program_or_is_a_link_or_is_missing() {
    let link = TarEntry {
        linkname: Some("/bin/sh".to_string()),
        ..TarEntry::of_type("peerparty-linux-x86_64/peerparty", '2')
    };
    let cases: Vec<Vec<TarEntry>> = vec![
        vec![
            TarEntry::file("peerparty-linux-x86_64/peerparty", exe_bytes()),
            TarEntry::file("peerparty-linux-x86_64/peerparty.exe", exe_bytes()),
        ],
        vec![
            TarEntry::file("peerparty-linux-x86_64/peerparty", elf_bytes()),
            TarEntry::file("peerparty-linux-x86_64/peerparty.exe", elf_bytes()),
        ],
        vec![
            link,
            TarEntry::file("peerparty-linux-x86_64/peerparty.exe", exe_bytes()),
        ],
        vec![TarEntry::file(
            "peerparty-linux-x86_64/peerparty",
            elf_bytes(),
        )],
    ];
    for entries in cases {
        let (_tmp, dir) = scratch();
        let fetch = linux(Some(tarball(Some(entries))));
        assert!(
            ensure_offline_peer_party(&deps(&dir, "linux", false, fetch), refresh())
                .await
                .is_err()
        );
        assert!(!dir.join("peerparty").exists());
        assert_eq!(leftovers(&dir), Vec::<String>::new());
    }
}

#[tokio::test]
async fn updates_in_place_and_keeps_peerparty_data_a_failed_rename_puts_the_old_build_back() {
    let (_tmp, dir) = scratch();
    let now = Arc::new(AtomicI64::new(start_time()));
    let at = |fetch: Fetch, rename: Option<RenameFn>| {
        let clock = now.clone();
        OfflineReleaseDeps {
            now: Some(Arc::new(move || clock.load(Ordering::SeqCst))),
            rename,
            ..deps(&dir, "linux", false, fetch)
        }
    };
    ensure_offline_peer_party(&at(linux(None), None), refresh())
        .await
        .expect("installed");
    fs::create_dir_all(dir.join("peerparty-data")).expect("the folder");
    fs::write(
        dir.join("peerparty-data").join("ui.json"),
        "{\"mine\":true}",
    )
    .expect("write");

    let mut new_elf = elf_bytes();
    new_elf.extend_from_slice(b"v2");
    let mut new_exe = exe_bytes();
    new_exe.extend_from_slice(b"v2");
    let v2 = tarball(Some(vec![
        TarEntry::file("peerparty-linux-x86_64/peerparty", &new_elf),
        TarEntry::file("peerparty-linux-x86_64/peerparty.exe", &new_exe),
    ]));
    // The second file's rename fails: both files stay the old build.
    now.fetch_add(UPDATE_CHECK_MS * 2, Ordering::SeqCst);
    let failing: RenameFn = Arc::new(|from: &Path, to: &Path| {
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        async move {
            let text = from.to_string_lossy();
            if text.contains("peerparty.exe.") && text.ends_with(".part") {
                return Err(std::io::Error::other("disk full"));
            }
            tokio::fs::rename(&from, &to).await
        }
        .boxed()
    });
    ensure_offline_peer_party(&at(linux(Some(v2.clone())), Some(failing)), refresh())
        .await
        .expect("kept");
    assert_eq!(
        fs::read(dir.join("peerparty")).expect("the launcher"),
        elf_bytes()
    );
    assert_eq!(
        fs::read(dir.join("peerparty.exe")).expect("the exe"),
        exe_bytes()
    );
    assert_eq!(leftovers(&dir), Vec::<String>::new());

    ensure_offline_peer_party(&at(linux(Some(v2)), None), forced())
        .await
        .expect("updated");
    assert_eq!(
        fs::read(dir.join("peerparty")).expect("the launcher"),
        new_elf
    );
    assert_eq!(
        fs::read(dir.join("peerparty.exe")).expect("the exe"),
        new_exe
    );
    assert_eq!(
        fs::read_to_string(dir.join("peerparty-data").join("ui.json")).expect("ui.json"),
        "{\"mine\":true}"
    );
    // The notices are optional: a build without them still installs.
    assert!(dir.join(OFFLINE_RECORD_NAME).exists());
}
