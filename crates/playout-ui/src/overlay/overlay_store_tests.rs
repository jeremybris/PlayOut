//! The port of overlayStore.test.ts.

/// The programmable API the overlay stores' tests share.
pub(super) mod api;

use std::rc::Rc;
use std::sync::Arc;

use futures::channel::oneshot;
use playout_shared::overlay::OverlayState;
use playout_shared::overlay_extras::{LiveStats, LiveStatsFpsSource, OverlayExtrasStatus};
use playout_shared::types::PlayOutEvent;
use serde_json::json;

use super::overlay_store::{
    init, rail_tabs, tab_for_rail, OverlayTab, LIVE_STATS_TIMEOUT_MS, OVERLAY_STORE, OVERLAY_TABS,
};
use crate::page;
use crate::rt;
use crate::state::ui::{Modal, ToastKind, UI_STORE};
use crate::testing::{settle, ui_test};
use api::TestApi;

/// The window as the original's imports left it: its API, and the store listening to main's events.
fn window() -> Arc<TestApi> {
    let api = TestApi::provide();
    init();
    api
}

fn overlay_state(api: &TestApi, state: OverlayState) {
    api.emit(PlayOutEvent::OverlayState(state));
}

/// `{ open }`.
fn set_open(api: &TestApi, open: bool) {
    overlay_state(
        api,
        OverlayState {
            open,
            ..Default::default()
        },
    );
}

/// `{ open: true, gameId }`.
fn open_over(api: &TestApi, game_id: &str) {
    overlay_state(
        api,
        OverlayState {
            open: true,
            game_id: Some(game_id.to_string()),
            ..Default::default()
        },
    );
}

fn confirm(title: &str) {
    UI_STORE.open_modal(Modal::Confirm {
        title: title.to_string(),
        message: String::new(),
        confirm_label: Some("OK".to_string()),
        cancel_label: None,
        danger: None,
        option: None,
        on_confirm: Rc::new(|_checked| {}),
    });
}

fn last_toast() -> Option<(String, ToastKind)> {
    UI_STORE.with(|s| {
        s.toasts
            .last()
            .map(|toast| (toast.text.clone(), toast.kind))
    })
}

// --- overlay store: PeerParty in the place of Friends ---

#[test]
fn shows_peerparty_where_friends_is_while_a_peerparty_game_runs_and_friends_again_after() {
    assert_eq!(rail_tabs(false), OVERLAY_TABS);
    assert_eq!(
        rail_tabs(true)
            .iter()
            .map(|tab| tab.as_str())
            .collect::<Vec<_>>(),
        [
            "performance",
            "music",
            "display",
            "downloads",
            "peerparty",
            "settings",
            "power"
        ]
    );
    assert_eq!(
        rail_tabs(true)
            .iter()
            .position(|tab| *tab == OverlayTab::Peerparty),
        OVERLAY_TABS
            .iter()
            .position(|tab| *tab == OverlayTab::Friends)
    );
    assert_eq!(
        tab_for_rail(OverlayTab::Friends, true),
        OverlayTab::Peerparty
    );
    assert_eq!(
        tab_for_rail(OverlayTab::Peerparty, false),
        OverlayTab::Friends
    );
    assert_eq!(tab_for_rail(OverlayTab::Music, true), OverlayTab::Music);
}

#[test]
fn moves_the_user_on_friends_to_peerparty_when_a_session_starts_and_back_when_it_ends() {
    ui_test(async {
        let rail = || OVERLAY_STORE.with(|s| (s.peer_party, s.tab));
        OVERLAY_STORE.set_peer_party(false);
        OVERLAY_STORE.set_tab(OverlayTab::Friends);
        OVERLAY_STORE.set_peer_party(true);
        assert_eq!(rail(), (true, OverlayTab::Peerparty));
        // Friends asked for while PeerParty stands in its place shows PeerParty.
        OVERLAY_STORE.set_tab(OverlayTab::Friends);
        assert_eq!(rail().1, OverlayTab::Peerparty);
        OVERLAY_STORE.set_peer_party(false);
        assert_eq!(rail(), (false, OverlayTab::Friends));
        // Another tab stays as it is.
        OVERLAY_STORE.set_tab(OverlayTab::Display);
        OVERLAY_STORE.set_peer_party(true);
        assert_eq!(rail().1, OverlayTab::Display);
    });
}

