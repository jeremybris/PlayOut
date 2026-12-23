use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use playout_shared::types::{ArtProgress, ArtProgressStage};

use super::art_progress::{create_art_progress, ArtProgressOptions, ArtProgressTracker};

#[derive(Default)]
struct Left {
    cover: i64,
    art: i64,
}

struct Fixture {
    left: Arc<Mutex<Left>>,
    sent: Arc<Mutex<Vec<ArtProgress>>>,
}

impl Fixture {
    fn new() -> Self {
        Fixture {
            left: Arc::new(Mutex::new(Left::default())),
            sent: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// The tracker on the test's (paused) clock, as vitest's fake timers move `Date.now` with the timers.
    fn tracker(&self) -> ArtProgressTracker {
        let left = self.left.clone();
        let sent = self.sent.clone();
        let start = tokio::time::Instant::now();
        create_art_progress(ArtProgressOptions {
            remaining: Arc::new(move |stage| {
                let left = left.lock();
                match stage {
                    ArtProgressStage::Cover => left.cover,
                    ArtProgressStage::Art => left.art,
                }
            }),
            emit: Arc::new(move |p| sent.lock().push(p)),
            interval_ms: Some(250),
            now: Some(Arc::new(move || start.elapsed().as_millis() as i64)),
        })
    }

    fn set(&self, cover: i64, art: i64) {
        let mut left = self.left.lock();
        left.cover = cover;
        left.art = art;
    }

    fn set_cover(&self, cover: i64) {
        self.left.lock().cover = cover;
    }

    fn set_art(&self, art: i64) {
        self.left.lock().art = art;
    }

    fn sent(&self) -> Vec<ArtProgress> {
        self.sent.lock().clone()
    }

    fn last(&self) -> Option<ArtProgress> {
        self.sent.lock().last().cloned()
    }
}

fn progress(stage: ArtProgressStage, done: i64, total: i64) -> ArtProgress {
    ArtProgress { stage, done, total }
}

/// `vi.advanceTimersByTime(ms)`: move the paused clock on and let the timers that came due run.
async fn advance(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

// describe('art progress')

#[tokio::test(start_paused = true)]
async fn reports_a_run_starting_at_once_then_at_most_every_interval_and_idle_at_once() {
    let f = Fixture::new();
    let t = f.tracker();
    f.set(4, 4);
    t.changed();
    assert_eq!(f.sent(), vec![progress(ArtProgressStage::Cover, 0, 4)]);
    f.set_cover(3);
    t.finished(ArtProgressStage::Cover);
    f.set_cover(2);
    t.finished(ArtProgressStage::Cover);
    assert_eq!(f.sent().len(), 1);
    advance(250).await;
    assert_eq!(f.last(), Some(progress(ArtProgressStage::Cover, 2, 4)));
    f.set_cover(0);
    for _ in 0..2 {
        t.finished(ArtProgressStage::Cover);
    }
    advance(250).await;
    // The covers are in: the bar moves on to the remaining art, counted from zero.
    assert_eq!(f.last(), Some(progress(ArtProgressStage::Art, 0, 4)));
    f.set_art(0);
    for _ in 0..4 {
        t.finished(ArtProgressStage::Art);
    }
    assert_eq!(f.last(), Some(progress(ArtProgressStage::Cover, 0, 0)));
    t.dispose();
}

#[tokio::test(start_paused = true)]
async fn grows_the_total_when_games_are_queued_mid_run_and_starts_the_next_run_from_zero() {
    let f = Fixture::new();
    let t = f.tracker();
    f.set_cover(2);
    t.changed();
    f.set_cover(1);
    t.finished(ArtProgressStage::Cover);
    f.set_cover(4);
    t.changed();
    advance(250).await;
    assert_eq!(f.last(), Some(progress(ArtProgressStage::Cover, 1, 5)));
    f.set_cover(0);
    t.finished(ArtProgressStage::Cover);
    assert_eq!(f.last().map(|p| p.total), Some(0));
    f.set_cover(2);
    t.changed();
    assert_eq!(f.last(), Some(progress(ArtProgressStage::Cover, 0, 2)));
    t.dispose();
}

#[tokio::test(start_paused = true)]
async fn sends_nothing_after_dispose() {
    let f = Fixture::new();
    let t = f.tracker();
    f.set_cover(3);
    t.changed();
    f.set_cover(2);
    t.finished(ArtProgressStage::Cover);
    t.dispose();
    advance(1000).await;
    f.set_cover(0);
    t.finished(ArtProgressStage::Cover);
    assert_eq!(f.sent(), vec![progress(ArtProgressStage::Cover, 0, 3)]);
}

// Not in the TS test: the lanes finish games on several threads here.
#[test]
fn ends_with_the_idle_report_when_games_finish_on_several_threads() {
    use std::sync::atomic::{AtomicI64, Ordering};

    for _ in 0..50 {
        let left = Arc::new(AtomicI64::new(64));
        let sent: Arc<Mutex<Vec<ArtProgress>>> = Arc::default();
        let t = create_art_progress(ArtProgressOptions {
            remaining: {
                let left = left.clone();
                Arc::new(move |stage| match stage {
                    ArtProgressStage::Cover => left.load(Ordering::SeqCst),
                    ArtProgressStage::Art => 0,
                })
            },
            emit: {
                let sent = sent.clone();
                Arc::new(move |p| sent.lock().push(p))
            },
            interval_ms: Some(0),
            now: Some(Arc::new(|| 0)),
        });
        t.changed();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..8 {
                        left.fetch_sub(1, Ordering::SeqCst);
                        t.finished(ArtProgressStage::Cover);
                    }
                });
            }
        });
        let sent = sent.lock();
        assert_eq!(
            sent.first(),
            Some(&progress(ArtProgressStage::Cover, 0, 64))
        );
        assert_eq!(sent.last(), Some(&progress(ArtProgressStage::Cover, 0, 0)));
        assert_eq!(sent.iter().filter(|p| p.total == 0).count(), 1);
    }
}
