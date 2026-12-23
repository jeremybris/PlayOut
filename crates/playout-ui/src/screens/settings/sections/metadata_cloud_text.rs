//! Settings › Metadata › Cloud metadata's status lines. Whole sentences in settingsCloud.status.*, looked up when asked
//! so they follow the language; ' · ' only joins separate facts. The port of sections/metadataCloudText.ts.

use chrono::{DateTime, Utc};
use playout_shared::metadata_cloud::{queue_limit_text, MetadataCloudStatus, MetadataTokenState};
use playout_shared::translate_vars;

use crate::i18n::{t, tv, LANGUAGE_STORE};
use crate::lib::format::format_medium_text_date;
use crate::lib::format::intl::{date_parse, js_round};
use crate::rt;

/// When the cloud was last checked, as a whole sentence ("Checked 5 min ago", "Checked on Nov 2, 2026"). `now`: epoch
/// ms.
fn checked_text(iso: &str, now: i64) -> String {
    let Some(date) = date_parse(iso) else {
        return t("settingsCloud.status.checked");
    };
    let minutes = js_round((now - date.timestamp_millis()) as f64 / 60_000.0);
    if minutes < 1.0 {
        return t("settingsCloud.status.checkedJustNow");
    }
    if minutes < 60.0 {
        return tv(
            "settingsCloud.status.checkedMinutes",
            translate_vars! { "count" => minutes },
        );
    }
    let hours = js_round(minutes / 60.0);
    if hours < 24.0 {
        return tv(
            "settingsCloud.status.checkedHours",
            translate_vars! { "count" => hours },
        );
    }
    tv(
        "settingsCloud.status.checkedOn",
        translate_vars! { "date" => format_medium_text_date(date, None) },
    )
}

/// The status line under "PlayOut cloud": how many games it corrects and when it was last checked. `now`: the clock's
/// when left out.
pub fn cloud_sync_text(status: &MetadataCloudStatus, now: Option<DateTime<Utc>>) -> String {
    let now = now.map_or_else(rt::date_now, |now| now.timestamp_millis());
    let last_sync_at = status.last_sync_at.as_deref().filter(|at| !at.is_empty());
    let checked = if status.syncing {
        t("settingsCloud.status.checking")
    } else if let Some(at) = last_sync_at {
        checked_text(at, now)
    } else {
        t("settingsCloud.status.notChecked")
    };
    let corrected = if status.cloud_games != 0 {
        tv(
            "settingsCloud.status.corrected",
            translate_vars! { "count" => status.cloud_games, "library" => status.library_games },
        )
    } else {
        t("settingsCloud.status.noCorrections")
    };
    format!("{checked} · {corrected}")
}

/// What happens to this PC's edits (Settings › Metadata, under Suggest my edits).
pub fn edits_go_text(status: &MetadataCloudStatus) -> String {
    if status.owner {
        return t("settingsCloud.status.edits.published");
    }
    if status.token.state == MetadataTokenState::Unchecked {
        return t("settingsCloud.status.edits.awaitingToken");
    }
    if !status.suggest_edits {
        return t("settingsCloud.status.edits.local");
    }
    let relay = !status.relay_url.is_empty() || !status.shared_relay_url.is_empty();
    let queued = status.queued != 0;
    // Two sentences side by side, each whole: what happens to edits, then why some still wait.
    if let Some(limit) = status.queue_limit.filter(|_| queued) {
        let translate = LANGUAGE_STORE.get_state().t.clone();
        return tv(
            "settingsCloud.status.edits.twoSentences",
            translate_vars! {
                "first" => t("settingsCloud.status.edits.suggested"),
                "second" => queue_limit_text(
                    status.queued,
                    limit,
                    status.queue_next_at.as_deref(),
                    &translate,
                ),
            },
        );
    }
    match (relay, queued) {
        (true, true) => tv(
            "settingsCloud.status.edits.suggestedQueued",
            translate_vars! { "count" => status.queued },
        ),
        (true, false) => t("settingsCloud.status.edits.suggested"),
        (false, true) => tv(
            "settingsCloud.status.edits.noRelayQueued",
            translate_vars! { "count" => status.queued },
        ),
        (false, false) => t("settingsCloud.status.edits.noRelay"),
    }
}