// --- overlay store ---

#[test]
fn closes_every_dialog_when_the_overlay_closes_so_none_comes_back_at_the_next_open() {
    ui_test(async {
        let api = window();
        open_over(&api, "x");
        confirm("Close X?");
        confirm("Shut down?");
        assert_eq!(UI_STORE.with(|s| s.modals.len()), 2);

        set_open(&api, false);
        assert_eq!(UI_STORE.with(|s| s.modals.len()), 0);
        assert!(!OVERLAY_STORE.with(|s| s.open));

        open_over(&api, "y");
        assert_eq!(UI_STORE.with(|s| s.modals.len()), 0);
        assert_eq!(
            OVERLAY_STORE.with(|s| s.game_id.clone()).as_deref(),
            Some("y")
        );
    });
}

#[test]
fn stays_closed_in_the_window_overlay_page_while_the_overlay_is_drawn_inside_a_game() {
    ui_test(async {
        let api = window();
        let over_spelunky = |ingame: Option<bool>| OverlayState {
            open: true,
            program: Some("Spel2.exe".to_string()),
            ingame,
            ..Default::default()
        };
        set_open(&api, false);
        overlay_state(&api, over_spelunky(Some(true)));
        assert!(!OVERLAY_STORE.with(|s| s.open));
        overlay_state(&api, over_spelunky(None));
        assert!(OVERLAY_STORE.with(|s| s.open));
    });
}

#[test]
fn keeps_a_dialog_opened_while_the_overlay_stays_open() {
    ui_test(async {
        let api = window();
        set_open(&api, true);
        confirm("Restart?");
        open_over(&api, "z");
        assert_eq!(UI_STORE.with(|s| s.modals.len()), 1);
    });
}

/// Not in the original's tests: the elevation prompt needs the desktop, so the in-game overlay is told to close before
/// the helper is asked for, and the helper does not wait for the close to finish.
#[test]
fn closes_the_ingame_overlay_before_the_power_helper_is_installed_or_removed() {
    ui_test(async {
        page::set_search("?overlay=1&ingame=1");
        let api = window();
        let _closing = api.close_overlay.answer_later();
        let calls = Arc::downgrade(&api);
        api.install_power_helper.always(move |_| {
            let api = calls.upgrade().expect("the test's API");
            assert_eq!(api.close_overlay.count(), 1);
            Err("cancelled".into())
        });
        OVERLAY_STORE.install_helper().await;
        assert_eq!(api.install_power_helper.count(), 1);

        let _closing = api.close_overlay.answer_later();
        let calls = Arc::downgrade(&api);
        api.remove_power_helper.always(move |_| {
            let api = calls.upgrade().expect("the test's API");
            assert_eq!(api.close_overlay.count(), 2);
            Err("cancelled".into())
        });
        OVERLAY_STORE.remove_helper().await;
        assert_eq!(api.remove_power_helper.count(), 1);
    });
}

/// Not in the original's tests: the window overlay stays open.
#[test]
fn keeps_the_window_overlay_open_while_the_power_helper_is_installed() {
    ui_test(async {
        let api = window();
        OVERLAY_STORE.install_helper().await;
        settle().await;
        assert_eq!(api.install_power_helper.count(), 1);
        assert_eq!(api.close_overlay.count(), 0);
    });
}

// --- overlay store: extras ---

