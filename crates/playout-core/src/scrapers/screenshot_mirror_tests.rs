use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;
use serde_json::{json, Value};

use super::screenshot_mirror::{
    create_screenshot_mirror, DriveScreenshotMirror, MirrorEntry, MirroredScreenshot,
    ScreenshotMirror, ScreenshotMirrorDeps, SCREENSHOT_MANIFEST_NAME,
};
use crate::logger::Logger;

type Entries = Vec<(&'static str, String)>;

fn listing(entries: &[(&'static str, String)]) -> String {
    entries
        .iter()
        .map(|(id, name)| {
            format!(r#"<div id="entry-{id}"><div class="flip-entry-title">{name}</div></div>"#)
        })
        .collect()
}

const CDN: &str = "https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/620";
const KEY: &str = "AbCdEfGhIjKlMn_-";

/// The manifest's list of game 620.
fn manifest_list() -> Vec<MirroredScreenshot> {
    vec![
        MirroredScreenshot {
            thumbnail: format!("{CDN}/a.600x338.jpg?t=1"),
            full: format!("{CDN}/a.1920x1080.jpg?t=1"),
            drive: Some("f1".to_string()),
        },
        MirroredScreenshot {
            thumbnail: format!("{CDN}/b.600x338.jpg?t=1"),
            full: format!("{CDN}/b.1920x1080.jpg?t=1"),
            drive: None,
        },
    ]
}

fn manifest_of(shots: Value) -> String {
    json!({ "version": 1, "games": { "620": shots } }).to_string()
}

fn manifest() -> String {
    manifest_of(json!([
        { "thumbnail": format!("{CDN}/a.600x338.jpg?t=1"), "full": format!("{CDN}/a.1920x1080.jpg?t=1"), "drive": "f1" },
        { "thumbnail": format!("{CDN}/b.600x338.jpg?t=1"), "full": format!("{CDN}/b.1920x1080.jpg?t=1") }
    ]))
}

struct Setup {
    /// The URLs asked for, in order.
    calls: Arc<Mutex<Vec<String>>>,
    now: Arc<AtomicI64>,
    mirror: DriveScreenshotMirror,
}

impl Setup {
    fn call_count(&self) -> usize {
        self.calls.lock().len()
    }

    async fn for_app(&self, app_id: i64) -> Option<MirrorEntry> {
        self.mirror.for_app(app_id).await.expect("no failure")
    }
}

fn setup(answers: impl Fn(&str) -> anyhow::Result<String> + Send + Sync + 'static) -> Setup {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let now = Arc::new(AtomicI64::new(0));
    let mirror = create_screenshot_mirror(ScreenshotMirrorDeps {
        log: Logger::silent(),
        folder_id: Some("root".to_string()),
        fetch_text: Some(Arc::new({
            let calls = calls.clone();
            move |url: String, _timeout_ms| {
                let answer = answers(&url);
                calls.lock().push(url);
                async move {
                    // A real read is never there at once.
                    tokio::task::yield_now().await;
                    answer
                }
                .boxed()
            }
        })),
        now: Some(Arc::new({
            let now = now.clone();
            move || now.load(Ordering::SeqCst)
        })),
    });
    Setup { calls, now, mirror }
}

fn folder(
    root_entries: Entries,
    body: String,
) -> impl Fn(&str) -> anyhow::Result<String> + Send + Sync + 'static {
    move |url| {
        Ok(if url.contains("id=root") {
            listing(&root_entries)
        } else if url.contains("id=dir400") {
            listing(&[
                ("t1", format!("steam-thumb-{KEY}.jpg")),
                ("c1", "cover.jpg".to_string()),
                ("bad", "steam-thumb-short.jpg".to_string()),
            ])
        } else if url.contains("id=dir500") {
            listing(&[("c2", "cover.jpg".to_string())])
        } else {
            body.clone()
        })
    }
}

fn root() -> Entries {
    vec![
        ("dir620", "steam_620".to_string()),
        ("dir400", "steam_400".to_string()),
        ("dir500", "steam_500".to_string()),
        ("man", SCREENSHOT_MANIFEST_NAME.to_string()),
    ]
}

fn offline(_url: &str) -> anyhow::Result<String> {
    Err(anyhow::anyhow!("offline"))
}

#[tokio::test]
async fn reads_the_folder_and_manifest_once_and_gives_a_listed_games_list_with_its_drive_files() {
    let t = setup(folder(root(), manifest()));
    let (a, b) = tokio::join!(t.for_app(620), t.for_app(620));
    assert_eq!(
        a,
        Some(MirrorEntry {
            list: Some(manifest_list()),
            files: HashMap::new(),
        })
    );
    assert_eq!(b, a);
    assert_eq!(t.call_count(), 2);
    assert!(t.calls.lock()[1].contains("id=man"));
    assert!(t.mirror.file_url("f1").contains("id=f1"));
}

#[tokio::test]
async fn gives_a_game_the_manifest_lacks_its_folders_thumbnails_by_key_and_nothing_for_a_game_without_any(
) {
    let t = setup(folder(root(), manifest()));
    assert_eq!(
        t.for_app(400).await,
        Some(MirrorEntry {
            list: None,
            files: HashMap::from([(KEY.to_string(), "t1".to_string())]),
        })
    );
    assert_eq!(t.for_app(500).await, None);
    assert_eq!(t.for_app(1).await, None);
}

#[tokio::test]
async fn serves_the_game_folders_without_a_manifest_or_with_a_broken_one() {
    let without: Entries = root().into_iter().filter(|(id, _)| *id != "man").collect();
    let none = setup(folder(without, manifest()));
    assert_eq!(none.for_app(400).await.expect("an entry").files[KEY], "t1");
    assert_eq!(none.for_app(620).await, None);
    let broken = setup(folder(root(), "<html>quota</html>".to_string()));
    assert_eq!(
        broken.for_app(400).await.expect("an entry").files[KEY],
        "t1"
    );
}

#[tokio::test]
async fn takes_only_steam_https_urls_from_the_manifest() {
    let foreign = setup(folder(
        root(),
        manifest_of(json!([
            { "thumbnail": "https://evil.example/x.jpg", "full": format!("{CDN}/a.jpg") }
        ])),
    ));
    assert_eq!(foreign.for_app(620).await, None);
    let plain = setup(folder(
        root(),
        manifest_of(json!([
            {
                "thumbnail": format!("{}/x.jpg", CDN.replacen("https", "http", 1)),
                "full": format!("{CDN}/a.jpg")
            }
        ])),
    ));
    assert_eq!(plain.for_app(620).await, None);
}

#[tokio::test]
async fn gives_nothing_while_the_folder_cannot_be_read_and_asks_again_only_after_a_while() {
    let t = setup(offline);
    assert_eq!(t.for_app(620).await, None);
    assert_eq!(t.for_app(620).await, None);
    assert_eq!(t.call_count(), 1);
    t.now.store(16 * 60 * 1000, Ordering::SeqCst);
    t.for_app(620).await;
    assert_eq!(t.call_count(), 2);
}

#[tokio::test]
async fn reads_the_folder_and_manifest_again_after_release_and_keeps_a_failed_read_waiting() {
    let shots = |entry: Option<MirrorEntry>| entry.and_then(|e| e.list).map(|list| list.len());
    let t = setup(folder(root(), manifest()));
    t.for_app(620).await;
    t.for_app(620).await;
    assert_eq!(t.call_count(), 2);
    t.mirror.release();
    assert_eq!(shots(t.for_app(620).await), Some(2));
    assert_eq!(t.call_count(), 4);
    // A release while a read is in flight: its callers are served, but it is not kept.
    t.mirror.release();
    let mut in_flight = Box::pin(t.for_app(620));
    // A promise starts at once; a future starts when it is first polled.
    assert!(futures::poll!(in_flight.as_mut()).is_pending());
    t.mirror.release();
    assert_eq!(shots(in_flight.await), Some(2));
    t.for_app(620).await;
    assert_eq!(t.call_count(), 8);
    // The wait after a failed read is not cut short by a release.
    let failing = setup(offline);
    assert_eq!(failing.for_app(620).await, None);
    failing.mirror.release();
    assert_eq!(failing.for_app(620).await, None);
    assert_eq!(failing.call_count(), 1);
}

#[tokio::test]
async fn hands_out_copies_so_a_callers_change_never_reaches_the_manifest() {
    let t = setup(folder(root(), manifest()));
    let mut first = t.for_app(620).await.and_then(|e| e.list).expect("a list");
    first[0].thumbnail = "changed".to_string();
    let second = t.for_app(620).await.and_then(|e| e.list).expect("a list");
    assert_eq!(second[0].thumbnail, manifest_list()[0].thumbnail);
}
