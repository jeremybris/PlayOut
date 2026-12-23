use serde_json::{json, Value};

use crate::parked_notices::{parked_notices_of, ParkedNotice, PARKED_NOTICE_CHANNELS};
use crate::types::{AccountStatus, PlayOutEvent};

/// The event `name` with `payload` (the TS tests cast partial objects; here the payloads are whole).
fn event(name: &str, payload: Value) -> PlayOutEvent {
    PlayOutEvent::from_payload_json(name.parse().expect("an event name"), payload)
        .expect("a payload of the event")
}

mod parked_notices_of_ {
    use super::*;

    #[test]
    fn keeps_only_the_events_the_main_window_would_toast() {
        let install = |state: &str| {
            event(
                "install:progress",
                json!({ "gameId": "g", "source": "steam", "state": state, "startedAt": "", "updatedAt": "" }),
            )
        };
        assert_eq!(parked_notices_of(&install("downloading"), None), vec![]);
        assert_eq!(parked_notices_of(&install("done"), None).len(), 1);
        assert_eq!(parked_notices_of(&install("failed"), None).len(), 1);
        let stream = |state: &str| {
            event(
                "streaming:session",
                json!({ "gameId": "g", "hostId": "h", "hostName": "Host", "state": state }),
            )
        };
        assert_eq!(parked_notices_of(&stream("streaming"), None), vec![]);
        assert_eq!(parked_notices_of(&stream("error"), None).len(), 1);
        assert_eq!(
            parked_notices_of(
                &event(
                    "ps3-update:progress",
                    json!({
                        "gameId": "g",
                        "title": "G",
                        "phase": "done",
                        "version": "1.02",
                        "manual": true,
                        "bytes": null,
                        "total": null,
                        "message": null
                    }),
                ),
                None
            ),
            vec![]
        );
        assert_eq!(
            parked_notices_of(&event("recomp:held-images", json!({ "items": [] })), None),
            vec![]
        );
        assert_eq!(
            parked_notices_of(
                &event(
                    "recomp:held-images",
                    json!({ "items": [], "note": { "ok": true, "message": "m" } })
                ),
                None
            )
            .len(),
            1
        );
        let ended = json!({ "gameId": "g", "startedAt": "", "endedAt": "", "minutes": 3 });
        let notices = parked_notices_of(&event("session:ended", ended.clone()), None);
        assert_eq!(notices.len(), 1);
        assert_eq!(
            serde_json::to_value(&notices[0]).unwrap(),
            json!({ "channel": "session:ended", "payload": ended })
        );
    }

    #[test]
    fn makes_one_notice_per_account_whose_import_just_ended_with_an_error() {
        let a = |source: &str, importing: bool, error: Option<&str>| -> Value {
            let mut account = json!({
                "source": source,
                "supported": true,
                "signedIn": true,
                "importing": importing
            });
            if let Some(error) = error {
                account["error"] = json!(error);
            }
            account
        };
        let before = event(
            "accounts:changed",
            json!([
                a("epic", true, None),
                a("gog", true, None),
                a("steam", false, Some("old"))
            ]),
        );
        let now = event(
            "accounts:changed",
            json!([
                a("epic", false, Some("down")),
                a("gog", false, None),
                a("steam", false, Some("old"))
            ]),
        );
        let epic: AccountStatus = serde_json::from_value(a("epic", false, Some("down"))).unwrap();
        assert_eq!(
            parked_notices_of(&now, Some(&before)),
            vec![ParkedNotice::AccountsChanged(epic)]
        );
        assert_eq!(parked_notices_of(&now, None), vec![]);
    }

    #[test]
    fn never_lists_session_started_stale_by_the_time_the_window_is_back() {
        assert!(!PARKED_NOTICE_CHANNELS
            .iter()
            .any(|c| c.as_str() == "session:started"));
    }
}
