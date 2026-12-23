//! The port of eventToasts.test.ts.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use playout_shared::parked_notices::{ParkedNotice, ParkedNoticeChannel, PARKED_NOTICE_CHANNELS};
use playout_shared::types::PlayOutEventName;
use regex::Regex;
use serde_json::{json, Value};

use super::event_toasts::{notice_toast, parked_notice_toasts, replay_parked_notices};
use super::ui::{EventToast, ToastKind, UI_STORE};
use crate::testing::ui_test;

fn notice(channel: &str, payload: Value) -> ParkedNotice {
    serde_json::from_value(json!({ "channel": channel, "payload": payload })).expect("a notice")
}

fn ended(game_id: &str) -> ParkedNotice {
    notice(
        "session:ended",
        json!({ "gameId": game_id, "startedAt": "", "endedAt": "", "minutes": 5 }),
    )
}

fn install(game_id: &str, state: &str) -> ParkedNotice {
    notice(
        "install:progress",
        json!({
            "gameId": game_id,
            "source": "steam",
            "state": state,
            "startedAt": "",
            "updatedAt": ""
        }),
    )
}

fn upgrade(game_id: &str, state: &str) -> ParkedNotice {
    notice(
        "upgrades:progress",
        json!({
            "gameId": game_id,
            "upgrade": "compress",
            "state": state,
            "progress": null,
            "message": "Compressed"
        }),
    )
}

fn launch_error(game_id: &str) -> ParkedNotice {
    notice(
        "launch:error",
        json!({ "gameId": game_id, "error": { "kind": "failed", "message": "boom" } }),
    )
}

/// A notice of `channel` that makes a toast.
///
/// PORT-NOTE: the original compared the keys of the record NOTICE_TOASTS with the channels. The formatters are the arms
/// of a `match` here, so the test formats a notice of every channel.
fn toasting_notice(channel: ParkedNoticeChannel) -> ParkedNotice {
    let payload = match channel {
        ParkedNoticeChannel::SessionEnded => return ended("g"),
        ParkedNoticeChannel::InstallProgress => return install("g", "done"),
        ParkedNoticeChannel::LaunchError => return launch_error("g"),
        ParkedNoticeChannel::UpgradesProgress => return upgrade("g", "done"),
        ParkedNoticeChannel::OverlayIngameNotice | ParkedNoticeChannel::PeerpartyOfflineNotice => {
            json!({ "gameId": "g", "title": "G", "message": "off" })
        }
        ParkedNoticeChannel::StreamingSession => {
            json!({ "gameId": "g", "hostId": "h", "hostName": "H", "state": "error" })
        }
        ParkedNoticeChannel::StreamingDownload => json!({
            "gameId": "g",
            "hostId": "h",
            "state": "failed",
            "bytesDone": 0,
            "bytesTotal": 0,
            "percent": 0,
            "message": "no"
        }),
        ParkedNoticeChannel::StreamingUpdates => {
            json!({ "title": "G", "hostName": "H", "files": 1, "bytes": 1 })
        }
        ParkedNoticeChannel::StreamingLogins => json!({ "hostName": "H", "services": ["IGDB"] }),
        ParkedNoticeChannel::StreamingIgdbLogin => json!({ "pcName": "PC" }),
        ParkedNoticeChannel::SteamDlcApplied => json!({ "gameId": "g", "title": "G", "ok": true }),
        ParkedNoticeChannel::MetadataCloudNotice => {
            json!({ "kind": "published", "title": "G", "message": "sent" })
        }
        ParkedNoticeChannel::TrimStarted => json!({ "count": 1, "titles": ["G"] }),
        ParkedNoticeChannel::TrimSkipped => json!({ "title": "G", "reason": "no key" }),
        ParkedNoticeChannel::AccountsChanged => json!({
            "source": "steam",
            "supported": true,
            "signedIn": true,
            "importing": false,
            "error": "no"
        }),
        ParkedNoticeChannel::Ps3UpdateProgress => json!({
            "gameId": "g",
            "title": "G",
            "manual": false,
            "phase": "done",
            "version": "01.02",
            "bytes": null,
            "total": null,
            "message": null
        }),
        ParkedNoticeChannel::RecompHeldImages => {
            json!({ "items": [], "note": { "ok": true, "message": "recycled" } })
        }
    };
    notice(channel.as_str(), payload)
}

// describe('parked notice toasts')

#[test]
fn has_a_formatter_for_every_notice_event() {
    ui_test(async {
        for channel in PARKED_NOTICE_CHANNELS {
            let notice = toasting_notice(*channel);
            assert_eq!(notice.channel(), *channel);
            let toast = notice_toast(&notice);
            assert!(
                toast.is_some_and(|toast| !toast.text.is_empty()),
                "{channel} makes no toast"
            );
        }
    });
}

