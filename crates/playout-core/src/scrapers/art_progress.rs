// The game-art downloads' progress for the bottom bars (docs/ARCHITECTURE.md §4.6 "Art progress"): the cover lane's
// games first ("Downloading cover art · n of m"), then the full lane's remaining art (hero, logo, icon,
// screenshots). 'metadata:progress' already carries the lanes' sizes, but per game and without a done count of
// its own per lane (its `done` counts games through both lanes, which lags the covers by an hour), so the bar has
// its own throttled event.
use std::collections::VecDeque;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use playout_shared::types::{ArtProgress, ArtProgressStage};
use tokio::task::JoinHandle;

/// 'art:progress' at most this often (the first report of a run and the idle report go out at once).
pub const ART_PROGRESS_INTERVAL_MS: i64 = 250;

pub struct ArtProgressOptions {
    /// Games still to go in a stage (waiting + in flight), read when a report is made.
    pub remaining: Arc<dyn Fn(ArtProgressStage) -> i64 + Send + Sync>,
    pub emit: Arc<dyn Fn(ArtProgress) + Send + Sync>,
    pub interval_ms: Option<i64>,
    /// Milliseconds since the epoch (tests); defaults to the system clock.
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

fn idle() -> ArtProgress {
    ArtProgress {
        stage: ArtProgressStage::Cover,
        done: 0,
        total: 0,
    }
}

fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

struct State {
    done_cover: i64,
    done_art: i64,
    last: ArtProgress,
    /// When the last report went out; None before the first (JS: negative infinity).
    last_at: Option<i64>,
    timer: Option<JoinHandle<()>>,
    /// Tells a timer that was replaced meanwhile from the one that is set.
    timer_generation: u64,
    /// Reports made and not yet handed to `emit`, oldest first.
    outbox: VecDeque<ArtProgress>,
    /// A thread is handing the outbox to `emit`.
    delivering: bool,
    disposed: bool,
}

impl State {
    fn done_mut(&mut self, stage: ArtProgressStage) -> &mut i64 {
        match stage {
            ArtProgressStage::Cover => &mut self.done_cover,
            ArtProgressStage::Art => &mut self.done_art,
        }
    }
}

struct Inner {
    remaining: Arc<dyn Fn(ArtProgressStage) -> i64 + Send + Sync>,
    emit: Arc<dyn Fn(ArtProgress) + Send + Sync>,
    interval_ms: i64,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// Held while a report is made (never while it is sent). The lanes run on several threads: without it a report
    /// read before the last game was through could follow the idle one, and the bar would stay.
    making: Mutex<()>,
    state: Mutex<State>,
}

impl Inner {
    /// The stage on show: covers while the cover lane has games, then the remaining art; total 0 = idle.
    fn snapshot(&self) -> ArtProgress {
        for stage in [ArtProgressStage::Cover, ArtProgressStage::Art] {
            // Read outside the lock: the callback is the caller's and may look at its own state.
            let left = (self.remaining)(stage);
            let mut state = self.state.lock();
            if left <= 0 {
                *state.done_mut(stage) = 0;
                continue;
            }
            let done = *state.done_mut(stage);
            return ArtProgress {
                stage,
                done,
                total: done + left,
            };
        }
        idle()
    }

    /// Send the reports made, in the order they were made; a report made meanwhile (another thread, or `emit` itself)
    /// is sent by the thread already at it.
    fn deliver(&self) {
        {
            let mut state = self.state.lock();
            if state.delivering {
                return;
            }
            state.delivering = true;
        }
        loop {
            let next = {
                let mut state = self.state.lock();
                if state.disposed {
                    state.outbox.clear();
                }
                let next = state.outbox.pop_front();
                if next.is_none() {
                    state.delivering = false;
                }
                next
            };
            let Some(next) = next else {
                return;
            };
            (self.emit)(next);
        }
    }

    fn report(&self) {
        {
            let _making = self.making.lock();
            self.make_report();
        }
        self.deliver();
    }

    /// The report itself, put in the outbox; `making` is held.
    fn make_report(&self) {
        let timer = self.state.lock().timer.take();
        if let Some(timer) = timer {
            timer.abort();
        }
        if self.state.lock().disposed {
            return;
        }
        let next = self.snapshot();
        let mut state = self.state.lock();
        if next.stage == state.last.stage
            && next.done == state.last.done
            && next.total == state.last.total
        {
            return;
        }
        state.last = next.clone();
        state.last_at = Some((self.now)());
        state.outbox.push_back(next);
    }

    fn changed(self: &Arc<Self>) {
        {
            let _making = self.making.lock();
            self.note_change();
        }
        self.deliver();
    }

    /// Report now or set the timer; `making` is held.
    fn note_change(self: &Arc<Self>) {
        if self.state.lock().disposed {
            return;
        }
        let next = self.snapshot();
        let wait = {
            let state = self.state.lock();
            // A run starting or ending is reported at once: the bar appears with the queue and leaves with the last
            // game.
            if (next.total == 0) != (state.last.total == 0) {
                None
            } else if state.timer.is_some() {
                return;
            } else {
                state
                    .last_at
                    .map(|last_at| last_at + self.interval_ms - (self.now)())
            }
        };
        let wait = match wait {
            Some(wait) if wait > 0 => wait,
            _ => {
                self.make_report();
                return;
            }
        };
        // PORT-NOTE: outside a tokio runtime there is no timer to set, so the report goes out at once.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.make_report();
            return;
        };
        let mut state = self.state.lock();
        if state.timer.is_some() || state.disposed {
            return;
        }
        state.timer_generation += 1;
        let generation = state.timer_generation;
        let weak: Weak<Inner> = Arc::downgrade(self);
        state.timer = Some(handle.spawn(async move {
            tokio::time::sleep(Duration::from_millis(wait as u64)).await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            {
                let mut state = inner.state.lock();
                if state.timer_generation != generation || state.timer.is_none() {
                    return;
                }
                // This timer is the one that fired: nothing left to cancel.
                state.timer = None;
            }
            inner.report();
        }));
    }
}

#[derive(Clone)]
pub struct ArtProgressTracker {
    inner: Arc<Inner>,
}

impl ArtProgressTracker {
    /// One game through the stage (covered, given up on, or removed). Call after the lane's queues are updated.
    pub fn finished(&self, stage: ArtProgressStage) {
        *self.inner.state.lock().done_mut(stage) += 1;
        self.inner.changed();
    }

    /// The lanes' queues changed (games queued, moved between stages): report soon.
    pub fn changed(&self) {
        self.inner.changed();
    }

    /// Stop the timer (no more events).
    pub fn dispose(&self) {
        let timer = {
            let mut state = self.inner.state.lock();
            state.disposed = true;
            state.timer.take()
        };
        if let Some(timer) = timer {
            timer.abort();
        }
    }
}

pub fn create_art_progress(options: ArtProgressOptions) -> ArtProgressTracker {
    let interval_ms = options.interval_ms.unwrap_or(ART_PROGRESS_INTERVAL_MS);
    let now = options.now.unwrap_or_else(|| Arc::new(system_now_ms));
    ArtProgressTracker {
        inner: Arc::new(Inner {
            remaining: options.remaining,
            emit: options.emit,
            interval_ms,
            now,
            making: Mutex::new(()),
            state: Mutex::new(State {
                done_cover: 0,
                done_art: 0,
                last: idle(),
                last_at: None,
                timer: None,
                timer_generation: 0,
                outbox: VecDeque::new(),
                delivering: false,
                disposed: false,
            }),
        }),
    }
}
