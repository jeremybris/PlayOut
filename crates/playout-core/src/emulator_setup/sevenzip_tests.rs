use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt;
use sha2::{Digest, Sha256};

use super::download::HttpDeps;
use super::sevenzip::{ensure_seven_zip_with, DownloadFn, SEVEN_ZIP};
use super::types::ResolvedDownload;
use crate::logger::Logger;

/// The mocked `downloadFile`: writes 7zr.exe after a moment, counting its calls and keeping what it was asked for.
struct Mock {
    download: DownloadFn,
    calls: Arc<AtomicUsize>,
    asked: Arc<Mutex<Vec<ResolvedDownload>>>,
}

fn mock() -> Mock {
    let calls = Arc::new(AtomicUsize::new(0));
    let asked: Arc<Mutex<Vec<ResolvedDownload>>> = Arc::new(Mutex::new(Vec::new()));
    let (counted, recorded) = (calls.clone(), asked.clone());
    let download: DownloadFn =
        Arc::new(move |d: ResolvedDownload, to: PathBuf, _deps: HttpDeps| {
            counted.fetch_add(1, Ordering::SeqCst);
            recorded.lock().unwrap().push(d);
            async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let path = to.join("7zr.exe");
                tokio::fs::write(&path, "downloaded").await?;
                anyhow::Ok(path)
            }
            .boxed()
        });
    Mock {
        download,
        calls,
        asked,
    }
}

fn deps() -> HttpDeps {
    HttpDeps::new(Logger::silent())
}

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-7z-")
        .tempdir()
        .unwrap()
}

#[test]
fn pins_7_zip_26_06_from_the_official_github_release() {
    assert_eq!(
        SEVEN_ZIP.url,
        "https://github.com/ip7z/7zip/releases/download/26.06/7zr.exe"
    );
    assert_eq!(SEVEN_ZIP.size, Some(600064));
    assert_eq!(
        SEVEN_ZIP.sha256.as_deref(),
        Some("e80db2dad715a6c5adabe292d31ed54e11f4e9b99ca349827b50573b175891bc")
    );
}

#[tokio::test]
async fn downloads_once_for_concurrent_callers() {
    let dir = temp_dir();
    let m = mock();
    let first = ensure_seven_zip_with(dir.path(), deps(), SEVEN_ZIP.clone(), m.download.clone());
    let second = ensure_seven_zip_with(dir.path(), deps(), SEVEN_ZIP.clone(), m.download.clone());
    let (a, b) = tokio::join!(first, second);
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a, dir.path().join("7zr.exe"));
    assert_eq!(b, a);
    assert_eq!(m.calls.load(Ordering::SeqCst), 1);
    assert_eq!(m.asked.lock().unwrap()[0], *SEVEN_ZIP);
}

#[tokio::test]
async fn a_download_that_panics_fails_every_caller_and_the_next_call_starts_afresh() {
    let dir = temp_dir();
    let broken: DownloadFn = Arc::new(|_, _, _| {
        async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            if true {
                panic!("broken download");
            }
            anyhow::Ok(PathBuf::new())
        }
        .boxed()
    });
    let first = ensure_seven_zip_with(dir.path(), deps(), SEVEN_ZIP.clone(), broken.clone());
    let second = ensure_seven_zip_with(dir.path(), deps(), SEVEN_ZIP.clone(), broken);
    // Both are told: a waiter of a job that is gone would wait for ever.
    let both = async { tokio::join!(first, second) };
    let (a, b) = tokio::time::timeout(Duration::from_secs(10), both)
        .await
        .expect("both callers get an answer");
    assert!(a.unwrap_err().to_string().contains("broken download"));
    assert!(b.unwrap_err().to_string().contains("broken download"));
    let m = mock();
    ensure_seven_zip_with(dir.path(), deps(), SEVEN_ZIP.clone(), m.download.clone())
        .await
        .unwrap();
    assert_eq!(m.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn downloads_again_when_the_file_on_disk_is_not_the_pinned_one() {
    let dir = temp_dir();
    let m = mock();
    std::fs::write(dir.path().join("7zr.exe"), "tampered").unwrap();
    ensure_seven_zip_with(dir.path(), deps(), SEVEN_ZIP.clone(), m.download.clone())
        .await
        .unwrap();
    assert_eq!(m.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn reuses_a_file_whose_hash_matches() {
    let dir = temp_dir();
    let m = mock();
    let content = b"fake 7zr";
    std::fs::write(dir.path().join("7zr.exe"), content).unwrap();
    // The original swapped SEVEN_ZIP.sha256 for the test; here the pinned file is a parameter.
    let pinned = ResolvedDownload {
        sha256: Some(hex::encode(Sha256::digest(content))),
        ..SEVEN_ZIP.clone()
    };
    let exe = ensure_seven_zip_with(dir.path(), deps(), pinned, m.download.clone())
        .await
        .unwrap();
    assert_eq!(exe, dir.path().join("7zr.exe"));
    assert_eq!(m.calls.load(Ordering::SeqCst), 0);
}
