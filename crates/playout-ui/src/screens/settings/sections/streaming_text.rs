//! Settings > Streaming's status lines, kept apart from the component so they can be tested. Each line is one whole
//! sentence in settingsStreaming.status.* (word order differs between languages); ' · ' only joins separate facts.
//! The port of sections/streamingText.ts.

use chrono::{DateTime, Utc};
use playout_shared::translate_vars;
use playout_shared::types::{
    EmulationSyncStatus, EmulationSyncStatusState, PairedHost, StreamingHostStatusPortForwarding,
    StreamingHostStatusPortForwardingState, StreamingToolStatus, StreamingToolStatusState,
};

use crate::i18n::{t, tv};
use crate::lib::format::intl::{date_parse, js_round};
use crate::lib::format::{days_since, format_date, DateStyle};
use crate::rt;

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;

/// A text that is there and not empty (JavaScript's truthiness).
fn said(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|text| !text.is_empty())
}

/// `parts.filter(Boolean).join(' · ')`.
fn joined(parts: &[String]) -> String {
    let said: Vec<&str> = parts
        .iter()
        .map(String::as_str)
        .filter(|part| !part.is_empty())
        .collect();
    said.join(" · ")
}

/// A helper program's line: Sunshine on the host, Moonlight on the client.
pub fn tool_line(tool: Option<&StreamingToolStatus>, name: &str, when_missing: &str) -> String {
    let Some(tool) = tool else {
        return t("settingsStreaming.status.checking");
    };
    // The program's name with its version ("Sunshine 2026.914"): neither is translated.
    let named = match said(&tool.version) {
        Some(version) => format!("{name} {}", version.strip_prefix('v').unwrap_or(version)),
        None => name.to_string(),
    };
    match tool.state {
        StreamingToolStatusState::Missing => when_missing.to_string(),
        StreamingToolStatusState::Downloading => match tool.percent {
            Some(percent) => tv(
                "settingsStreaming.status.tool.downloadingPercent",
                translate_vars! { "name" => name, "percent" => js_round(percent) as i64 },
            ),
            None => tv(
                "settingsStreaming.status.tool.downloading",
                translate_vars! { "name" => name },
            ),
        },
        StreamingToolStatusState::Installed => tv(
            "settingsStreaming.status.tool.ready",
            translate_vars! { "name" => named },
        ),
        StreamingToolStatusState::Running => tv(
            "settingsStreaming.status.tool.running",
            translate_vars! { "name" => named },
        ),
        StreamingToolStatusState::Error => match said(&tool.error) {
            Some(error) => error.to_string(),
            None => tv(
                "settingsStreaming.status.tool.failed",
                translate_vars! { "name" => name },
            ),
        },
    }
}

/// The port forwarding line; the design's wording, so users know whether other networks can reach this PC.
pub fn port_forwarding_line(
    pf: Option<&StreamingHostStatusPortForwarding>,
    port: Option<i64>,
) -> String {
    let Some(pf) = pf else {
        return t("settingsStreaming.status.checking");
    };
    let (ip, error) = (said(&pf.external_ip), said(&pf.error));
    match pf.state {
        StreamingHostStatusPortForwardingState::Checking => t("settingsStreaming.status.checking"),
        StreamingHostStatusPortForwardingState::Off => t("settingsStreaming.status.forwarding.off"),
        // `error` here: the stream ports could not be forwarded (a sentence of its own, translated in the core).
        StreamingHostStatusPortForwardingState::Mapped => match (ip, error) {
            (Some(ip), Some(error)) => tv(
                "settingsStreaming.status.forwarding.mappedAtWithError",
                translate_vars! { "ip" => ip, "error" => error },
            ),
            (Some(ip), None) => tv(
                "settingsStreaming.status.forwarding.mappedAt",
                translate_vars! { "ip" => ip },
            ),
            (None, Some(error)) => tv(
                "settingsStreaming.status.forwarding.mappedWithError",
                translate_vars! { "error" => error },
            ),
            (None, None) => t("settingsStreaming.status.forwarding.mapped"),
        },
        StreamingHostStatusPortForwardingState::Unavailable => {
            // The internet address is known (looked up), so forwarding the ports by hand lets other networks in.
            if let (Some(ip), Some(port)) = (ip, port.filter(|port| *port != 0)) {
                let reason = pf
                    .error
                    .clone()
                    .unwrap_or_else(|| t("settingsStreaming.status.forwarding.noAutomatic"));
                return tv(
                    "settingsStreaming.status.forwarding.byHand",
                    translate_vars! { "reason" => reason, "port" => port, "ip" => ip },
                );
            }
            match error {
                Some(error) => tv(
                    "settingsStreaming.status.forwarding.unavailableWhy",
                    translate_vars! { "error" => error },
                ),
                None => t("settingsStreaming.status.forwarding.unavailable"),
            }
        }
    }
}

