// Port of src/main/scrapers/image-cache.test.ts. The TS stubbed the global `fetch` and the logger; here http.rs's
// transport seam is stubbed and the log lines are read by a subscriber of the test's thread.
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::types::MediaKind;
use regex::Regex;

use super::http::{set_fetch_for_tests, FetchRequest, FetchResponse, Gate};
use super::image_cache::{create_image_cache, safe_game_id, CreateImageCacheDeps, ImageCache};
use super::types::{ImageCacheRemoveOptions, MediaPolicy};
use crate::logger::{create_logger, Logger};

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-media-")
        .tempdir()
        .expect("temp dir")
}

fn cache_with(dir: &Path, log: Logger) -> ImageCache {
    create_image_cache(CreateImageCacheDeps {
        dir: dir.to_path_buf(),
        log,
    })
}

fn cache_in(dir: &Path) -> ImageCache {
    cache_with(dir, Logger::silent())
}

fn response(status: u16, body: &[u8], headers: &[(&str, &str)]) -> FetchResponse {
    FetchResponse {
        status,
        headers: headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
        body: body.to_vec(),
        ..Default::default()
    }
}

fn image(content_type: &str) -> FetchResponse {
    response(200, &[7u8; 200], &[("content-type", content_type)])
}

/// The installed fetch stub: the requests it saw. Dropping it removes the stub.
struct FetchMock {
    calls: Arc<Mutex<Vec<FetchRequest>>>,
}

impl FetchMock {
    fn calls(&self) -> Vec<FetchRequest> {
        self.calls.lock().clone()
    }
}

impl Drop for FetchMock {
    fn drop(&mut self) {
        set_fetch_for_tests(None);
    }
}

/// Answers in order; the last one goes on answering.
fn stub_fetch(answers: Vec<FetchResponse>) -> FetchMock {
    let calls: Arc<Mutex<Vec<FetchRequest>>> = Arc::default();
    let recorded = calls.clone();
    let answers = Mutex::new(VecDeque::from(answers));
    set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
        recorded.lock().push(request);
        let mut answers = answers.lock();
        let answer = if answers.len() > 1 {
            answers.pop_front()
        } else {
            answers.front().cloned()
        }
        .expect("an answer");
        async move { Ok(answer) }.boxed()
    })));
    FetchMock { calls }
}

#[derive(Clone, Default)]
struct CaptureSubscriber {
    lines: Arc<Mutex<Vec<(tracing::Level, String)>>>,
}

struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl tracing::Subscriber for CaptureSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.lines
            .lock()
            .push((*event.metadata().level(), visitor.0));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

fn assert_url(url: Option<&str>, pattern: &str) {
    let url = url.expect("a media URL");
    assert!(
        Regex::new(pattern).expect("regex").is_match(url),
        "{url} does not match {pattern}"
    );
}

/// `cache.resolve(new URL(url).pathname)`
fn file_of(cache: &ImageCache, url: &str) -> std::path::PathBuf {
    let parsed = url::Url::parse(url).expect("a URL");
    cache.resolve(parsed.path()).expect("a file in the cache")
}

/// `(await fs.readdir(dir)).sort()`
fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("a folder")
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .to_string_lossy()
                .into()
        })
        .collect();
    names.sort();
    names
}

/// `a.png` and `a.jpg` in the folder, as the paths of both.
fn sources(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let (png, jpg) = (dir.join("a.png"), dir.join("a.jpg"));
    std::fs::write(&png, [1u8; 200]).expect("write");
    std::fs::write(&jpg, [2u8; 200]).expect("write");
    (png, jpg)
}

#[test]
fn maps_game_ids_to_safe_folder_names() {
    assert_eq!(safe_game_id("steam:620"), "steam_620");
    assert_eq!(safe_game_id("rom:snes:Ab_-1"), "rom_snes_Ab_-1");
}

#[tokio::test]
async fn imports_local_files_and_resolves_their_media_urls() {
    let dir = temp_dir();
    let cache = cache_in(dir.path());
    let src = dir.path().join("src.png");
    std::fs::write(&src, [1u8; 200]).unwrap();
    let url = cache
        .import_local("steam:620", MediaKind::Cover, &src, None)
        .await;
    assert_url(
        url.as_deref(),
        r"^media://cache/steam_620/cover\.png\?v=\d+$",
    );
    let file = file_of(&cache, &url.unwrap());
    assert_eq!(file, dir.path().join("steam_620").join("cover.png"));
    assert_eq!(std::fs::metadata(file).unwrap().len(), 200);
}

#[tokio::test]
async fn replaces_variants_of_the_same_kind() {
    let dir = temp_dir();
    let cache = cache_in(dir.path());
    let (png, jpg) = sources(dir.path());
    cache
        .import_local("g:1", MediaKind::Cover, &png, None)
        .await;
    cache
        .import_local("g:1", MediaKind::Cover, &jpg, None)
        .await;
    assert_eq!(entries(&dir.path().join("g_1")), ["cover.jpg"]);
}

