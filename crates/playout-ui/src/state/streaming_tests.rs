//! The port of streaming.test.ts.

pub(super) mod api;

use std::sync::Arc;

use indexmap::IndexMap;
use playout_shared::api::ApiError;
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    Game, InstallQueueEntry, InstallQueueEntryKind, InstallQueueEntrySource,
    InstallQueueEntryState, PlayOutEvent, PlayOutEventName, RemoteGameInfo, RomDownloadProgress,
    RomDownloadProgressState, ScreenRemoteLibrary, StreamSession, StreamSessionState,
    StreamingIgdbLoginPayload, StreamingLoginsPayload, StreamingStatus, StreamingUpdatesPayload,
};
use regex::Regex;
use serde_json::{json, Value};

use self::api::TestApi;
use super::install_queue::INSTALL_QUEUE_STORE;
use super::install_queue_tests::{self, toasts};
use super::settings::SETTINGS_STORE;
use super::streaming::{self, remote_for, STREAMING_STORE};
use super::ui::{Modal, UI_STORE};
use crate::store::Shared;
use crate::testing::ui_test;

fn info(host_id: &str, host_game_id: &str) -> RemoteGameInfo {
    let host_name = if host_id == "h1" {
        "Living Room PC"
    } else {
        "Office PC"
    };
    RemoteGameInfo {
        host_id: host_id.to_string(),
        host_name: host_name.to_string(),
        host_game_id: host_game_id.to_string(),
        streamable: true,
        downloadable: false,
        size_bytes: None,
        offline: None,
        ra_hash: None,
    }
}

fn game(id: &str) -> Game {
    install_queue_tests::game(id, id, json!({}))
}

fn library() -> ScreenRemoteLibrary {
    let host_only = Game {
        remote: Some(info("h1", "steam:2")),
        ..game("remote:h1:steam:2")
    };
    ScreenRemoteLibrary {
        games: vec![host_only],
        also_on_host: IndexMap::from([(
            "steam:1".to_string(),
            vec![info("h1", "steam:1"), info("h2", "steam:1")],
        )]),
        recomp_sources: None,
        updated_at: "2026-11-07T00:00:00.000Z".to_string(),
    }
}

/// `beforeEach`: the module imported, with the API of the test. Every test has a window (so stores) of its own.
fn set_up() -> Arc<TestApi> {
    let api = TestApi::provide();
    streaming::init();
    api
}

fn download(
    game_id: &str,
    state: RomDownloadProgressState,
    done: i64,
    message: Option<&str>,
) -> RomDownloadProgress {
    RomDownloadProgress {
        game_id: game_id.to_string(),
        host_id: "h1".to_string(),
        state,
        bytes_done: done,
        bytes_total: 100,
        percent: done as f64,
        message: message.map(str::to_string),
        host_offline: None,
        installed_game_id: None,
    }
}

/// A download whose host went offline: failed, but waited for.
fn offline(game_id: &str, message: &str) -> RomDownloadProgress {
    RomDownloadProgress {
        host_offline: Some(true),
        ..download(game_id, RomDownloadProgressState::Failed, 0, Some(message))
    }
}

fn shown(game_id: &str) -> Option<RomDownloadProgress> {
    STREAMING_STORE.with(|s| s.downloads.get(game_id).cloned())
}

/// A host ROM waiting in the install queue.
fn queued(game_id: &str, title: &str) -> InstallQueueEntry {
    InstallQueueEntry {
        game_id: game_id.to_string(),
        title: title.to_string(),
        kind: InstallQueueEntryKind::HostRom,
        source: InstallQueueEntrySource::Host,
        from: "Living Room PC".to_string(),
        state: InstallQueueEntryState::Waiting,
        added_at: "2026-11-13T00:00:00.000Z".to_string(),
        waiting_for: None,
        paused: None,
    }
}

// describe('remoteFor')

#[test]
fn gives_the_hosts_that_also_have_a_local_game_or_a_host_only_game_its_own_host() {
    let remote = library();
    let hosts: Vec<&str> = remote_for(Some(&remote), "steam:1")
        .iter()
        .map(|r| r.host_id.as_str())
        .collect();
    assert_eq!(hosts, ["h1", "h2"]);
    assert_eq!(
        remote_for(Some(&remote), "remote:h1:steam:2"),
        [info("h1", "steam:2")]
    );
    // PORT-NOTE: the original also checked that the empty array is the same one every time, so a selector does not
    // re-render forever; here selectors compare lists by content.
    assert!(remote_for(Some(&remote), "steam:3").is_empty());
    assert!(remote_for(None, "steam:1").is_empty());
}