/// `Math.ceil(ms / unit)` of a time that is not negative.
fn ceil_div(ms: i64, unit: i64) -> i64 {
    ms / unit + i64::from(ms % unit != 0)
}

/// 'm:ss' left until `expires_at` (never below 0:00).
///
/// PORT-NOTE: a time that cannot be read counts as over; the original showed "NaN:NaN".
pub fn countdown(expires_at: &str, now_ms: i64) -> String {
    let left_ms = date_parse(expires_at).map_or(0, |until| {
        until.timestamp_millis().saturating_sub(now_ms).max(0)
    });
    let left = ceil_div(left_ms, 1000);
    format!("{}:{:02}", left / 60, left % 60)
}

/// "Too many wrong PINs" until the lock ends; None once it is over.
pub fn locked_line(locked_until: Option<&str>, now_ms: i64) -> Option<String> {
    let until = date_parse(locked_until.filter(|until| !until.is_empty())?)?.timestamp_millis();
    if until <= now_ms {
        return None;
    }
    let minutes = ceil_div(until.saturating_sub(now_ms), MINUTE_MS).max(1);
    Some(tv(
        "settingsStreaming.status.locked",
        translate_vars! { "count" => minutes },
    ))
}

/// When something last happened, as a phrase that follows "last seen" or "synced": "just now", "5 min ago",
/// "2 h ago" (the times only when `with_time`), "today", "yesterday", "3 days ago", "on Nov 2". These are their own
/// lower-case keys: lowering the case of a translated word is wrong in languages that capitalise nouns.
fn when_text(iso: &str, now: DateTime<Utc>, with_time: bool) -> String {
    let Some(at) = date_parse(iso) else {
        return String::new();
    };
    if with_time {
        let ms = now.timestamp_millis().saturating_sub(at.timestamp_millis());
        if ms < MINUTE_MS {
            return t("settingsStreaming.status.when.justNow");
        }
        // Never negative from here on, so the integer divisions round down as Math.floor did.
        if ms < HOUR_MS {
            return tv(
                "settingsStreaming.status.when.minutes",
                translate_vars! { "count" => ms / MINUTE_MS },
            );
        }
        if ms < 12 * HOUR_MS {
            return tv(
                "settingsStreaming.status.when.hours",
                translate_vars! { "count" => ms / HOUR_MS },
            );
        }
    }
    match days_since(Some(iso), Some(now)) {
        None => String::new(),
        Some(days) if days <= 0 => t("settingsStreaming.status.when.today"),
        Some(1) => t("settingsStreaming.status.when.yesterday"),
        Some(days) if days < 7 => tv(
            "settingsStreaming.status.when.days",
            translate_vars! { "count" => days },
        ),
        Some(_) => tv(
            "settingsStreaming.status.when.onDate",
            translate_vars! { "date" => format_date(Some(iso), Some(DateStyle::Short), None) },
        ),
    }
}

