//! The port of metadataCloudText.test.ts.

use chrono::{DateTime, Local, Utc};
use playout_shared::metadata_cloud::{
    locale_clock_time, queue_limit_text, relay_limit, MetadataCloudStatus,
    MetadataCloudStatusToken, MetadataQueueLimit, MetadataTokenState,
};

use super::metadata_cloud_text::{cloud_sync_text, edits_go_text};
use crate::i18n::LANGUAGE_STORE;
use crate::lib::format::format_medium_text_date;
use crate::testing::ui_test;

fn base() -> MetadataCloudStatus {
    MetadataCloudStatus {
        syncing: false,
        last_sync_at: None,
        generated_at: None,
        last_error: None,
        cloud_games: 0,
        library_games: 0,
        relay_url: String::new(),
        shared_relay_url: "https://relay.test".to_string(),
        suggest_edits: true,
        queued: 0,
        queue_limit: None,
        queue_next_at: None,
        token: MetadataCloudStatusToken {
            state: MetadataTokenState::None,
            login: None,
            checked_at: None,
            error: None,
        },
        owner: false,
    }
}

const NEXT_AT: &str = "2026-11-17T01:12:00.000Z";

/// `new Date(nextAt).toLocaleTimeString(undefined, { hour: 'numeric', minute: '2-digit' })`.
fn time() -> String {
    let at = DateTime::parse_from_rfc3339(NEXT_AT)
        .expect("a date")
        .with_timezone(&Local);
    locale_clock_time(&at, None)
}

/// `queueLimitText(queued, limit, nextAt, t)`.
fn limit_text(queued: i64, limit: MetadataQueueLimit, next_at: Option<&str>) -> String {
    let t = LANGUAGE_STORE.get_state().t.clone();
    queue_limit_text(queued, limit, next_at, &t)
}

// --- queue_limit_text -----------------------------------------------------------------------------------------------

#[test]
fn says_plainly_that_the_relay_takes_30_per_hour_from_one_pc_and_when_the_rest_go() {
    ui_test(async {
        let time = time();
        assert_eq!(
            limit_text(19, MetadataQueueLimit::Client, Some(NEXT_AT)),
            format!("19 edits waiting to be suggested. The suggestion service accepts 30 per hour from one PC; PlayOut sends the rest automatically (next at {time}).")
        );
        assert_eq!(
            limit_text(1, MetadataQueueLimit::Client, None),
            "1 edit waiting to be suggested. The suggestion service accepts 30 per hour from one PC; PlayOut sends the rest automatically."
        );
        assert_eq!(
            limit_text(3, MetadataQueueLimit::Service, Some(NEXT_AT)),
            format!("3 edits waiting to be suggested. The suggestion service is busy right now; PlayOut sends them automatically (next at {time}).")
        );
        assert_eq!(
            limit_text(3, MetadataQueueLimit::Network, Some(NEXT_AT)),
            format!("3 edits waiting to be suggested. The suggestion service has had many suggestions from your internet connection this hour; PlayOut sends the rest automatically (next at {time}).")
        );
        assert_eq!(
            limit_text(3, MetadataQueueLimit::Backlog, Some(NEXT_AT)),
            format!("3 edits waiting to be suggested. The maintainer has many suggestions to review first; PlayOut tries again automatically (next at {time}).")
        );
    });
}

// --- relay_limit ----------------------------------------------------------------------------------------------------

#[test]
fn reads_which_limit_each_of_the_relays_429_errors_names() {
    for (error, limit) in [
        (
            "too many suggestions (client); try again later",
            MetadataQueueLimit::Client,
        ),
        (
            "too many suggestions (ip); try again later",
            MetadataQueueLimit::Network,
        ),
        (
            "too many suggestions (ip48); try again later",
            MetadataQueueLimit::Network,
        ),
        (
            "too many suggestions (global); try again later",
            MetadataQueueLimit::Service,
        ),
        (
            "too many suggestions wait for review; try again later",
            MetadataQueueLimit::Backlog,
        ),
        ("", MetadataQueueLimit::Service),
    ] {
        assert_eq!(relay_limit(error), limit, "{error:?}");
    }
}

// --- edits_go_text --------------------------------------------------------------------------------------------------

#[test]
fn explains_the_limit_while_edits_wait_for_it() {
    ui_test(async {
        let limited = MetadataCloudStatus {
            queued: 19,
            queue_limit: Some(MetadataQueueLimit::Client),
            queue_next_at: Some(NEXT_AT.to_string()),
            ..base()
        };
        assert_eq!(
            edits_go_text(&limited),
            format!(
                "Your edits are suggested to the maintainer when you save them. {}",
                limit_text(19, MetadataQueueLimit::Client, Some(NEXT_AT))
            )
        );
    });
}

#[test]
fn keeps_the_plain_lines_otherwise() {
    ui_test(async {
        assert_eq!(
            edits_go_text(&base()),
            "Your edits are suggested to the maintainer when you save them."
        );
        assert_eq!(
            edits_go_text(&MetadataCloudStatus {
                queued: 2,
                ..base()
            }),
            "Your edits are suggested to the maintainer when you save them. 2 edits waiting to be suggested."
        );
    });
}

// --- cloud_sync_text (not in the original's test) -------------------------------------------------------------------

#[test]
fn says_when_the_cloud_was_last_checked() {
    ui_test(async {
        let date = |iso: &str| -> DateTime<Utc> {
            DateTime::parse_from_rfc3339(iso)
                .expect("a date")
                .with_timezone(&Utc)
        };
        let now = date("2026-11-17T12:00:00.000Z");
        let text = |last_sync_at: &str| {
            cloud_sync_text(
                &MetadataCloudStatus {
                    last_sync_at: Some(last_sync_at.to_string()),
                    ..base()
                },
                Some(now),
            )
        };
        assert_eq!(
            cloud_sync_text(&base(), Some(now)),
            "Not checked yet · No corrections yet"
        );
        assert_eq!(text("not a date"), "Checked · No corrections yet");
        assert_eq!(
            text("2026-11-17T11:59:45.000Z"),
            "Checked just now · No corrections yet"
        );
        assert_eq!(
            text("2026-11-17T11:55:00.000Z"),
            "Checked 5 min ago · No corrections yet"
        );
        assert_eq!(
            text("2026-11-17T09:00:00.000Z"),
            "Checked 3 h ago · No corrections yet"
        );
        let long_ago = "2026-11-02T12:00:00.000Z";
        let day = format_medium_text_date(date(long_ago), None);
        assert_eq!(
            text(long_ago),
            format!("Checked on {day} · No corrections yet")
        );
    });
}