fn extras(fps: i64) -> OverlayExtrasStatus {
    serde_json::from_value(json!({
        "rtss": { "state": "running", "version": "7.3.7" },
        "rtssTiles": true,
        "osdTile": true,
        "frameLimit": {
            "available": true, "fps": fps, "chosen": fps, "options": [0, 60], "exe": "Game.exe"
        },
        "sync": { "enabled": false, "available": true, "hz": 60 },
        "perfOverlay": { "level": 0, "available": true, "drawing": false },
        "autoHdr": {
            "enabled": true, "hdrOn": true, "available": true, "note": "Applies to games started next"
        },
        "cpuBoost": {
            "enabled": true, "available": true, "profile": "balanced", "overridden": false
        }
    }))
    .expect("an OverlayExtrasStatus")
}

fn live(fps: f64, watts: f64) -> LiveStats {
    LiveStats {
        fps: Some(fps),
        frame_time_ms: None,
        fps_source: Some(LiveStatsFpsSource::Rtss),
        watts: Some(watts),
    }
}

/// `useOverlayStore.getState().extras?.frameLimit.fps`.
fn shown_limit() -> Option<i64> {
    OVERLAY_STORE.with(|s| s.extras.as_ref().map(|extras| extras.frame_limit.fps))
}

/// `useOverlayStore.getState().live?.fps`.
fn shown_fps() -> Option<f64> {
    OVERLAY_STORE.with(|s| s.live.as_ref().and_then(|live| live.fps))
}

fn live_is_null() -> bool {
    OVERLAY_STORE.with(|s| s.live.is_none())
}

/// `const pending = refreshLive()`: started now, and the receiver answers when it is done.
fn start_refresh_live() -> oneshot::Receiver<()> {
    let refresh = OVERLAY_STORE.refresh_live();
    let (done, finished) = oneshot::channel();
    rt::spawn_detached(async move {
        refresh.await;
        let _ = done.send(());
    });
    finished
}

#[test]
fn reads_the_extras_at_each_open_and_follows_overlay_extras() {
    ui_test(async {
        let api = window();
        set_open(&api, false);
        api.get_overlay_extras.resolve_once(extras(30));
        set_open(&api, true);
        settle().await;
        assert_eq!(shown_limit(), Some(30));
        // Staying open (a new game under it) does not read again.
        open_over(&api, "g");
        settle().await;
        assert_eq!(api.get_overlay_extras.count(), 1);

        api.emit(PlayOutEvent::OverlayExtras(extras(45)));
        assert_eq!(shown_limit(), Some(45));
    });
}

#[test]
fn keeps_a_changes_answer_and_toasts_the_main_processs_sentence_on_failure() {
    ui_test(async {
        let api = window();
        api.set_frame_limit.resolve_once(extras(60));
        OVERLAY_STORE.set_frame_limit(60).await;
        assert_eq!(shown_limit(), Some(60));

        api.set_frame_limit.reject_once(
            "Error invoking remote method 'setFrameLimit': Error: Needs RivaTuner Statistics Server",
        );
        OVERLAY_STORE.set_frame_limit(30).await;
        assert_eq!(
            last_toast(),
            Some((
                "Needs RivaTuner Statistics Server".to_string(),
                ToastKind::Error
            ))
        );
        assert_eq!(api.set_frame_limit.calls(), [60, 30]);

        // `new TypeError('x is not a function')`: an ApiError has no class, its text names it.
        api.set_cpu_boost
            .reject_once("TypeError: x is not a function");
        OVERLAY_STORE.set_cpu_boost(false).await;
        assert_eq!(
            last_toast(),
            Some(("Could not change CPU boost".to_string(), ToastKind::Error))
        );
        assert_eq!(shown_limit(), Some(60));
    });
}

#[test]
fn clears_the_live_reading_when_it_fails_and_when_the_overlay_closes() {
    ui_test(async {
        let api = window();
        set_open(&api, true);
        api.get_live_stats.resolve_once(live(90.0, 12.0));
        OVERLAY_STORE.refresh_live().await;
        assert_eq!(shown_fps(), Some(90.0));
        api.get_live_stats.reject_once("gone");
        OVERLAY_STORE.refresh_live().await;
        assert!(live_is_null());

        api.get_live_stats.resolve_once(live(90.0, 12.0));
        OVERLAY_STORE.refresh_live().await;
        assert_eq!(shown_fps(), Some(90.0));
        set_open(&api, false);
        assert!(live_is_null());
    });
}