// describe('useStreamingStore')

#[test]
fn subscribes_to_the_seven_streaming_events_at_import() {
    // PORT-NOTE: the original read the listeners its mock was given; a window's listeners cannot be listed, so this
    // reads the module. The tests below play the events.
    let listens = Regex::new(r"api_ctx::on\(PlayOutEventName::(Streaming\w+)").expect("regex");
    let mut events: Vec<&str> = listens
        .captures_iter(include_str!("streaming.rs"))
        .map(|found| {
            PlayOutEventName::ALL
                .iter()
                .find(|event| format!("{event:?}") == found[1])
                .expect("an event")
                .as_str()
        })
        .collect();
    events.sort_unstable();
    assert_eq!(
        events,
        [
            "streaming:download",
            "streaming:igdb-login",
            "streaming:library",
            "streaming:logins",
            "streaming:session",
            "streaming:status",
            "streaming:updates"
        ]
    );
}

#[test]
fn toasts_the_updates_and_dlc_a_host_sent_for_a_game_already_here_and_a_failure() {
    ui_test(async {
        let api = set_up();
        let updates = StreamingUpdatesPayload {
            title: "TotK".to_string(),
            host_name: "Den".to_string(),
            files: 2,
            bytes: 3 * 1024_i64.pow(3) / 2,
            error: None,
        };
        api.emit(PlayOutEvent::StreamingUpdates(updates.clone()));
        api.emit(PlayOutEvent::StreamingUpdates(StreamingUpdatesPayload {
            files: 0,
            bytes: 0,
            error: Some("Not enough space".to_string()),
            ..updates
        }));
        assert_eq!(
            toasts(),
            [
                "success:TotK: 2 update and DLC file(s) (1.5 GB) downloaded from Den",
                "error:TotK: its updates and DLC could not be downloaded from Den: Not enough space"
            ]
        );
    });
}

#[test]
fn toasts_the_services_a_paired_hosts_logins_filled() {
    ui_test(async {
        let api = set_up();
        api.emit(PlayOutEvent::StreamingLogins(StreamingLoginsPayload {
            host_name: "Living Room PC".to_string(),
            services: vec!["SteamGridDB".to_string(), "Steam".to_string()],
        }));
        assert_eq!(
            toasts(),
            ["success:Using Living Room PC's logins for SteamGridDB, Steam"]
        );
    });
}

#[test]
fn toasts_a_paired_pcs_igdb_login_taken_here() {
    ui_test(async {
        let api = set_up();
        api.emit(PlayOutEvent::StreamingIgdbLogin(
            StreamingIgdbLoginPayload {
                pc_name: "Den".to_string(),
            },
        ));
        assert_eq!(toasts(), ["success:IGDB login updated from Den"]);
    });
}

#[test]
fn load_reads_the_status_and_the_remote_library_and_keeps_either_when_the_other_fails() {
    ui_test(async {
        let api = set_up();
        api.get_streaming_status.reject_once("no");
        api.get_remote_library.resolve_once(library());
        STREAMING_STORE.load().await;
        let state = STREAMING_STORE.get_state();
        assert!(state.status.is_none());
        assert_eq!(state.remote.as_ref().map(|r| r.games.len()), Some(1));
    });
}

#[test]
fn follows_the_library_and_session_events_and_toasts_a_failed_stream_once() {
    ui_test(async {
        let api = set_up();
        api.emit(PlayOutEvent::StreamingLibrary(library()));
        let remote = STREAMING_STORE.get_state().remote.clone().expect("remote");
        assert_eq!(remote.also_on_host["steam:1"].len(), 2);

        let events = api.events();
        api.stream_game.always(move |_| {
            events.emit(&PlayOutEvent::StreamingSession(StreamSession {
                game_id: "steam:1".to_string(),
                host_id: "h2".to_string(),
                host_name: "Office PC".to_string(),
                state: StreamSessionState::Error,
                message: Some("Office PC is busy".to_string()),
            }));
            Err(ApiError::new(
                "Error invoking remote method 'playout:streamGame': Error: busy",
            ))
        });
        STREAMING_STORE
            .stream_game(&game("steam:1"), Some("h2"))
            .await;
        assert_eq!(
            api.stream_game.calls(),
            [("steam:1".to_string(), Some("h2".to_string()))]
        );
        let errors: Vec<String> = toasts()
            .into_iter()
            .filter(|toast| toast.starts_with("error:"))
            .collect();
        assert_eq!(errors, ["error:Office PC is busy"]);
        let session = STREAMING_STORE.get_state().session.clone();
        assert_eq!(session.map(|s| s.state), Some(StreamSessionState::Error));
    });
}

