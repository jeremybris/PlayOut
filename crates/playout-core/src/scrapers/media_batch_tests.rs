// Port of src/main/scrapers/media-batch.test.ts.
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use playout_shared::types::MediaKind;

use super::media_batch::{create_media_batcher, MediaBatcher, MediaBatcherOptions};
use crate::services::library_service::MediaBatchItem;

type Batches = Arc<Mutex<Vec<Vec<MediaBatchItem>>>>;

fn harness() -> (MediaBatcher, Batches) {
    let batches: Batches = Arc::default();
    let written = Arc::clone(&batches);
    let batcher = create_media_batcher(
        Arc::new(move |items: &[MediaBatchItem]| written.lock().push(items.to_vec())),
        Some(MediaBatcherOptions {
            interval_ms: Some(250),
            ..Default::default()
        }),
    );
    (batcher, batches)
}

fn item(game_id: &str) -> MediaBatchItem {
    MediaBatchItem {
        game_id: game_id.to_string(),
        kind: MediaKind::Cover,
        url: Some(format!("media://cache/{game_id}/cover.jpg")),
        source: None,
        quality: None,
        missing: None,
    }
}

/// `vi.advanceTimersByTime`: the clock moves and the timers that are due have run.
async fn advance(ms: u64) {
    tokio::time::advance(Duration::from_millis(ms)).await;
    for _ in 0..3 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn writes_the_first_item_of_a_quiet_period_at_once_and_the_rest_of_the_burst_once_per_interval(
) {
    let (batcher, batches) = harness();
    batcher.add(item("a"));
    assert_eq!(batches.lock().len(), 1);
    // 1,000 covers a second for the next second: no item cap, so exactly one flush per interval.
    for i in 0..1000 {
        batcher.add(item(&format!("g{i}")));
        advance(1).await;
    }
    advance(250).await;
    assert!(batches.lock().len() <= 6);
    assert_eq!(batches.lock().iter().flatten().count(), 1001);
    assert_eq!(batcher.pending(), 0);
}

#[tokio::test(start_paused = true)]
async fn keeps_the_latest_item_per_game_and_kind_and_answers_has_only_for_landed_files() {
    let (batcher, batches) = harness();
    let b = |url: &str| MediaBatchItem {
        url: Some(url.to_string()),
        ..item("b")
    };
    let missing = MediaBatchItem {
        url: None,
        missing: Some("https://cdn/c.jpg".to_string()),
        ..item("c")
    };
    batcher.add(item("a"));
    batcher.add(b("media://cache/b/cover.jpg?v=1"));
    batcher.add(b("media://cache/b/cover.jpg?v=2"));
    batcher.add(missing.clone());
    assert!(batcher.has("b", MediaKind::Cover));
    assert!(!batcher.has("b", MediaKind::Hero));
    assert!(!batcher.has("c", MediaKind::Cover));
    advance(250).await;
    assert_eq!(
        batches.lock()[1],
        vec![b("media://cache/b/cover.jpg?v=2"), missing]
    );
    assert!(!batcher.has("b", MediaKind::Cover));
}

#[test]
fn writes_immediately_after_dispose() {
    let (batcher, batches) = harness();
    batcher.dispose();
    batcher.add(item("a"));
    assert_eq!(*batches.lock(), vec![vec![item("a")]]);
}
