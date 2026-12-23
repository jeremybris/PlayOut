use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::parked_notices::{ParkedNotice, PARKED_NOTICE_LIMIT};
use playout_shared::types::{
    AccountStatus, InstallProgress, LibraryChangedPayload, ParkResumeModal, ParkResumeState,
    PlayOutEvent, SessionEndedPayload,
};
use serde_json::json;

use crate::events::EventBus;
use crate::host::LoadError;
use crate::logger::Logger;
use crate::window_park::{
    create_window_park, follow_overlay_for_status_poll, is_aborted_load, prepare_main_page_unload,
    status_poll_after_wake, FollowOverlayForStatusPollOptions, ParkState,
    PrepareMainPageUnloadOptions, StatusPollAfterWakeOptions, WindowPark, WindowParkDeps,
    PARKED_URL,
};

const GRACE: u64 = 8_000;
const FLUSH: u64 = 600;

type Load = Box<dyn Fn() -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

#[derive(Default)]
struct Win {
    out_of_sight: AtomicBool,
    tray: AtomicBool,
    game: AtomicBool,
    blocked: Mutex<Option<String>>,
}

#[derive(Default)]
struct Calls {
    before_park: AtomicUsize,
    load_parked: AtomicUsize,
    load_app: AtomicUsize,
    after_parked: AtomicUsize,
    on_resume: AtomicUsize,
    after_resumed: AtomicUsize,
}

fn count(counter: &AtomicUsize) -> usize {
    counter.load(Ordering::SeqCst)
}

#[derive(Default)]
struct Overrides {
    load_parked: Option<Load>,
    load_app: Option<Load>,
    before_unload: Option<Box<dyn Fn() + Send + Sync>>,
    park_again_after_ms: Option<i64>,
    retry_ms: Option<i64>,
    notice_wait_ms: Option<i64>,
    hold_max_ms: Option<i64>,
}

struct Harness {
    park: WindowPark,
    bus: EventBus,
    win: Arc<Win>,
    deps: Arc<Calls>,
}

fn setup(overrides: Overrides) -> Harness {
    let bus = EventBus::new(None);
    let win = Arc::new(Win::default());
    let calls = Arc::new(Calls::default());
    let step = |pick: fn(&Calls) -> &AtomicUsize| -> Box<dyn Fn() + Send + Sync> {
        let calls = calls.clone();
        Box::new(move || {
            pick(&calls).fetch_add(1, Ordering::SeqCst);
        })
    };
    let load = |pick: fn(&Calls) -> &AtomicUsize, over: Option<Load>| -> Load {
        let calls = calls.clone();
        Box::new(move || {
            pick(&calls).fetch_add(1, Ordering::SeqCst);
            match &over {
                Some(over) => over(),
                None => async { Ok(()) }.boxed(),
            }
        })
    };
    let (w1, w2, w3, w4) = (win.clone(), win.clone(), win.clone(), win.clone());
    let events = bus.clone();
    let park = create_window_park(WindowParkDeps {
        out_of_sight: Box::new(move || w1.out_of_sight.load(Ordering::SeqCst)),
        hidden_to_tray: Box::new(move || w2.tray.load(Ordering::SeqCst)),
        game_active: Box::new(move || w3.game.load(Ordering::SeqCst)),
        blocked: Box::new(move || w4.blocked.lock().clone()),
        before_park: step(|c| &c.before_park),
        before_unload: overrides.before_unload,
        load_parked: load(|c| &c.load_parked, overrides.load_parked),
        load_app: load(|c| &c.load_app, overrides.load_app),
        after_parked: Some(step(|c| &c.after_parked)),
        on_resume: Some(step(|c| &c.on_resume)),
        after_resumed: Some(step(|c| &c.after_resumed)),
        on: Box::new(move |channel, listener| {
            events.on(channel.event_name(), move |event| listener(event))
        }),
        log: Logger::silent(),
        // The default clock is the runtime's, which the paused test time moves (TS: `now: () => Date.now()`).
        now: None,
        grace_ms: None,
        park_again_after_ms: overrides.park_again_after_ms,
        flush_ms: None,
        poll_ms: None,
        retry_ms: overrides.retry_ms,
        notice_wait_ms: overrides.notice_wait_ms,
        hold_max_ms: overrides.hold_max_ms,
    });
    Harness {
        park,
        bus,
        win,
        deps: calls,
    }
}