#[test]
fn drops_a_live_reading_that_answers_after_the_overlay_closed() {
    ui_test(async {
        let api = window();
        set_open(&api, true);
        let answer = api.get_live_stats.answer_later();
        let pending = start_refresh_live();
        settle().await;
        // A second tick while the first is in flight is skipped (readings never land out of order).
        OVERLAY_STORE.refresh_live().await;
        assert_eq!(api.get_live_stats.count(), 1);
        set_open(&api, false);
        let _ = answer.send(Ok(live(144.0, 20.0)));
        pending.await.expect("the read finished");
        assert!(live_is_null());
        set_open(&api, true);
        assert!(live_is_null());
    });
}

#[test]
fn polls_again_when_a_live_reading_never_answers_and_drops_its_late_answer() {
    ui_test(async {
        let api = window();
        rt::set_system_time(1_000_000);
        set_open(&api, true);
        let answer = api.get_live_stats.answer_later();
        let hung = start_refresh_live();
        settle().await;

        // Still inside the bound: the tick is skipped.
        rt::set_system_time(1_000_000 + LIVE_STATS_TIMEOUT_MS - 1);
        OVERLAY_STORE.refresh_live().await;
        assert_eq!(api.get_live_stats.count(), 1);

        // Past it: the hung call is given up and the next tick asks again.
        rt::set_system_time(1_000_000 + LIVE_STATS_TIMEOUT_MS);
        api.get_live_stats.resolve_once(live(60.0, 10.0));
        OVERLAY_STORE.refresh_live().await;
        assert_eq!(api.get_live_stats.count(), 2);
        assert_eq!(shown_fps(), Some(60.0));

        // The hung call answers at last: its stale reading is not shown and it does not disturb the polling.
        let _ = answer.send(Ok(live(144.0, 20.0)));
        hung.await.expect("the read finished");
        assert_eq!(shown_fps(), Some(60.0));
        api.get_live_stats.resolve_once(live(61.0, 10.0));
        OVERLAY_STORE.refresh_live().await;
        assert_eq!(api.get_live_stats.count(), 3);
        assert_eq!(shown_fps(), Some(61.0));
    });
}

#[test]
fn a_late_failure_of_a_given_up_live_call_does_not_clear_the_newer_reading() {
    ui_test(async {
        let api = window();
        rt::set_system_time(2_000_000);
        set_open(&api, true);
        let fail = api.get_live_stats.answer_later();
        let hung = start_refresh_live();
        settle().await;
        rt::set_system_time(2_000_000 + LIVE_STATS_TIMEOUT_MS);
        api.get_live_stats.resolve_once(live(60.0, 10.0));
        OVERLAY_STORE.refresh_live().await;
        let _ = fail.send(Err("gone".into()));
        hung.await.expect("the read finished");
        assert_eq!(shown_fps(), Some(60.0));
    });
}

#[test]
fn says_when_the_extras_could_not_be_read_until_a_reading_comes() {
    ui_test(async {
        let api = window();
        let unavailable = || OVERLAY_STORE.with(|s| s.extras_unavailable);
        api.get_overlay_extras.reject_once("not ready");
        OVERLAY_STORE.refresh_extras().await;
        assert!(unavailable());
        assert_eq!(shown_limit(), None);
        api.get_overlay_extras.resolve_once(extras(30));
        OVERLAY_STORE.refresh_extras().await;
        assert!(!unavailable());
        OVERLAY_STORE.set_state(|s| s.extras_unavailable = true);
        api.emit(PlayOutEvent::OverlayExtras(extras(45)));
        assert!(!unavailable());
    });
}