#[test]
fn toasts_a_stream_failure_that_came_without_a_session_event_without_the_ipc_prefix() {
    ui_test(async {
        let api = set_up();
        api.stream_game.reject_once(
            "Error invoking remote method 'playout:streamGame': Error: No paired computer",
        );
        STREAMING_STORE.stream_game(&game("steam:9"), None).await;
        assert!(
            toasts().contains(&"error:Could not stream steam:9: No paired computer".to_string())
        );
    });
}

#[test]
fn tracks_rom_downloads_a_cancelled_one_disappears() {
    ui_test(async {
        let api = set_up();
        let id = "remote:h1:rom:snes:x";
        api.emit(PlayOutEvent::StreamingDownload(download(
            id,
            RomDownloadProgressState::Downloading,
            40,
            None,
        )));
        assert_eq!(shown(id).map(|d| d.percent), Some(40.0));
        api.emit(PlayOutEvent::StreamingDownload(download(
            id,
            RomDownloadProgressState::Cancelled,
            40,
            None,
        )));
        assert!(STREAMING_STORE.with(|s| s.downloads.is_empty()));
        api.emit(PlayOutEvent::StreamingDownload(RomDownloadProgress {
            installed_game_id: Some("rom:snes:x".to_string()),
            ..download(id, RomDownloadProgressState::Done, 100, None)
        }));
        assert_eq!(
            shown(id).map(|d| d.state),
            Some(RomDownloadProgressState::Done)
        );
        assert!(toasts().iter().any(|toast| toast.starts_with("success:")));
    });
}

#[test]
fn keeps_a_paused_download_quietly_while_its_game_is_queued_and_drops_it_once_the_game_left_the_queue(
) {
    ui_test(async {
        let api = set_up();
        let id = "remote:h:paused";
        api.emit(PlayOutEvent::StreamingDownload(download(
            id,
            RomDownloadProgressState::Paused,
            40,
            None,
        )));
        assert_eq!(shown(id).map(|d| d.percent), Some(40.0));
        assert!(toasts().is_empty());
        api.emit(PlayOutEvent::InstallsQueue(vec![InstallQueueEntry {
            paused: Some(true),
            ..queued(id, "Paused")
        }]));
        assert!(shown(id).is_some());
        api.emit(PlayOutEvent::InstallsQueue(vec![]));
        assert!(shown(id).is_none());
    });
}

#[test]
fn says_a_host_that_went_offline_mid_download_is_waited_for_not_that_the_download_failed() {
    ui_test(async {
        let api = set_up();
        api.emit(PlayOutEvent::StreamingDownload(offline(
            "remote:h:x",
            "Waiting for Living Room PC to come back",
        )));
        assert!(toasts().contains(&"info:Waiting for Living Room PC to come back".to_string()));
        assert!(!toasts().iter().any(|toast| toast.starts_with("error:")));
    });
}

#[test]
fn drops_a_host_offline_wait_once_its_host_is_back_or_its_game_left_the_queue_and_keeps_real_failures(
) {
    ui_test(async {
        let api = set_up();
        let message = "Waiting for Living Room PC to come back online";
        let waiting = "remote:h:wait";
        let broken = "remote:h:bad";
        api.emit(PlayOutEvent::StreamingDownload(offline(waiting, message)));
        api.emit(PlayOutEvent::StreamingDownload(download(
            broken,
            RomDownloadProgressState::Failed,
            0,
            Some("Disk full"),
        )));
        // Still queued and held back for its host: the wait stays (the queue row and game page show it).
        api.emit(PlayOutEvent::InstallsQueue(vec![InstallQueueEntry {
            waiting_for: Some(message.to_string()),
            ..queued(waiting, "Wait")
        }]));
        assert!(shown(waiting).is_some());
        // The host answered again (no waiting_for) while another game downloads: the old wait goes.
        api.emit(PlayOutEvent::InstallsQueue(vec![queued(waiting, "Wait")]));
        assert!(shown(waiting).is_none());
        api.emit(PlayOutEvent::StreamingDownload(offline(waiting, message)));
        // Removed from the queue: no stale "Waiting for…" + Retry; the real failure keeps its message.
        api.emit(PlayOutEvent::InstallsQueue(vec![]));
        assert!(shown(waiting).is_none());
        assert_eq!(
            shown(broken).and_then(|d| d.message).as_deref(),
            Some("Disk full")
        );
    });
}