/// `now = new Date()`.
fn or_now(now: Option<DateTime<Utc>>) -> DateTime<Utc> {
    now.or_else(|| DateTime::from_timestamp_millis(rt::date_now()))
        .unwrap_or_default()
}

/// "12 games · 192.168.1.20" for a paired host, or why it cannot be reached. `now`: the clock's when left out.
pub fn host_line(host: &PairedHost, now: Option<DateTime<Utc>>) -> String {
    if !host.online {
        let when = said(&host.last_seen).map_or_else(String::new, |last_seen| {
            when_text(last_seen, or_now(now), false)
        });
        let seen = if when.is_empty() {
            String::new()
        } else {
            tv(
                "settingsStreaming.status.host.lastSeen",
                translate_vars! { "when" => when },
            )
        };
        let why = said(&host.error).map_or_else(
            || t("settingsStreaming.status.host.offline"),
            str::to_string,
        );
        return joined(&[why, seen]);
    }
    let address = host
        .lan_address
        .as_ref()
        .or(host.address.as_ref())
        .or(host.wan_address.as_ref());
    // Online, `error` is what is still wrong with streaming from it (Moonlight not paired yet).
    joined(&[
        host.games.map_or_else(String::new, |games| {
            tv(
                "settingsStreaming.status.host.games",
                translate_vars! { "count" => games },
            )
        }),
        address.cloned().unwrap_or_default(),
        host.error.clone().unwrap_or_default(),
    ])
}

/// The Emulation folder sync with a host, in one line, or None before its first pass. `now`: the clock's when left
/// out.
pub fn emulation_sync_line(
    sync: Option<&EmulationSyncStatus>,
    now: Option<DateTime<Utc>>,
) -> Option<String> {
    let sync = sync?;
    Some(match sync.state {
        EmulationSyncStatusState::Syncing => match sync.total.filter(|total| *total != 0) {
            Some(total) => tv(
                "settingsStreaming.status.emulationSync.syncing",
                translate_vars! { "done" => sync.done.unwrap_or(0), "count" => total },
            ),
            None => t("settingsStreaming.status.emulationSync.comparing"),
        },
        EmulationSyncStatusState::Waiting => match said(&sync.message) {
            Some(reason) => tv(
                "settingsStreaming.status.emulationSync.waitingWhy",
                translate_vars! { "reason" => reason },
            ),
            None => t("settingsStreaming.status.emulationSync.waiting"),
        },
        EmulationSyncStatusState::Error => {
            let error = sync
                .message
                .clone()
                .unwrap_or_else(|| t("settingsStreaming.status.emulationSync.unknownError"));
            tv(
                "settingsStreaming.status.emulationSync.error",
                translate_vars! { "error" => error },
            )
        }
        EmulationSyncStatusState::Synced => {
            let when = said(&sync.last_sync).map_or_else(String::new, |last_sync| {
                when_text(last_sync, or_now(now), true)
            });
            let mut parts = vec![if when.is_empty() {
                t("settingsStreaming.status.emulationSync.synced")
            } else {
                tv(
                    "settingsStreaming.status.emulationSync.syncedWhen",
                    translate_vars! { "when" => when },
                )
            }];
            if let Some(last) = &sync.last {
                if last.conflicts != 0 {
                    parts.push(tv(
                        "settingsStreaming.status.emulationSync.conflicts",
                        translate_vars! { "count" => last.conflicts },
                    ));
                }
                if last.failed != 0 {
                    parts.push(tv(
                        "settingsStreaming.status.emulationSync.failed",
                        translate_vars! { "count" => last.failed },
                    ));
                }
            }
            parts.join(" · ")
        }
    })
}

/// Windows asks once whether PlayOut and Sunshine may accept connections; without Allow nothing gets through.
pub fn firewall_hint() -> String {
    t("settingsStreaming.status.firewallHint")
}

/// Only digits, at most 4: what the PIN field keeps of what was typed.
pub fn pin_input(value: &str) -> String {
    value.chars().filter(char::is_ascii_digit).take(4).collect()
}