#[test]
fn shows_the_newest_three_oldest_first_and_skips_notices_that_make_no_toast() {
    ui_test(async {
        let toasts = parked_notice_toasts(&[
            ended("a"),
            ended("b"),
            install("c", "done"),
            upgrade("d", "running"),
            notice(
                "overlay:ingame-notice",
                json!({ "gameId": "e", "title": "E", "message": "off" }),
            ),
            launch_error("f"),
        ]);
        assert_eq!(toasts.len(), 3);
        assert_eq!(
            toasts[1],
            EventToast {
                text: "off".to_string(),
                kind: Some(ToastKind::Error),
                duration_ms: Some(10_000),
            }
        );
        // A launch that failed while away is a toast, never the dialog.
        assert_eq!(toasts[2].kind, Some(ToastKind::Error));
        assert!(toasts[2].text.contains("boom"));
    });
}

#[test]
fn an_offline_mode_notice_is_an_info_toast_with_main_s_message() {
    ui_test(async {
        let message = "G started normally, without Offline Mode.";
        assert_eq!(
            parked_notice_toasts(&[notice(
                "peerparty:offline-notice",
                json!({ "gameId": "g", "title": "G", "message": message }),
            )]),
            [EventToast {
                text: message.to_string(),
                kind: Some(ToastKind::Info),
                duration_ms: Some(8000),
            }]
        );
    });
}

/// PORT-NOTE: such a notice was skipped by the formatters; here it is not a [`ParkedNotice`] to begin with.
#[test]
fn a_malformed_or_unknown_notice_is_never_a_notice() {
    for notice in [
        json!({ "channel": "nope", "payload": {} }),
        json!({ "channel": "streaming:logins", "payload": null }),
    ] {
        assert!(serde_json::from_value::<ParkedNotice>(notice).is_err());
    }
}

#[test]
fn replays_as_toasts_only_no_store_but_the_toasts_changes() {
    ui_test(async {
        replay_parked_notices(&[notice(
            "steam-dlc:applied",
            json!({ "gameId": "g", "title": "Game", "ok": true }),
        )]);
        let toasts = &UI_STORE.get_state().toasts;
        assert_eq!(toasts.len(), 1);
        assert_eq!(toasts[0].kind, ToastKind::Success);
    });
}

/// Every main-window listener that toasts must have its event kept while the page is parked
/// (playout_shared::parked_notices), or a reason here why it need not be.
const EXEMPT: &[(&str, &str)] = &[
    (
        "session:started",
        "stale once the window is back: the game is running or over",
    ),
    (
        "streaming:status",
        "the \"paired\" toast follows a PIN shown on this page, so the user is looking at it",
    ),
    (
        "convert:progress",
        "only for conversions started from this page, which holds the page until the run ends",
    ),
    (
        "igdb:login",
        "its state is fetched when the page loads, and the toast shown then",
    ),
];

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("a source folder") {
        let path = entry.expect("an entry").path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if path.is_dir() {
            // The overlay pages are never parked; the mock is not the app.
            if name != "overlay" && name != "mock" && !name.ends_with("_tests") {
                sources(&path, out);
            }
        } else if name.ends_with(".rs") && !name.ends_with("_tests.rs") {
            out.push(path);
        }
    }
}

/// Events whose main-window listener shows a toast (its callback calls a toast function or a note listener).
fn toasting_channels() -> HashSet<&'static str> {
    let listener =
        Regex::new(r"\b(?:on|use_api_event)\(\s*PlayOutEventName::(\w+)").expect("regex");
    let toasts = Regex::new(r"toast\w*\(|\(note\)|announce\(").expect("regex");
    let mut files = Vec::new();
    sources(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    let mut found = HashSet::new();
    for file in files {
        let text = fs::read_to_string(&file).expect("a source file");
        for listens in listener.captures_iter(&text) {
            let start = listens.get(0).expect("the match").start();
            let mut depth = 0;
            let mut end = text.len();
            for (index, c) in text[start..].char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            end = start + index;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if !toasts.is_match(&text[start..end]) {
                continue;
            }
            let variant = &listens[1];
            let event = PlayOutEventName::ALL
                .iter()
                .find(|event| format!("{event:?}") == variant);
            found.insert(event.expect("an event").as_str());
        }
    }
    found
}

// describe('the toasting events and the parked notices')

#[test]
fn finds_the_toasting_listeners_at_all_the_scan_works() {
    assert!(toasting_channels().contains("session:ended"));
}

#[test]
fn every_main_window_event_that_toasts_is_kept_as_a_notice_while_parked_or_exempt() {
    let missing: Vec<&str> = toasting_channels()
        .into_iter()
        .filter(|event| {
            !PARKED_NOTICE_CHANNELS
                .iter()
                .any(|channel| channel.as_str() == *event)
                && !EXEMPT.iter().any(|(exempt, _)| exempt == event)
        })
        .collect();
    assert_eq!(missing, Vec::<&str>::new());
}