#[tokio::test]
async fn keeps_a_hosts_copy_and_a_lookups_image_of_the_same_kind_side_by_side_and_removes_both_with_the_kind(
) {
    let dir = temp_dir();
    let cache = cache_in(dir.path());
    let (png, jpg) = sources(dir.path());
    let lookup = cache
        .import_local("g:1", MediaKind::Cover, &png, None)
        .await;
    let host = cache
        .import_host_copy("g:1", MediaKind::Cover, &jpg, None)
        .await;
    let shot = cache
        .import_host_copy("g:1", MediaKind::Screenshot, &jpg, Some(2))
        .await;
    assert_url(host.as_deref(), r"/g_1/cover-host\.jpg\?v=\d+$");
    assert_url(shot.as_deref(), r"/g_1/screenshot-2-host\.jpg\?v=\d+$");
    // Neither write deleted the other's file: both URLs still resolve to a file.
    for url in [lookup, host, shot] {
        assert!(file_of(&cache, &url.unwrap()).is_file());
    }
    cache
        .remove("g:1", Some(MediaKind::Cover), None)
        .await
        .unwrap();
    assert_eq!(entries(&dir.path().join("g_1")), ["screenshot-2-host.jpg"]);
}

#[tokio::test]
async fn keeps_the_existing_file_when_the_new_write_fails() {
    let dir = temp_dir();
    let cache = cache_in(dir.path());
    let (png, jpg) = sources(dir.path());
    let url = cache
        .import_local("g:1", MediaKind::Cover, &png, None)
        .await;
    // A folder where the tmp file would go makes the write fail, like a locked tmp file.
    let game_dir = dir.path().join("g_1");
    std::fs::create_dir(game_dir.join(format!("cover.jpg.{}.tmp", std::process::id()))).unwrap();
    assert_eq!(
        cache
            .import_local("g:1", MediaKind::Cover, &jpg, None)
            .await,
        None
    );
    let file = file_of(&cache, &url.unwrap());
    assert_eq!(std::fs::metadata(file).unwrap().len(), 200);
    assert!(entries(&game_dir).contains(&"cover.png".to_string()));
}

#[tokio::test]
async fn keeps_custom_art_under_its_own_name_out_of_the_way_of_scraped_writes_and_removals() {
    let dir = temp_dir();
    let cache = cache_in(dir.path());
    let (own, scraped) = sources(dir.path());
    let game_dir = dir.path().join("g_1");
    let custom = cache.import_custom("g:1", MediaKind::Cover, &own).await;
    assert_url(
        custom.as_deref(),
        r"^media://cache/g_1/custom-cover\.png\?v=\d+$",
    );
    // The cover-lane download that was in flight lands next to it and takes nothing away.
    cache
        .import_local("g:1", MediaKind::Cover, &scraped, None)
        .await;
    assert_eq!(entries(&game_dir), ["cover.jpg", "custom-cover.png"]);
    cache
        .remove("g:1", Some(MediaKind::Cover), None)
        .await
        .unwrap();
    assert_eq!(entries(&game_dir), ["custom-cover.png"]);
    cache
        .remove(
            "g:1",
            Some(MediaKind::Cover),
            Some(ImageCacheRemoveOptions { custom: Some(true) }),
        )
        .await
        .unwrap();
    assert!(entries(&game_dir).is_empty());
}

#[tokio::test(start_paused = true)]
async fn retries_throttled_downloads_429_and_5xx_and_gives_up_on_other_errors() {
    let dir = temp_dir();
    let capture = CaptureSubscriber::default();
    let lines = capture.lines.clone();
    let log = create_logger("image-cache-test");
    let _capture = tracing::subscriber::set_default(capture);
    let mock = stub_fetch(vec![
        response(429, b"slow down", &[("retry-after", "0")]),
        image("image/png"),
        response(404, b"gone", &[]),
        response(200, b"NOMEDIA", &[]),
    ]);
    let cache = cache_with(dir.path(), log);
    let url = cache
        .import_remote(
            "rom:snes:a",
            MediaKind::Cover,
            "https://api.screenscraper.fr/api2/mediaJeu.php?jeuid=3&media=box-2D(us)&sspassword=pw",
            None,
            None,
        )
        .await;
    assert_url(
        url.as_deref(),
        r"^media://cache/rom_snes_a/cover\.png\?v=\d+$",
    );
    assert_eq!(mock.calls().len(), 2);
    assert!(mock.calls()[0]
        .header("user-agent")
        .is_some_and(|agent| agent.starts_with("PlayOut/")));

    let hero = "https://cdn.example/hero.jpg";
    assert_eq!(
        cache
            .import_remote("rom:snes:a", MediaKind::Hero, hero, None, None)
            .await,
        None
    );
    assert_eq!(mock.calls().len(), 3);
    // A 404 is the expected answer for a direct URL that does not exist: debug, never a warning per miss.
    let lines = lines.lock().clone();
    let said = |level: tracing::Level, text: &str| {
        lines
            .iter()
            .any(|(l, line)| *l == level && line.contains(text))
    };
    assert!(said(tracing::Level::DEBUG, "404"));
    assert!(!said(tracing::Level::WARN, "404"));
    assert!(!said(tracing::Level::WARN, "sspassword=pw"));
    assert!(!said(tracing::Level::DEBUG, "sspassword=pw"));
    // ScreenScraper answers a tiny text body with 200 when the media does not exist.
    let logo = "https://cdn.example/logo.png";
    assert_eq!(
        cache
            .import_remote("rom:snes:a", MediaKind::Logo, logo, None, None)
            .await,
        None
    );
}

