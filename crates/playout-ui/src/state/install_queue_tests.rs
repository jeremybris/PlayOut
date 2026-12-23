//! The port of installQueue.test.ts.

pub(super) mod api;

use indexmap::IndexMap;
use playout_shared::types::{
    Game, InstallProgress, InstallQueueEntry, InstallQueueEntryKind, InstallQueueEntrySource,
    InstallQueueEntryState, InstallState, PlayOutEvent, StoreSourceId,
};
use serde_json::{json, Value};

use self::api::TestApi;
use super::install_queue::{
    self, is_installed_here, queue_all_paused, queue_busy_with_other, queue_move_focus_part,
    queue_paused, queue_paused_text, queue_place_text, queue_position, queue_starting,
    queue_summary, queue_waiting_for, queued_toast_text, rom_download_toast_text, QueueSummary,
    INSTALL_QUEUE_STORE,
};
use super::installs::{install_stalled, INSTALLS_STORE};
use super::ui::{ToastKind, UI_STORE};
use crate::store::Shared;
use crate::testing::ui_test;

/// The toasts shown, as "<kind>:<text>".
pub(super) fn toasts() -> Vec<String> {
    UI_STORE
        .get_state()
        .toasts
        .iter()
        .map(|toast| {
            let kind = match toast.kind {
                ToastKind::Info => "info",
                ToastKind::Success => "success",
                ToastKind::Warning => "warning",
                ToastKind::Error => "error",
            };
            format!("{kind}:{}", toast.text)
        })
        .collect()
}