/// Let every task that can run, run (what awaiting a fake-timer advance did for promise callbacks).
async fn settle() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

/// `vi.advanceTimersByTimeAsync(ms)`.
async fn advance(ms: u64) {
    if ms > 0 {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
    settle().await;
}

impl Harness {
    fn set_out_of_sight(&self, value: bool) {
        self.win.out_of_sight.store(value, Ordering::SeqCst);
    }

    fn set_game(&self, value: bool) {
        self.win.game.store(value, Ordering::SeqCst);
    }

    fn set_blocked(&self, why: Option<&str>) {
        *self.win.blocked.lock() = why.map(str::to_string);
    }

    /// Away for a game, then the grace delay and the flush pass: parked.
    async fn park_it(&self) {
        self.set_out_of_sight(true);
        self.set_game(true);
        self.park.away();
        advance(GRACE + FLUSH).await;
    }

    fn ended(&self, game_id: &str, minutes: i64) {
        self.bus
            .emit(PlayOutEvent::SessionEnded(SessionEndedPayload {
                game_id: game_id.to_string(),
                started_at: String::new(),
                ended_at: String::new(),
                minutes,
            }));
    }
}

fn game_id_of(notice: &ParkedNotice) -> String {
    match notice {
        ParkedNotice::SessionEnded(payload) => payload.game_id.clone(),
        other => panic!("not a session:ended notice: {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn parks_a_window_minimised_for_a_game_after_the_grace_delay_not_before() {
    let h = setup(Overrides::default());
    h.set_out_of_sight(true);
    h.set_game(true);
    h.park.away();
    advance(GRACE - 1).await;
    assert_eq!(count(&h.deps.before_park), 0);
    advance(1).await;
    assert_eq!(count(&h.deps.before_park), 1);
    assert_eq!(count(&h.deps.load_parked), 0);
    advance(FLUSH).await;
    assert_eq!(count(&h.deps.load_parked), 1);
    assert_eq!(h.park.state(), ParkState::Parked);
    assert!(h.park.excluded());
    assert_eq!(count(&h.deps.after_parked), 1);
}

#[tokio::test(start_paused = true)]
async fn parks_a_window_hidden_to_the_tray_with_no_game_running() {
    let h = setup(Overrides::default());
    h.set_out_of_sight(true);
    h.win.tray.store(true, Ordering::SeqCst);
    h.park.away();
    advance(GRACE + FLUSH).await;
    assert_eq!(h.park.state(), ParkState::Parked);
}

#[tokio::test(start_paused = true)]
async fn keeps_the_page_of_a_plain_minimise_with_no_game() {
    let h = setup(Overrides::default());
    h.set_out_of_sight(true);
    h.park.away();
    advance(GRACE * 3).await;
    assert_eq!(count(&h.deps.before_park), 0);
    assert_eq!(h.park.state(), ParkState::Live);
}

#[tokio::test(start_paused = true)]
async fn decides_when_the_delay_ends_a_stream_that_only_started_after_the_minimise_still_parks() {
    let h = setup(Overrides::default());
    h.set_out_of_sight(true);
    h.park.away();
    h.set_game(true);
    advance(GRACE + FLUSH).await;
    assert_eq!(h.park.state(), ParkState::Parked);
}

#[tokio::test(start_paused = true)]
async fn a_return_during_the_grace_delay_cancels_it() {
    let h = setup(Overrides::default());
    h.set_out_of_sight(true);
    h.set_game(true);
    h.park.away();
    advance(GRACE / 2).await;
    h.set_out_of_sight(false);
    h.park.back();
    advance(GRACE * 2).await;
    assert_eq!(count(&h.deps.before_park), 0);
    assert_eq!(count(&h.deps.load_app), 0);
}

#[tokio::test(start_paused = true)]
async fn a_return_during_the_flush_calls_the_park_off_without_loading_anything() {
    let h = setup(Overrides::default());
    h.set_out_of_sight(true);
    h.set_game(true);
    h.park.away();
    advance(GRACE).await;
    h.set_out_of_sight(false);
    h.park.back();
    advance(FLUSH).await;
    assert_eq!(count(&h.deps.load_parked), 0);
    assert_eq!(h.park.state(), ParkState::Live);
    assert!(!h.park.excluded());
}

#[tokio::test(start_paused = true)]
async fn a_return_while_the_parked_page_loads_reloads_the_app_once_it_settled() {
    let (finish, finished) = tokio::sync::oneshot::channel::<()>();
    let finished = Arc::new(Mutex::new(Some(finished)));
    let h = setup(Overrides {
        load_parked: Some(Box::new(move || {
            let finished = finished.lock().take();
            async move {
                if let Some(finished) = finished {
                    let _ = finished.await;
                }
                Ok(())
            }
            .boxed()
        })),
        ..Overrides::default()
    });
    h.set_out_of_sight(true);
    h.set_game(true);
    h.park.away();
    advance(GRACE + FLUSH).await;
    assert_eq!(h.park.state(), ParkState::Parking);
    h.set_out_of_sight(false);
    h.park.back();
    h.park.back();
    assert_eq!(count(&h.deps.load_app), 0);
    let _ = finish.send(());
    advance(0).await;
    assert_eq!(count(&h.deps.load_app), 1);
    assert_eq!(count(&h.deps.after_parked), 0);
    assert_eq!(h.park.state(), ParkState::Live);
}

#[tokio::test(start_paused = true)]
async fn restore_show_and_focus_in_a_row_reload_the_app_once() {
    let h = setup(Overrides::default());
    h.park_it().await;
    h.set_out_of_sight(false);
    h.park.back();
    h.park.back();
    h.park.back();
    advance(0).await;
    assert_eq!(count(&h.deps.load_app), 1);
    assert_eq!(count(&h.deps.on_resume), 1);
    assert_eq!(count(&h.deps.after_resumed), 1);
}

#[tokio::test(start_paused = true)]
async fn the_safety_poll_brings_the_app_back_when_no_restore_event_came() {
    let h = setup(Overrides::default());
    h.park_it().await;
    h.set_out_of_sight(false);
    advance(1_500).await;
    assert_eq!(count(&h.deps.load_app), 1);
}

#[tokio::test(start_paused = true)]
async fn an_aborted_or_failed_parked_page_never_leaves_the_window_blank() {
    let h = setup(Overrides {
        load_parked: Some(Box::new(|| {
            async { Err(anyhow::Error::from(LoadError::aborted("data:"))) }.boxed()
        })),
        ..Overrides::default()
    });
    h.park_it().await;
    advance(0).await;
    assert_eq!(count(&h.deps.load_app), 1);
    assert_eq!(h.park.state(), ParkState::Live);
}

#[tokio::test(start_paused = true)]
async fn retries_a_resume_that_failed_then_lets_events_flow_again() {
    let h = setup(Overrides {
        load_app: Some(Box::new(|| {
            async { Err(anyhow::anyhow!("ERR_FAILED")) }.boxed()
        })),
        ..Overrides::default()
    });
    h.park_it().await;
    h.set_out_of_sight(false);
    h.park.back();
    advance(5_000).await;
    assert_eq!(count(&h.deps.load_app), 3);
    assert_eq!(h.park.state(), ParkState::Live);
    assert!(!h.park.excluded());
}

#[tokio::test(start_paused = true)]
async fn does_not_park_while_the_page_holds_it_and_parks_once_the_hold_goes_while_still_away() {
    let h = setup(Overrides::default());
    h.park.set_hold(true);
    h.set_out_of_sight(true);
    h.set_game(true);
    h.park.away();
    advance(GRACE * 2).await;
    assert_eq!(count(&h.deps.before_park), 0);
    h.park.set_hold(false);
    advance(GRACE + FLUSH).await;
    assert_eq!(h.park.state(), ParkState::Parked);
}

#[tokio::test(start_paused = true)]
async fn a_hold_goes_with_the_page_that_set_it() {
    let h = setup(Overrides::default());
    h.park.set_hold(true);
    h.park.page_reset();
    h.park_it().await;
    assert_eq!(h.park.state(), ParkState::Parked);
}

#[tokio::test(start_paused = true)]
async fn a_hold_older_than_the_limit_is_dropped() {
    let h = setup(Overrides {
        hold_max_ms: Some(1_000),
        ..Overrides::default()
    });
    h.park.set_hold(true);
    advance(2_000).await;
    h.park_it().await;
    assert_eq!(h.park.state(), ParkState::Parked);
}

#[tokio::test(start_paused = true)]
async fn waits_while_something_blocks_and_tries_again_later() {
    let h = setup(Overrides {
        retry_ms: Some(10_000),
        ..Overrides::default()
    });
    h.set_blocked(Some("quitting"));
    h.park_it().await;
    assert_eq!(count(&h.deps.before_park), 0);
    advance(10_000).await;
    assert_eq!(count(&h.deps.before_park), 0);
    h.set_blocked(None);
    advance(10_000 + FLUSH).await;
    assert_eq!(h.park.state(), ParkState::Parked);
}

#[tokio::test(start_paused = true)]
async fn waits_longer_to_park_again_soon_after_a_return() {
    let h = setup(Overrides {
        park_again_after_ms: Some(60_000),
        ..Overrides::default()
    });
    h.park_it().await;
    h.set_out_of_sight(false);
    h.park.back();
    advance(0).await;
    h.park.take_notices();
    h.set_out_of_sight(true);
    h.park.away();
    advance(GRACE + FLUSH).await;
    assert_eq!(count(&h.deps.load_parked), 1);
    advance(60_000).await;
    assert_eq!(count(&h.deps.load_parked), 2);
}

#[tokio::test(start_paused = true)]
async fn keeps_toasting_events_as_notices_while_parked_newest_kept_until_the_page_takes_them() {
    let h = setup(Overrides::default());
    h.park_it().await;
    for i in 0..PARKED_NOTICE_LIMIT + 5 {
        h.ended(&format!("g{i}"), i as i64);
    }
    // State events are not kept: the page fetches the state when it loads.
    let changed: LibraryChangedPayload =
        serde_json::from_value(json!({ "reason": "scan" })).unwrap();
    h.bus.emit(PlayOutEvent::LibraryChanged(changed));
    let progress: InstallProgress = serde_json::from_value(json!({
        "gameId": "x",
        "source": "steam",
        "state": "downloading",
        "startedAt": "",
        "updatedAt": ""
    }))
    .unwrap();
    h.bus.emit(PlayOutEvent::InstallProgress(progress));
    // The parked page itself never ends the hold-back.
    assert_eq!(h.park.take_notices(), vec![]);
    h.set_out_of_sight(false);
    h.park.back();
    advance(0).await;
    assert!(h.park.excluded());
    let notices = h.park.take_notices();
    assert_eq!(notices.len(), PARKED_NOTICE_LIMIT);
    assert_eq!(game_id_of(notices.last().unwrap()), "g24");
    assert!(!h.park.excluded());
    assert_eq!(h.park.take_notices(), vec![]);
}

#[tokio::test(start_paused = true)]
async fn an_account_import_that_ended_with_an_error_while_parked_is_one_notice() {
    let h = setup(Overrides::default());
    let account = |importing: bool, error: Option<&str>| -> AccountStatus {
        let mut value = json!({
            "source": "epic",
            "supported": true,
            "signedIn": true,
            "importing": importing
        });
        if let Some(error) = error {
            value["error"] = json!(error);
        }
        serde_json::from_value(value).unwrap()
    };
    h.bus
        .emit(PlayOutEvent::AccountsChanged(vec![account(true, None)]));
    h.park_it().await;
    h.bus.emit(PlayOutEvent::AccountsChanged(vec![account(
        false,
        Some("down"),
    )]));
    h.set_out_of_sight(false);
    h.park.back();
    advance(0).await;
    assert_eq!(
        h.park.take_notices(),
        vec![ParkedNotice::AccountsChanged(account(false, Some("down")))]
    );
}

#[tokio::test(start_paused = true)]
async fn a_resumed_page_that_never_asks_gets_the_events_again_after_a_while() {
    let h = setup(Overrides {
        notice_wait_ms: Some(20_000),
        ..Overrides::default()
    });
    h.park_it().await;
    h.set_out_of_sight(false);
    h.park.back();
    advance(19_000).await;
    assert!(h.park.excluded());
    advance(1_000).await;
    assert!(!h.park.excluded());
}

#[tokio::test(start_paused = true)]
async fn gives_the_resume_state_once_and_only_to_a_page_loaded_by_a_return() {
    let h = setup(Overrides::default());
    let place = ParkResumeState {
        modals: vec![ParkResumeModal::Detail {
            game_id: "a".to_string(),
        }],
        search: "zel".to_string(),
    };
    h.park.set_resume_state(Some(place.clone()));
    assert_eq!(h.park.take_resume_state(), None);
    h.park_it().await;
    h.set_out_of_sight(false);
    h.park.back();
    advance(0).await;
    assert_eq!(h.park.take_resume_state(), Some(place));
    assert_eq!(h.park.take_resume_state(), None);
}

#[tokio::test(start_paused = true)]
async fn a_hold_that_is_never_released_stops_counting_at_the_limit_while_the_window_stays_away() {
    let h = setup(Overrides {
        hold_max_ms: Some(30_000),
        retry_ms: Some(10_000),
        ..Overrides::default()
    });
    h.park.set_hold(true);
    h.park_it().await;
    assert_eq!(count(&h.deps.before_park), 0);
    // Asked again every retry, and the hold expires with no away() or release in between.
    advance(30_000 + FLUSH).await;
    assert_eq!(h.park.state(), ParkState::Parked);
}

#[tokio::test(start_paused = true)]
async fn a_hold_set_during_the_flush_calls_the_park_off_and_tries_again_while_still_away() {
    let h = setup(Overrides {
        retry_ms: Some(10_000),
        ..Overrides::default()
    });
    h.set_out_of_sight(true);
    h.set_game(true);
    h.park.away();
    advance(GRACE).await;
    assert_eq!(count(&h.deps.before_park), 1);
    h.park.set_hold(true);
    advance(FLUSH).await;
    assert_eq!(count(&h.deps.load_parked), 0);
    assert_eq!(h.park.state(), ParkState::Live);
    h.park.set_hold(false);
    // The release re-arms through away() only when no retry is pending; either way it parks without a new away().
    advance(10_000 + GRACE + FLUSH).await;
    assert_eq!(h.park.state(), ParkState::Parked);
}

#[tokio::test(start_paused = true)]
async fn a_dialog_opened_during_the_flush_calls_the_park_off_and_tries_again_while_still_away() {
    let h = setup(Overrides {
        retry_ms: Some(10_000),
        ..Overrides::default()
    });
    h.set_out_of_sight(true);
    h.set_game(true);
    h.park.away();
    advance(GRACE).await;
    h.set_blocked(Some("a file dialog is open"));
    advance(FLUSH).await;
    assert_eq!(count(&h.deps.load_parked), 0);
    h.set_blocked(None);
    advance(10_000 + FLUSH).await;
    assert_eq!(count(&h.deps.load_parked), 1);
    assert_eq!(h.park.state(), ParkState::Parked);
}

#[tokio::test(start_paused = true)]
async fn events_reach_the_resumed_page_from_its_commit_notices_are_kept_until_the_page_asks_for_them(
) {
    // The first load of the app waits for `commit` (TS: `loadApp.mockImplementationOnce`).
    let (commit, committed) = tokio::sync::oneshot::channel::<()>();
    let committed = Arc::new(Mutex::new(Some(committed)));
    let h = setup(Overrides {
        load_app: Some(Box::new(move || {
            let committed = committed.lock().take();
            async move {
                if let Some(committed) = committed {
                    let _ = committed.await;
                }
                Ok(())
            }
            .boxed()
        })),
        ..Overrides::default()
    });
    h.park_it().await;
    h.ended("before", 1);
    // A commit while parked (the parked page itself) changes nothing.
    h.park.app_committed();
    assert!(h.park.excluded());
    h.set_out_of_sight(false);
    h.park.back();
    assert_eq!(h.park.state(), ParkState::Resuming);
    assert!(h.park.excluded());
    h.park.app_committed();
    assert!(!h.park.excluded());
    // Sent to the page now, and kept as well: the page's listener may not exist yet (the page holds its live toast
    // back until its notices arrive, so it is not shown twice).
    h.ended("after", 1);
    let _ = commit.send(());
    advance(0).await;
    let taken: Vec<String> = h.park.take_notices().iter().map(game_id_of).collect();
    assert_eq!(taken, vec!["before", "after"]);
    // Asked for: no more notices kept.
    h.ended("later", 1);
    assert_eq!(h.park.take_notices(), vec![]);
}

#[tokio::test(start_paused = true)]
async fn a_page_that_never_asks_for_its_notices_stops_the_keeping_after_the_wait() {
    let h = setup(Overrides {
        notice_wait_ms: Some(1_000),
        ..Overrides::default()
    });
    h.park_it().await;
    h.set_out_of_sight(false);
    h.park.back();
    h.park.app_committed();
    advance(1_000).await;
    h.ended("x", 1);
    assert_eq!(h.park.take_notices(), vec![]);
}

#[tokio::test(start_paused = true)]
async fn says_unloading_only_for_a_park_that_goes_ahead_before_the_page_stops_getting_events() {
    let order: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let park: Arc<OnceLock<WindowPark>> = Arc::new(OnceLock::new());
    let (o1, o2, p1) = (order.clone(), order.clone(), park.clone());
    let h = setup(Overrides {
        before_unload: Some(Box::new(move || {
            let excluded = p1.get().is_some_and(|park| park.excluded());
            o1.lock().push(format!("unloading excluded={excluded}"));
        })),
        load_parked: Some(Box::new(move || {
            o2.lock().push("loadParked".to_string());
            async { Ok(()) }.boxed()
        })),
        ..Overrides::default()
    });
    let _ = park.set(h.park.clone());
    // Called off during the flush: no 'unloading'.
    h.set_out_of_sight(true);
    h.set_game(true);
    h.park.away();
    advance(GRACE).await;
    h.set_out_of_sight(false);
    h.park.back();
    advance(FLUSH).await;
    assert!(order.lock().is_empty());
    assert_eq!(h.park.state(), ParkState::Live);
    h.park_it().await;
    assert_eq!(
        *order.lock(),
        vec!["unloading excluded=false", "loadParked"]
    );
}

#[tokio::test(start_paused = true)]
async fn does_nothing_after_dispose() {
    let h = setup(Overrides::default());
    h.park.dispose();
    h.park_it().await;
    assert_eq!(count(&h.deps.before_park), 0);
}

#[test]
fn knows_a_replaced_load() {
    // `{ code: 'ERR_ABORTED' }`
    assert!(is_aborted_load(&anyhow::Error::from(LoadError {
        code: 0,
        description: "ERR_ABORTED".to_string(),
        url: String::new(),
    })));
    // `{ errno: -3 }`
    assert!(is_aborted_load(&anyhow::Error::from(LoadError {
        code: -3,
        description: String::new(),
        url: String::new(),
    })));
    assert!(is_aborted_load(&anyhow::anyhow!(
        "ERR_ABORTED (-3) loading 'file:///x'"
    )));
    assert!(!is_aborted_load(&anyhow::anyhow!(
        "ERR_FILE_NOT_FOUND (-6)"
    )));
    // PORT-NOTE: `isAbortedLoad(null)` has no counterpart: an error is always there.
}

fn parked_html() -> String {
    let encoded = &PARKED_URL["data:text/html;charset=utf-8,".len()..];
    percent_encoding::percent_decode_str(encoded)
        .decode_utf8()
        .unwrap()
        .into_owned()
}

#[test]
fn is_a_whole_dark_page_titled_playout_no_raw_hash_cutting_it_short() {
    assert!(PARKED_URL.starts_with("data:text/html;charset=utf-8,"));
    assert!(!PARKED_URL.contains('#'));
    let html = parked_html();
    assert!(html.contains("background:#1f1f1f"));
    assert!(html.contains("<title>PlayOut</title>"));
    assert!(html.trim().ends_with("</html>"));
}

#[test]
fn shows_a_css_only_loading_ring_no_script_so_a_return_is_never_an_empty_window() {
    let html = parked_html();
    assert!(html.contains("<i></i>"));
    assert!(html.contains("animation:"));
    assert!(html.contains("@keyframes"));
    assert!(!html.contains("<script"));
}

#[test]
fn polls_while_the_overlay_is_open_over_a_parked_or_hidden_page_and_pauses_when_it_closes() {
    let start = Arc::new(AtomicUsize::new(0));
    let pause = Arc::new(AtomicUsize::new(0));
    let away = Arc::new(AtomicBool::new(true));
    let (s, p, a) = (start.clone(), pause.clone(), away.clone());
    let follow = follow_overlay_for_status_poll(FollowOverlayForStatusPollOptions {
        main_page_away: Box::new(move || a.load(Ordering::SeqCst)),
        start: Box::new(move || {
            s.fetch_add(1, Ordering::SeqCst);
        }),
        pause: Box::new(move || {
            p.fetch_add(1, Ordering::SeqCst);
        }),
    });
    follow(true);
    assert_eq!(count(&start), 1);
    // The same state again (a gameId or pause change) is not a new open.
    follow(true);
    assert_eq!(count(&start), 1);
    follow(false);
    assert_eq!(count(&pause), 1);
    // The page is back: the poll is the window's own, left alone.
    away.store(false, Ordering::SeqCst);
    follow(true);
    follow(false);
    assert_eq!(count(&start), 1);
    assert_eq!(count(&pause), 1);
}

#[test]
fn starts_the_poll_only_while_the_main_page_is_in_sight_or_the_overlay_is_open() {
    let shown = StatusPollAfterWakeOptions {
        no_window: false,
        parked: false,
        visible: true,
        minimized: false,
        overlay_open: false,
    };
    assert!(status_poll_after_wake(shown));
    // Minimised (and parked) for a game: a minimised window still counts as visible.
    assert!(!status_poll_after_wake(StatusPollAfterWakeOptions {
        minimized: true,
        ..shown
    }));
    assert!(!status_poll_after_wake(StatusPollAfterWakeOptions {
        minimized: true,
        parked: true,
        ..shown
    }));
    assert!(!status_poll_after_wake(StatusPollAfterWakeOptions {
        parked: true,
        ..shown
    }));
    // Hidden to the tray.
    assert!(!status_poll_after_wake(StatusPollAfterWakeOptions {
        visible: false,
        ..shown
    }));
    // The overlay's tiles show the status.
    assert!(status_poll_after_wake(StatusPollAfterWakeOptions {
        minimized: true,
        parked: true,
        overlay_open: true,
        ..shown
    }));
    assert!(status_poll_after_wake(StatusPollAfterWakeOptions {
        no_window: true,
        visible: false,
        ..shown
    }));
}

#[test]
fn announces_the_park_and_stops_what_only_the_page_would_stop_the_hltb_lookups_included() {
    let counters: Vec<Arc<AtomicUsize>> = (0..4).map(|_| Arc::new(AtomicUsize::new(0))).collect();
    let step = |i: usize| -> Box<dyn Fn() + Send + Sync> {
        let counter = counters[i].clone();
        Box::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })
    };
    prepare_main_page_unload(&PrepareMainPageUnloadOptions {
        announce: step(0),
        close_web_viewer: step(1),
        stop_capture: step(2),
        stop_hltb_times: step(3),
    });
    for counter in &counters {
        assert_eq!(count(counter), 1);
    }
}