#[test]
fn passes_downloads_cancels_and_stops_through_to_the_api() {
    ui_test(async {
        let api = set_up();
        let id = "remote:h1:rom:snes:x";
        api.download_remote_rom.resolve_once(());
        api.cancel_remote_rom_download.resolve_once(());
        api.stop_stream.resolve_once(());
        STREAMING_STORE.download_rom(&game(id)).await;
        STREAMING_STORE.cancel_download(id).await;
        STREAMING_STORE.stop_stream().await;
        assert_eq!(api.download_remote_rom.calls(), [id]);
        assert_eq!(api.cancel_remote_rom_download.calls(), [id]);
        assert_eq!(api.stop_stream.count(), 1);
        // Started from a cover the menu closes: a toast says the download began.
        assert!(toasts().contains(&"info:Downloading remote:h1:rom:snes:x…".to_string()));
    });
}

#[test]
fn says_a_download_waits_in_the_install_queue_while_another_game_downloads() {
    ui_test(async {
        let api = set_up();
        let id = "remote:h1:rom:snes:x";
        api.download_remote_rom.resolve_once(());
        INSTALL_QUEUE_STORE.set_state(|s| {
            s.entries = Shared::new(vec![InstallQueueEntry {
                kind: InstallQueueEntryKind::Store,
                source: InstallQueueEntrySource::Steam,
                from: "Steam".to_string(),
                state: InstallQueueEntryState::Active,
                ..queued("steam:9", "Hades")
            }]);
        });
        STREAMING_STORE.download_rom(&game(id)).await;
        assert_eq!(api.download_remote_rom.calls(), [id]);
        assert_eq!(
            toasts(),
            ["info:remote:h1:rom:snes:x is queued; it starts after Hades"]
        );
    });
}

#[test]
fn says_a_download_waits_for_its_offline_host_from_the_queue_the_call_left() {
    ui_test(async {
        let api = set_up();
        let id = "remote:h1:rom:snes:x";
        api.download_remote_rom.always(|id| {
            let entry = InstallQueueEntry {
                waiting_for: Some("Waiting for Living Room PC to come back online".to_string()),
                ..queued(id, "X")
            };
            INSTALL_QUEUE_STORE.set_state(|s| s.entries = Shared::new(vec![entry]));
            Ok(())
        });
        STREAMING_STORE.download_rom(&game(id)).await;
        let said = ["info:Waiting for Living Room PC to come back online"];
        assert_eq!(toasts(), said);
        // Said once: the download's own 'failed' event already toasted it.
        STREAMING_STORE.download_rom(&game(id)).await;
        assert_eq!(toasts(), said);
    });
}

#[test]
fn opens_settings_library_instead_of_downloading_while_no_rom_folder_is_set() {
    ui_test(async {
        let api = set_up();
        let mut settings = default_settings();
        settings.library.roms_root = None;
        SETTINGS_STORE.set_state(|s| s.settings = Some(Shared::new(settings)));
        STREAMING_STORE
            .download_rom(&game("remote:h1:rom:snes:x"))
            .await;
        assert_eq!(api.download_remote_rom.count(), 0);
        assert_eq!(
            toasts(),
            ["error:Choose an Emulation folder in Settings > Library to download ROMs"]
        );
        let state = UI_STORE.get_state();
        let top = state.modals.last().expect("a modal");
        assert!(
            matches!(&top.modal, Modal::Settings { section } if section.as_deref() == Some("library"))
        );
    });
}

#[test]
fn says_on_the_host_when_another_pc_has_just_paired_not_for_the_ones_it_already_knew() {
    fn status(clients: &[(&str, &str)]) -> PlayOutEvent {
        let clients: Vec<Value> = clients
            .iter()
            .map(|(id, name)| {
                json!({ "id": id, "name": name, "pairedAt": "2026-11-07T00:00:00.000Z" })
            })
            .collect();
        let status: StreamingStatus = serde_json::from_value(json!({
            "host": {
                "enabled": true,
                "state": "ready",
                "listening": true,
                "sunshine": { "state": "installed" },
                "portForwarding": { "state": "off" },
                "lanAddresses": [],
                "port": 47900,
                "pairing": null,
                "clients": clients,
                "controllerDriver": false,
                "streaming": null
            },
            "client": { "moonlight": { "state": "installed" }, "hosts": [] }
        }))
        .expect("a status");
        PlayOutEvent::StreamingStatus(status)
    }
    ui_test(async {
        let api = set_up();
        api.emit(status(&[("c1", "Attic PC")]));
        assert!(toasts().is_empty());
        api.emit(status(&[("c1", "Attic PC"), ("c2", "Den")]));
        assert_eq!(toasts(), ["success:Den is now paired"]);
    });
}
