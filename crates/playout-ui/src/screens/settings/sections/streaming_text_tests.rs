//! The port of streamingText.test.ts: Settings > Streaming status lines.

use chrono::{DateTime, Utc};
use playout_shared::types::{
    PairedHost, StreamingHostStatusPortForwarding, StreamingHostStatusPortForwardingState,
    StreamingToolStatus, StreamingToolStatusState,
};

use super::streaming_text::{
    countdown, host_line, locked_line, pin_input, port_forwarding_line, tool_line,
};
use crate::testing::ui_test;

fn date(iso: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(iso)
        .expect("a date")
        .with_timezone(&Utc)
}

/// `Date.parse('2026-11-07T12:00:00.000Z')`.
fn now() -> i64 {
    date("2026-11-07T12:00:00.000Z").timestamp_millis()
}

/// `new Date(ms).toISOString()`.
fn iso(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .expect("a date")
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn tool(state: StreamingToolStatusState) -> StreamingToolStatus {
    StreamingToolStatus {
        state,
        version: None,
        percent: None,
        error: None,
    }
}

fn forwarding(
    state: StreamingHostStatusPortForwardingState,
    external_ip: Option<&str>,
    error: Option<&str>,
) -> StreamingHostStatusPortForwarding {
    StreamingHostStatusPortForwarding {
        state,
        external_ip: external_ip.map(str::to_string),
        error: error.map(str::to_string),
    }
}

#[test]
fn describes_a_helper_program_in_each_state() {
    ui_test(async {
        assert_eq!(tool_line(None, "Sunshine", "x"), "Checking…");
        assert_eq!(
            tool_line(
                Some(&tool(StreamingToolStatusState::Missing)),
                "Sunshine",
                "Downloads later."
            ),
            "Downloads later."
        );
        assert_eq!(
            tool_line(
                Some(&StreamingToolStatus {
                    percent: Some(41.6),
                    ..tool(StreamingToolStatusState::Downloading)
                }),
                "Sunshine",
                ""
            ),
            "Downloading Sunshine… 42%"
        );
        assert_eq!(
            tool_line(
                Some(&tool(StreamingToolStatusState::Downloading)),
                "Moonlight",
                ""
            ),
            "Downloading Moonlight…"
        );
        assert_eq!(
            tool_line(
                Some(&StreamingToolStatus {
                    version: Some("v2026.914.233613".to_string()),
                    ..tool(StreamingToolStatusState::Running)
                }),
                "Sunshine",
                ""
            ),
            "Sunshine 2026.914.233613 is running"
        );
        assert_eq!(
            tool_line(
                Some(&StreamingToolStatus {
                    version: Some("v6.2.0".to_string()),
                    ..tool(StreamingToolStatusState::Installed)
                }),
                "Moonlight",
                ""
            ),
            "Moonlight 6.2.0 is ready"
        );
        assert_eq!(
            tool_line(
                Some(&StreamingToolStatus {
                    error: Some("Port 47989 is in use".to_string()),
                    ..tool(StreamingToolStatusState::Error)
                }),
                "Sunshine",
                ""
            ),
            "Port 47989 is in use"
        );
    });
}

#[test]
fn says_whether_other_networks_can_reach_this_pc() {
    use StreamingHostStatusPortForwardingState::{Checking, Mapped, Unavailable};
    ui_test(async {
        assert_eq!(
            port_forwarding_line(Some(&forwarding(Checking, None, None)), None),
            "Checking…"
        );
        assert_eq!(
            port_forwarding_line(Some(&forwarding(Mapped, Some("203.0.113.42"), None)), None),
            "Reachable over the internet at 203.0.113.42"
        );
        assert_eq!(
            port_forwarding_line(Some(&forwarding(Unavailable, None, None)), None),
            "Not available on this network: only computers on the same network can connect"
        );
        assert_eq!(
            port_forwarding_line(
                Some(&forwarding(
                    Unavailable,
                    None,
                    Some("This network is behind another router")
                )),
                None
            ),
            "This network is behind another router: only computers on the same network can connect"
        );
        // No automatic forwarding, but the internet address is known: which ports to forward by hand.
        assert_eq!(
            port_forwarding_line(
                Some(&forwarding(Unavailable, Some("203.0.113.42"), None)),
                Some(47900)
            ),
            "This router does not forward ports automatically. To connect from another network, forward TCP port \
             47900 to this PC on your router (to stream too: TCP 47984, 47989 and 48010, UDP 47998 to 48000). This \
             PC's internet address is 203.0.113.42."
        );
        assert_eq!(
            port_forwarding_line(
                Some(&forwarding(
                    Mapped,
                    Some("203.0.113.42"),
                    Some("Streaming ports could not be forwarded")
                )),
                None
            ),
            "Reachable over the internet at 203.0.113.42. Streaming ports could not be forwarded"
        );
    });
}

#[test]
fn counts_the_pin_down_and_the_lock_out() {
    ui_test(async {
        let now = now();
        assert_eq!(countdown(&iso(now + 299_400), now), "5:00");
        assert_eq!(countdown(&iso(now + 61_000), now), "1:01");
        assert_eq!(countdown(&iso(now - 5_000), now), "0:00");
        assert_eq!(locked_line(None, now), None);
        assert_eq!(locked_line(Some(&iso(now - 1)), now), None);
        assert_eq!(
            locked_line(Some(&iso(now + 570_000)), now).as_deref(),
            Some("Too many wrong PINs. Pairing is locked for 10 more minutes.")
        );
        assert_eq!(
            locked_line(Some(&iso(now + 10_000)), now).as_deref(),
            Some("Too many wrong PINs. Pairing is locked for 1 more minute.")
        );
    });
}

#[test]
fn describes_a_paired_host_online_and_offline() {
    ui_test(async {
        let host = PairedHost {
            id: "h".to_string(),
            name: "Living Room PC".to_string(),
            paired_at: "2026-10-01T00:00:00.000Z".to_string(),
            online: true,
            lan_address: Some("192.168.1.20".to_string()),
            port: 47900,
            games: Some(12),
            ..Default::default()
        };
        assert_eq!(host_line(&host, None), "12 games · 192.168.1.20");
        assert_eq!(
            host_line(
                &PairedHost {
                    online: false,
                    last_seen: Some("2026-11-06T10:00:00.000Z".to_string()),
                    ..host.clone()
                },
                Some(date("2026-11-07T10:00:00.000Z"))
            ),
            "Offline · last seen yesterday"
        );
        assert_eq!(
            host_line(
                &PairedHost {
                    online: false,
                    error: Some("Certificate changed".to_string()),
                    ..host.clone()
                },
                None
            ),
            "Certificate changed"
        );
        // Online with a problem left (the background Moonlight pairing failed): still shown.
        assert_eq!(
            host_line(
                &PairedHost {
                    error: Some(
                        "Streaming not paired yet: it is retried when you stream".to_string()
                    ),
                    ..host
                },
                None
            ),
            "12 games · 192.168.1.20 · Streaming not paired yet: it is retried when you stream"
        );
    });
}

#[test]
fn keeps_4_digits_of_a_typed_pin() {
    assert_eq!(pin_input("12a3-45"), "1234");
    assert_eq!(pin_input(""), "");
}