/// A game as the tests' TypeScript wrote it, with `over` laid over it.
pub(super) fn game(id: &str, title: &str, over: Value) -> Game {
    let mut game = json!({
        "id": id,
        "source": "steam",
        "externalId": id,
        "platformId": "steam",
        "title": title,
        "sortTitle": title.to_lowercase(),
        "installed": true,
        "launch": { "kind": "uri", "uri": "" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Value::Object(game), Value::Object(over)) = (&mut game, over) {
        game.extend(over);
    }
    serde_json::from_value(game).expect("a game")
}

const ACTIVE: InstallQueueEntryState = InstallQueueEntryState::Active;
const WAITING: InstallQueueEntryState = InstallQueueEntryState::Waiting;

fn entry(game_id: &str, state: InstallQueueEntryState) -> InstallQueueEntry {
    InstallQueueEntry {
        game_id: game_id.to_string(),
        title: game_id.to_uppercase(),
        kind: InstallQueueEntryKind::Store,
        source: InstallQueueEntrySource::Steam,
        from: "Steam".to_string(),
        state,
        added_at: "2026-11-13T00:00:00.000Z".to_string(),
        waiting_for: None,
        paused: None,
    }
}

fn host_rom(game_id: &str, state: InstallQueueEntryState) -> InstallQueueEntry {
    InstallQueueEntry {
        kind: InstallQueueEntryKind::HostRom,
        source: InstallQueueEntrySource::Host,
        from: "Living Room PC".to_string(),
        ..entry(game_id, state)
    }
}

fn paused(entry: InstallQueueEntry) -> InstallQueueEntry {
    InstallQueueEntry {
        paused: Some(true),
        ..entry
    }
}

fn progress(game_id: &str, state: InstallState) -> InstallProgress {
    InstallProgress {
        game_id: game_id.to_string(),
        source: StoreSourceId::Steam,
        state,
        percent: None,
        bytes_done: None,
        bytes_total: None,
        message: None,
        stalled: None,
        started_at: String::new(),
        updated_at: String::new(),
    }
}

fn set_entries(entries: Vec<InstallQueueEntry>) {
    INSTALL_QUEUE_STORE.set_state(|s| s.entries = Shared::new(entries));
}

fn set_installs(installs: Vec<InstallProgress>) {
    let installs: IndexMap<String, InstallProgress> = installs
        .into_iter()
        .map(|p| (p.game_id.clone(), p))
        .collect();
    INSTALLS_STORE.set_state(|s| s.installs = Shared::new(installs));
}

fn queued_ids() -> Vec<String> {
    INSTALL_QUEUE_STORE.with(|s| s.entries.iter().map(|e| e.game_id.clone()).collect())
}

fn install_state(game_id: &str) -> Option<InstallState> {
    INSTALLS_STORE.with(|s| s.installs.get(game_id).map(|p| p.state))
}

// describe('install queue store')

#[test]
fn mirrors_get_install_queue_and_every_installs_queue_event() {
    ui_test(async {
        let api = TestApi::provide();
        install_queue::init();
        api.get_install_queue.resolve_once(vec![entry("a", ACTIVE)]);
        INSTALL_QUEUE_STORE.refresh().await;
        assert_eq!(queued_ids(), ["a"]);
        api.emit(PlayOutEvent::InstallsQueue(vec![
            entry("b", ACTIVE),
            entry("c", WAITING),
        ]));
        assert_eq!(queued_ids(), ["b", "c"]);
    });
}

#[test]
fn numbers_the_places_0_for_the_active_game_1_for_the_next_null_when_not_queued() {
    ui_test(async {
        let entries = [entry("a", ACTIVE), entry("b", WAITING), entry("c", WAITING)];
        assert_eq!(queue_position(&entries, "a", None), Some(0));
        assert_eq!(queue_position(&entries, "b", None), Some(1));
        assert_eq!(queue_position(&entries, "c", None), Some(2));
        assert_eq!(queue_position(&entries, "x", None), None);
        // A game installed on this PC is never queued, whatever the queue still says: it keeps Play.
        assert_eq!(queue_position(&entries, "a", Some(true)), None);
        assert_eq!(queue_position(&entries, "b", Some(true)), None);
        assert!(is_installed_here(Some(&game("g", "G", json!({})))));
        let remote = json!({
            "remote": {
                "hostId": "h",
                "hostName": "H",
                "hostGameId": "g",
                "streamable": true,
                "downloadable": false
            }
        });
        assert!(!is_installed_here(Some(&game("g", "G", remote))));
        assert!(!is_installed_here(Some(&game(
            "g",
            "G",
            json!({ "installed": false })
        ))));
        assert!(!is_installed_here(None));
        // Between two downloads nothing is active yet: the first waiting game is still next.
        assert_eq!(queue_position(&[entry("b", WAITING)], "b", None), Some(1));
        assert_eq!(
            [1, 2, 3, 4, 11, 12, 13, 21, 22].map(queue_place_text),
            [
                "Next in line",
                "2nd in line",
                "3rd in line",
                "4th in line",
                "11th in line",
                "12th in line",
                "13th in line",
                "21st in line",
                "22nd in line",
            ]
        );
    });
}

#[test]
fn names_the_download_a_queued_game_waits_for() {
    ui_test(async {
        set_entries(vec![entry("a", ACTIVE), entry("b", WAITING)]);
        assert_eq!(
            queued_toast_text("B", "b"),
            "B is queued; it starts after A"
        );
        assert!(queue_busy_with_other("b"));
        assert!(!queue_busy_with_other("a"));
        set_entries(Vec::new());
        assert!(!queue_busy_with_other("b"));
    });
}

#[test]
fn stopping_the_active_store_install_forgets_its_progress_and_says_the_store_may_keep_going() {
    ui_test(async {
        let api = TestApi::provide();
        install_queue::init();
        api.remove_from_install_queue.always(|_| Ok(()));
        set_entries(vec![entry("a", ACTIVE), entry("b", WAITING)]);
        set_installs(vec![progress("a", InstallState::Downloading)]);

        INSTALL_QUEUE_STORE.remove("b").await;
        assert_eq!(api.remove_from_install_queue.calls(), ["b"]);
        assert!(toasts().is_empty());

        INSTALL_QUEUE_STORE.remove("a").await;
        assert_eq!(install_state("a"), None);
        assert_eq!(
            toasts(),
            ["info:Stopped tracking the install of A. Steam keeps downloading it."]
        );
    });
}

#[test]
fn says_the_store_keeps_downloading_even_when_the_queue_event_dropped_the_bar_before_the_answer() {
    ui_test(async {
        let api = TestApi::provide();
        install_queue::init();
        // The core sends 'installs:queue' before remove_from_install_queue answers; its listener drops the running
        // bar.
        let events = api.events();
        api.remove_from_install_queue.always(move |_| {
            events.emit(&PlayOutEvent::InstallsQueue(Vec::new()));
            Ok(())
        });
        set_entries(vec![entry("a", ACTIVE)]);
        set_installs(vec![progress("a", InstallState::Downloading)]);
        INSTALL_QUEUE_STORE.remove("a").await;
        assert_eq!(install_state("a"), None);
        assert_eq!(
            toasts(),
            ["info:Stopped tracking the install of A. Steam keeps downloading it."]
        );
    });
}

#[test]
fn reads_why_a_waiting_game_is_held_back_and_toasts_a_rom_download_from_the_queue_it_left() {
    ui_test(async {
        let why = "Waiting for Living Room PC to come back online";
        let held = InstallQueueEntry {
            waiting_for: Some(why.to_string()),
            ..host_rom("r", WAITING)
        };
        let entries = vec![entry("a", ACTIVE), held];
        assert_eq!(queue_waiting_for(&entries, "r").as_deref(), Some(why));
        assert_eq!(queue_waiting_for(&entries, "a"), None);
        set_entries(entries);
        let host = Some("Living Room PC");
        assert_eq!(rom_download_toast_text("R", "r", host), why);

        set_entries(vec![entry("a", ACTIVE), host_rom("r", WAITING)]);
        assert_eq!(
            rom_download_toast_text("R", "r", host),
            "R is queued; it starts after A"
        );

        set_entries(vec![host_rom("r", ACTIVE)]);
        assert_eq!(
            rom_download_toast_text("R", "r", host),
            "Downloading R from Living Room PC…"
        );
        // Not listed (it ended at once): read as started.
        set_entries(Vec::new());
        assert_eq!(rom_download_toast_text("R", "r", None), "Downloading R…");
    });
}

#[test]
fn removing_a_store_install_that_never_reported_progress_starting_says_it_was_cancelled() {
    ui_test(async {
        let api = TestApi::provide();
        install_queue::init();
        api.remove_from_install_queue.always(|_| Ok(()));
        set_entries(vec![entry("a", ACTIVE)]);
        INSTALL_QUEUE_STORE.remove("a").await;
        assert_eq!(toasts(), ["info:Cancelled the install of A"]);

        // An earlier attempt that failed counts as no progress too.
        UI_STORE.set_state(|s| s.toasts = Default::default());
        set_entries(vec![entry("b", ACTIVE)]);
        set_installs(vec![progress("b", InstallState::Failed)]);
        INSTALL_QUEUE_STORE.remove("b").await;
        assert_eq!(toasts(), ["info:Cancelled the install of B"]);
    });
}

#[test]
fn drops_the_bar_of_a_store_install_stopped_from_the_other_window_keeps_a_finished_one() {
    ui_test(async {
        let api = TestApi::provide();
        install_queue::init();
        set_entries(vec![entry("a", ACTIVE), entry("b", WAITING)]);
        set_installs(vec![progress("a", InstallState::Downloading)]);
        api.emit(PlayOutEvent::InstallsQueue(vec![entry("b", ACTIVE)]));
        assert_eq!(install_state("a"), None);

        // Ended on its own: 'done' arrived first and stays for the panel.
        set_installs(vec![progress("b", InstallState::Done)]);
        api.emit(PlayOutEvent::InstallsQueue(Vec::new()));
        assert_eq!(install_state("b"), Some(InstallState::Done));
    });
}

#[test]
fn toasts_a_failed_change_instead_of_throwing() {
    ui_test(async {
        let api = TestApi::provide();
        api.move_in_install_queue.reject_once("nope");
        INSTALL_QUEUE_STORE.move_("b", -1).await;
        assert_eq!(api.move_in_install_queue.calls(), [("b".to_string(), -1)]);
        assert_eq!(toasts(), ["error:nope"]);
    });
}

// describe('pausing')

#[test]
fn pauses_one_game_or_all_only_an_active_store_install_that_was_not_paused_yet_toasts_where_to_pause_it(
) {
    ui_test(async {
        let api = TestApi::provide();
        api.pause_install.always(|_| Ok(()));
        set_entries(vec![
            entry("a", ACTIVE),
            entry("b", WAITING),
            host_rom("r", WAITING),
        ]);
        INSTALL_QUEUE_STORE.pause(Some("b")).await;
        assert_eq!(api.pause_install.calls(), [Some("b".to_string())]);
        assert!(toasts().is_empty());
        INSTALL_QUEUE_STORE.pause(None).await;
        assert_eq!(api.pause_install.calls().last(), Some(&None));
        assert_eq!(
            toasts(),
            ["info:Steam keeps downloading A until you pause it there too"]
        );
        // Already paused: no second toast.
        set_entries(vec![paused(entry("a", ACTIVE))]);
        INSTALL_QUEUE_STORE.pause(Some("a")).await;
        assert_eq!(toasts().len(), 1);
    });
}

#[test]
fn resumes_one_game_or_all_and_toasts_a_failed_call_instead_of_throwing() {
    ui_test(async {
        let api = TestApi::provide();
        api.resume_install.resolve_once(());
        INSTALL_QUEUE_STORE.resume(None).await;
        assert_eq!(api.resume_install.calls(), [None]);
        api.pause_install.reject_once("boom");
        api.resume_install.reject_once("boom");
        set_entries(vec![entry("a", ACTIVE)]);
        INSTALL_QUEUE_STORE.pause(Some("a")).await;
        INSTALL_QUEUE_STORE.resume(Some("a")).await;
        assert!(toasts().iter().all(|toast| toast.starts_with("error:")));
        assert_eq!(toasts().len(), 2);
    });
}

#[test]
fn reads_paused_games_all_paused_and_the_paused_note() {
    ui_test(async {
        let entries = [entry("a", ACTIVE), paused(entry("b", WAITING))];
        assert!(queue_paused(&entries, "b"));
        assert!(!queue_paused(&entries, "a"));
        assert!(!queue_paused(&entries, "x"));
        assert!(!queue_all_paused(&entries));
        assert!(queue_all_paused(&entries.map(paused)));
        assert!(!queue_all_paused(&[]));
        assert_eq!(
            queue_paused_text(&host_rom("r", WAITING), Some(41.6)),
            "Paused at 42%"
        );
        assert_eq!(queue_paused_text(&entry("b", WAITING), None), "Paused");
        let active = entry("a", ACTIVE);
        assert_eq!(
            queue_paused_text(&active, None),
            "Paused · also pause it in Steam"
        );
        assert_eq!(
            queue_paused_text(&active, Some(30.0)),
            "Paused · also pause it in Steam"
        );
    });
}

#[test]
fn summarizes_the_queue_for_the_system_bar_no_percent_once_the_active_or_with_none_every_game_is_paused(
) {
    ui_test(async {
        let summary = |text: Option<&str>, label: &str, paused: bool| QueueSummary {
            text: text.map(str::to_string),
            label: label.to_string(),
            paused,
        };
        assert_eq!(
            queue_summary(&[entry("a", ACTIVE), entry("b", WAITING)], Some(41.6)),
            summary(Some("42%"), "Downloading A (42%), 1 waiting", false)
        );
        assert_eq!(
            queue_summary(
                &[paused(entry("a", ACTIVE)), entry("b", WAITING)],
                Some(41.6)
            ),
            summary(None, "A paused, 1 waiting", true)
        );
        assert_eq!(
            queue_summary(&[paused(host_rom("r", WAITING))], None),
            summary(None, "Downloads paused, 1 waiting", true)
        );
        // Nothing active but a game not paused (held back, about to start): not paused.
        assert_eq!(
            queue_summary(&[paused(entry("r", WAITING)), entry("b", WAITING)], None),
            summary(None, "Downloads, 2 waiting", false)
        );
    });
}

// describe('queueMoveFocusPart')

fn queue() -> [InstallQueueEntry; 4] {
    [
        entry("a", ACTIVE),
        entry("b", WAITING),
        entry("c", WAITING),
        entry("d", WAITING),
    ]
}

#[test]
fn keeps_the_pressed_arrow_while_it_is_still_enabled() {
    assert_eq!(queue_move_focus_part(&queue(), "c", "up"), Some("up"));
    assert_eq!(queue_move_focus_part(&queue(), "c", "down"), Some("down"));
}

#[test]
fn moves_to_the_other_arrow_once_the_pressed_one_turned_disabled_at_the_top_or_the_bottom() {
    // Moved up to first place: Move up is disabled now.
    assert_eq!(queue_move_focus_part(&queue(), "b", "up"), Some("down"));
    // Moved down to the last place: Move down is disabled now.
    assert_eq!(queue_move_focus_part(&queue(), "d", "down"), Some("up"));
}

#[test]
fn falls_back_to_remove_when_both_arrows_are_disabled_the_only_waiting_game() {
    let lone = [entry("a", ACTIVE), entry("b", WAITING)];
    assert_eq!(queue_move_focus_part(&lone, "b", "up"), Some("remove"));
    assert_eq!(queue_move_focus_part(&lone, "b", "down"), Some("remove"));
}

#[test]
fn is_null_once_the_game_is_no_longer_waiting() {
    assert_eq!(queue_move_focus_part(&queue(), "a", "up"), None);
    assert_eq!(queue_move_focus_part(&queue(), "x", "down"), None);
}

// describe('queueStarting')

#[test]
fn is_the_active_game_place_0_before_any_progress_never_a_waiting_or_unqueued_one() {
    assert!(queue_starting(Some(0), None));
    assert!(!queue_starting(Some(1), None));
    assert!(!queue_starting(None, None));
}

#[test]
fn treats_ended_progress_failed_cancelled_as_none_running_or_done_progress_as_progress() {
    assert!(queue_starting(Some(0), Some("failed")));
    assert!(queue_starting(Some(0), Some("cancelled")));
    assert!(!queue_starting(Some(0), Some("downloading")));
    assert!(!queue_starting(Some(0), Some("starting")));
    assert!(!queue_starting(Some(0), Some("done")));
}

#[test]
fn reads_a_resumed_rom_download_its_turn_came_last_event_paused_as_starting_a_paused_waiting_one_is_not(
) {
    assert!(queue_starting(Some(0), Some("paused")));
    assert!(!queue_starting(Some(1), Some("paused")));
}

// describe('installStalled')

#[test]
fn is_true_for_a_running_install_main_flagged_stalled_whatever_language_its_message_is_in() {
    let stalled = |state: InstallState| InstallProgress {
        stalled: Some(true),
        ..progress("a", state)
    };
    assert!(install_stalled(Some(&stalled(InstallState::Downloading))));
    assert!(!install_stalled(Some(&progress(
        "a",
        InstallState::Downloading
    ))));
    assert!(!install_stalled(Some(&stalled(InstallState::Failed))));
    assert!(!install_stalled(Some(&stalled(InstallState::Done))));
    assert!(!install_stalled(None::<&InstallProgress>));
}
