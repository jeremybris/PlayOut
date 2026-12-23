use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;

use super::pause_owners::{create_pause_owners, PauseProcess};
use crate::native_host::native_ops::PauseResult;

type Call = (i64, bool, Option<i64>);

/// Windows' own bookkeeping: every suspend counts, and the process runs only at count 0.
#[derive(Default)]
struct FakeWindows {
    count: Mutex<HashMap<i64, i64>>,
    calls: Mutex<Vec<Call>>,
    /// `mockImplementationOnce`: the answers of the next calls, instead of the bookkeeping.
    once: Mutex<VecDeque<PauseResult>>,
}

impl FakeWindows {
    fn count(&self, pid: i64) -> Option<i64> {
        self.count.lock().get(&pid).copied()
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().clone()
    }

    fn answer_once(&self, error: &str) {
        self.once.lock().push_back(failed(error));
    }
}

fn ok(created: i64) -> PauseResult {
    PauseResult {
        ok: true,
        created: Some(created),
        error: None,
    }
}

fn failed(error: &str) -> PauseResult {
    PauseResult {
        ok: false,
        created: None,
        error: Some(error.to_string()),
    }
}

fn fake_windows() -> (Arc<FakeWindows>, PauseProcess) {
    let win = Arc::new(FakeWindows::default());
    let pause_process: PauseProcess = {
        let win = win.clone();
        Arc::new(move |pid, pause, created| {
            let win = win.clone();
            async move {
                win.calls.lock().push((pid, pause, created));
                if let Some(answer) = win.once.lock().pop_front() {
                    return answer;
                }
                if created.is_some_and(|c| c != 0 && c != 99) {
                    return failed("gone");
                }
                let mut count = win.count.lock();
                let now = count.get(&pid).copied().unwrap_or(0) + if pause { 1 } else { -1 };
                count.insert(pid, now.max(0));
                ok(99)
            }
            .boxed()
        })
    };
    (win, pause_process)
}

#[tokio::test]
async fn suspends_a_process_once_for_two_owners_and_resumes_it_with_the_last_one_in_either_order() {
    for order in [["overlay", "sleep"], ["sleep", "overlay"]] {
        let (win, pause_process) = fake_windows();
        let owners = create_pause_owners(pause_process);
        // The overlay is open over the paused game when the screen locks.
        assert_eq!(owners.owner("overlay")(7, true, None).await, ok(99));
        assert_eq!(owners.owner("sleep")(7, true, None).await, ok(99));
        assert_eq!(win.count(7), Some(1));
        assert_eq!(win.calls().len(), 1);

        // The first resume leaves it paused for the other owner; the second one lets it run.
        assert!(owners.owner(order[0])(7, false, Some(99)).await.ok);
        assert_eq!(win.count(7), Some(1));
        assert!(owners.owner(order[1])(7, false, Some(99)).await.ok);
        assert_eq!(win.count(7), Some(0));
        assert_eq!(win.calls(), vec![(7, true, None), (7, false, Some(99))]);

        // Nothing is left behind: the next pause suspends it again.
        owners.owner("overlay")(7, true, None).await;
        assert_eq!(win.count(7), Some(1));
    }
}

#[tokio::test]
async fn never_suspends_twice_when_both_owners_pause_at_the_same_moment() {
    let (win, pause_process) = fake_windows();
    let owners = create_pause_owners(pause_process);
    futures::join!(
        owners.owner("overlay")(7, true, None),
        owners.owner("sleep")(7, true, None)
    );
    assert_eq!(win.count(7), Some(1));
    futures::join!(
        owners.owner("sleep")(7, false, Some(99)),
        owners.owner("overlay")(7, false, Some(99))
    );
    assert_eq!(win.count(7), Some(0));
}

#[tokio::test]
async fn keeps_the_process_held_for_an_owner_whose_resume_was_not_answered_so_its_retry_resumes_it()
{
    let (win, pause_process) = fake_windows();
    let owners = create_pause_owners(pause_process);
    let overlay = owners.owner("overlay");
    overlay(7, true, None).await;
    win.answer_once("timeout");
    assert_eq!(overlay(7, false, Some(99)).await, failed("timeout"));
    // Still held: the other owner joins instead of suspending it again.
    owners.owner("sleep")(7, true, None).await;
    assert_eq!(win.count(7), Some(1));
    assert!(overlay(7, false, Some(99)).await.ok);
    assert_eq!(win.count(7), Some(1));
    owners.owner("sleep")(7, false, Some(99)).await;
    assert_eq!(win.count(7), Some(0));
}

#[tokio::test]
async fn passes_on_a_resume_of_a_process_it_does_not_hold_and_a_refused_pause() {
    let (win, pause_process) = fake_windows();
    let owners = create_pause_owners(pause_process);
    // A record of the last run (paused.json, frozen.json).
    owners.owner("sleep")(7, false, Some(5)).await;
    assert_eq!(win.calls().last(), Some(&(7, false, Some(5))));
    win.answer_once("access");
    assert_eq!(
        owners.owner("overlay")(8, true, None).await,
        failed("access")
    );
    // Not held after the refusal: the other owner's pause is its own.
    owners.owner("sleep")(8, true, None).await;
    assert_eq!(win.count(8), Some(1));
    owners.owner("sleep")(8, false, Some(99)).await;
    assert_eq!(win.count(8), Some(0));
}

#[tokio::test]
async fn drops_a_held_process_that_is_gone() {
    let (win, pause_process) = fake_windows();
    let owners = create_pause_owners(pause_process);
    owners.owner("overlay")(7, true, None).await;
    win.answer_once("gone");
    assert_eq!(
        owners.owner("overlay")(7, false, Some(99)).await,
        failed("gone")
    );
    win.count.lock().insert(7, 0);
    owners.owner("sleep")(7, true, None).await;
    assert_eq!(win.count(7), Some(1));
}