/// A policy that counts what `on_network_error` was told.
fn counting_policy(base: MediaPolicy) -> (MediaPolicy, Arc<AtomicUsize>) {
    let told = Arc::new(AtomicUsize::new(0));
    let count = told.clone();
    let policy = MediaPolicy {
        on_network_error: Some(Arc::new(move |_url: &str, _status| {
            count.fetch_add(1, Ordering::SeqCst);
        })),
        ..base
    };
    (policy, told)
}

#[tokio::test]
async fn status_tells_on_network_error() {
    for (status, told) in [
        (400, false),
        (404, false),
        (410, false),
        (403, true),
        (429, true),
        (503, true),
    ] {
        let dir = temp_dir();
        let _mock = stub_fetch(vec![response(status, b"no", &[("retry-after", "0")])]);
        let (policy, count) = counting_policy(MediaPolicy {
            retries: Some(0),
            ..Default::default()
        });
        let cache = cache_in(dir.path());
        let url = "https://cdn.example/a.jpg";
        assert_eq!(
            cache
                .import_remote("g:1", MediaKind::Cover, url, None, Some(&policy))
                .await,
            None
        );
        assert_eq!(count.load(Ordering::SeqCst), usize::from(told), "{status}");
    }
}

#[tokio::test]
async fn runs_downloads_through_the_policy_gate_so_they_share_the_api_thread_allowance() {
    let dir = temp_dir();
    let mock = stub_fetch(vec![image("image/jpeg")]);
    let gate = Arc::new(Gate::new(1));
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let held = tokio::spawn({
        let gate = gate.clone();
        async move {
            gate.run(|| async {
                let _ = released.await;
            })
            .await;
        }
    });
    let cache = cache_in(dir.path());
    let gated = tokio::spawn({
        let (cache, gate) = (cache.clone(), gate.clone());
        async move {
            let policy = MediaPolicy {
                gate: Some(gate),
                ..Default::default()
            };
            let url = "https://api.example/a.jpg";
            cache
                .import_remote("g:1", MediaKind::Cover, url, None, Some(&policy))
                .await
        }
    });
    let free = cache
        .import_remote(
            "g:1",
            MediaKind::Hero,
            "https://cdn.example/b.jpg",
            None,
            None,
        )
        .await;
    assert_url(free.as_deref(), r"hero\.jpg");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(mock.calls().len(), 1);
    assert_eq!(gate.running(), 1);
    release.send(()).unwrap();
    held.await.unwrap();
    assert_url(gated.await.unwrap().as_deref(), r"cover\.jpg");
    assert_eq!(mock.calls().len(), 2);
    assert_eq!(gate.running(), 0);
}

#[tokio::test]
async fn never_saves_an_html_page_as_art_when_only_an_image_will_do() {
    let dir = temp_dir();
    let cache = cache_in(dir.path());
    let page = "<html>quota exceeded</html>".repeat(10);
    let mock = stub_fetch(vec![response(
        200,
        page.as_bytes(),
        &[("content-type", "text/html")],
    )]);
    let image_only = MediaPolicy {
        image_only: Some(true),
        ..Default::default()
    };
    let (policy, told) = counting_policy(image_only.clone());
    assert_eq!(
        cache
            .import_steam_thumbnail("steam:1", "k", "https://drive/x", Some(&policy))
            .await,
        None
    );
    assert_eq!(told.load(Ordering::SeqCst), 1);
    assert!(entries(dir.path()).is_empty());
    drop(mock);
    let _mock = stub_fetch(vec![image("image/jpeg")]);
    let url = cache
        .import_steam_thumbnail("steam:1", "k", "https://drive/x", Some(&image_only))
        .await;
    assert_url(url.as_deref(), r"steam_1/steam-thumb-k\.jpg");
}

#[test]
fn rejects_traversal_and_unknown_paths() {
    let dir = temp_dir();
    let cache = cache_in(dir.path());
    assert_eq!(cache.resolve("/../secret.txt"), None);
    assert_eq!(cache.resolve("/a/../../x"), None);
    assert_eq!(cache.resolve(""), None);
    assert_eq!(
        cache.resolve("/steam_620/cover.jpg"),
        Some(dir.path().join("steam_620").join("cover.jpg"))
    );
}
