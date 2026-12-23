// Port of src/main/system/network.test.ts.

use playout_shared::types::SystemStatusNetworkKind;
use serde_json::{json, Value};

use super::network::{parse_network, parse_wlan_interfaces, NetworkStatus, WlanInterface, OFFLINE};

const NETSH: &str = "
There is 1 interface on the system:

    Name                   : Wi-Fi
    Description            : Intel(R) Wi-Fi 6E AX211 160MHz
    GUID                   : 1b2c3d4e-0000-0000-0000-000000000000
    Physical address       : 00:11:22:33:44:55
    Interface type         : Primary
    State                  : connected
    SSID                   : HomeNetwork5
    AP BSSID               : 02:00:00:00:00:01
    Band                   : 5 GHz
    Channel                : 44
    Network type           : Infrastructure
    Radio type             : 802.11ax
    Authentication         : WPA2-Personal
    Cipher                 : CCMP
    Connection mode        : Auto Connect
    Receive rate (Mbps)    : 721
    Transmit rate (Mbps)   : 721
    Signal                 : 75%
    Profile                : HomeNetwork5

    Hosted network status  : Not available
";

/// German Windows: the labels are translated but SSID and Signal are not.
const NETSH_DE: &str = "
Es ist 1 Schnittstelle auf dem System vorhanden:

    Name                   : WLAN
    Beschreibung           : Intel(R) Wi-Fi 6E AX211 160MHz
    GUID                   : 1b2c3d4e-0000-0000-0000-000000000000
    Physische Adresse      : 00:11:22:33:44:55
    Status                 : Verbunden
    SSID                   : MeinNetz
    AP BSSID               : 02:00:00:00:00:01
    Signal                 : 86%
    Profil                 : MeinNetz
";

/// Japanese Windows: even Name and State carry non-Latin labels.
const NETSH_JA: &str = "
システムに 1 インターフェイスがあります:

    名前                   : Wi-Fi
    説明                   : Intel(R) Wi-Fi 6E AX211 160MHz
    状態                   : 接続されました
    SSID                   : 自宅ネット
    AP BSSID               : 02:00:00:00:00:01
    Signal                 : 64%
";

fn wlan(name: &str, state: &str, ssid: Option<&str>, signal: Option<f64>) -> WlanInterface {
    WlanInterface {
        name: name.to_string(),
        state: state.to_string(),
        ssid: ssid.map(str::to_string),
        signal,
    }
}

fn wifi(ssid: Option<&str>, signal: Option<f64>) -> NetworkStatus {
    NetworkStatus {
        connected: true,
        kind: SystemStatusNetworkKind::Wifi,
        ssid: ssid.map(str::to_string),
        signal,
    }
}

fn ethernet() -> NetworkStatus {
    NetworkStatus {
        connected: true,
        kind: SystemStatusNetworkKind::Ethernet,
        ssid: None,
        signal: None,
    }
}

// describe('netsh parsing')

#[test]
fn reads_name_state_ssid_and_signal_without_confusing_ap_bssid_for_ssid() {
    assert_eq!(
        parse_wlan_interfaces(NETSH),
        vec![wlan("Wi-Fi", "connected", Some("HomeNetwork5"), Some(75.0))]
    );
}

#[test]
fn keeps_the_untranslated_ssid_and_signal_lines_of_a_localized_dump() {
    assert_eq!(
        parse_wlan_interfaces(NETSH_DE),
        vec![wlan("WLAN", "", Some("MeinNetz"), Some(86.0))]
    );
    // No recognised Name line: the values open an implicit block instead of being dropped.
    assert_eq!(
        parse_wlan_interfaces(NETSH_JA),
        vec![wlan("", "", Some("自宅ネット"), Some(64.0))]
    );
}

#[test]
fn handles_a_disconnected_radio_and_no_interfaces() {
    let text = "    Name : Wi-Fi\r\n    State : disconnected\r\n    Radio status : Hardware On\r\n";
    assert_eq!(
        parse_wlan_interfaces(text),
        vec![wlan("Wi-Fi", "disconnected", None, None)]
    );
    assert_eq!(
        parse_wlan_interfaces("There is no wireless interface on the system."),
        vec![]
    );
    assert_eq!(parse_wlan_interfaces(""), vec![]);
}

// describe('network status')

#[test]
fn reports_wifi_with_ssid_and_signal_when_the_connected_profile_is_a_wireless_interface() {
    let status = parse_network(&json!({
        "profiles": {
            "Name": "HomeNetwork5 4",
            "InterfaceAlias": "Wi-Fi",
            "IPv4Connectivity": 4,
            "IPv6Connectivity": 4
        },
        "wlan": NETSH
    }));
    assert_eq!(status, wifi(Some("HomeNetwork5"), Some(75.0)));
}

#[test]
fn reports_ethernet_for_a_connected_profile_that_is_not_a_wireless_interface() {
    let status = parse_network(&json!({
        "profiles": [
            { "Name": "Network 2", "InterfaceAlias": "Ethernet", "IPv4Connectivity": 4, "IPv6Connectivity": 1 }
        ],
        "wlan": "There is no wireless interface on the system."
    }));
    assert_eq!(status, ethernet());
}

#[test]
fn prefers_the_wifi_profile_when_both_are_connected() {
    let status = parse_network(&json!({
        "profiles": [
            { "Name": "Network 2", "InterfaceAlias": "Ethernet", "IPv4Connectivity": 4, "IPv6Connectivity": 1 },
            { "Name": "HomeNetwork5", "InterfaceAlias": "Wi-Fi", "IPv4Connectivity": 3, "IPv6Connectivity": 0 }
        ],
        "wlan": NETSH
    }));
    assert_eq!(status.kind, SystemStatusNetworkKind::Wifi);
    assert_eq!(status.ssid.as_deref(), Some("HomeNetwork5"));
}

#[test]
fn is_offline_when_no_profile_reaches_a_network() {
    assert_eq!(
        parse_network(&json!({ "profiles": [], "wlan": "" })),
        OFFLINE
    );
    assert_eq!(
        parse_network(&json!({
            "profiles": [{ "InterfaceAlias": "Ethernet", "IPv4Connectivity": 1, "IPv6Connectivity": 0 }],
            "wlan": ""
        })),
        OFFLINE
    );
    assert_eq!(parse_network(&Value::Null), OFFLINE);
    assert_eq!(parse_network(&json!("garbage")), OFFLINE);
}

#[test]
fn falls_back_to_the_netsh_state_when_profiles_are_unavailable_but_a_radio_says_connected() {
    assert_eq!(
        parse_network(&json!({ "profiles": null, "wlan": NETSH })),
        wifi(Some("HomeNetwork5"), Some(75.0))
    );
}

// describe('network status on a non-English Windows')

/// The German machine's connected profile, on `alias` / `index`.
fn profile_de(alias: &str, index: i64) -> Value {
    json!({
        "Name": "MeinNetz",
        "InterfaceAlias": alias,
        "InterfaceIndex": index,
        "IPv4Connectivity": 4,
        "IPv6Connectivity": 4
    })
}

#[test]
fn is_wifi_when_the_adapter_medium_is_native_802_11_with_ssid_and_signal_from_the_german_netsh_dump(
) {
    let status = parse_network(&json!({
        "profiles": profile_de("WLAN", 17),
        "adapters": [
            { "InterfaceIndex": 17, "Name": "WLAN", "PhysicalMediaType": "Native 802.11" },
            { "InterfaceIndex": 5, "Name": "Ethernet", "PhysicalMediaType": "802.3" }
        ],
        "wlan": NETSH_DE
    }));
    assert_eq!(status, wifi(Some("MeinNetz"), Some(86.0)));
}

#[test]
fn is_wifi_from_the_numeric_cim_medium_9_even_when_netsh_is_unusable() {
    let status = parse_network(&json!({
        "profiles": profile_de("Wi-Fi", 17),
        "adapters": { "InterfaceIndex": 17, "Name": "Wi-Fi", "PhysicalMediaType": 9 },
        "wlan": NETSH_JA
    }));
    // The Japanese block has no recognisable name but is the only one with an SSID, so it still enriches.
    assert_eq!(status, wifi(Some("自宅ネット"), Some(64.0)));
    assert_eq!(
        parse_network(&json!({
            "profiles": profile_de("WLAN", 17),
            "adapters": [{ "InterfaceIndex": 17, "PhysicalMediaType": 9 }],
            "wlan": ""
        })),
        wifi(None, None)
    );
}

#[test]
fn takes_the_kind_ssid_and_bars_from_winrt_when_it_answered() {
    let status = parse_network(&json!({
        "profiles": profile_de("WLAN", 17),
        "adapters": [],
        "winrt": { "isWlan": true, "level": 3, "adapterId": "c5cb1d6d", "bars": 4, "ssid": "MeinNetz" },
        "wlan": ""
    }));
    assert_eq!(status, wifi(Some("MeinNetz"), Some(80.0)));
    // netsh's exact percentage beats the five bars when both are there.
    assert_eq!(
        parse_network(&json!({
            "profiles": profile_de("WLAN", 17),
            "winrt": [{ "isWlan": true, "level": 3, "bars": 4, "ssid": "MeinNetz" }],
            "wlan": NETSH_DE
        })),
        wifi(Some("MeinNetz"), Some(86.0))
    );
    // A disconnected WLAN profile (level 0) is not evidence of anything.
    assert_eq!(
        parse_network(&json!({
            "profiles": [],
            "winrt": [{ "isWlan": true, "level": 0, "bars": 0, "ssid": "" }],
            "wlan": ""
        })),
        OFFLINE
    );
}

#[test]
fn is_ethernet_for_a_connected_profile_on_a_wired_adapter_whatever_netsh_says() {
    assert_eq!(
        parse_network(&json!({
            "profiles": profile_de("Ethernet", 5),
            "adapters": [
                { "InterfaceIndex": 5, "Name": "Ethernet", "PhysicalMediaType": "802.3" },
                { "InterfaceIndex": 17, "Name": "WLAN", "PhysicalMediaType": "Native 802.11" }
            ],
            "winrt": [{ "isWlan": false, "level": 3, "bars": null, "ssid": "" }],
            "wlan": ""
        })),
        ethernet()
    );
    assert_eq!(
        parse_network(&json!({
            "profiles": profile_de("Ethernet", 5),
            "adapters": { "InterfaceIndex": 5, "Name": "Ethernet", "PhysicalMediaType": 14 },
            "wlan": ""
        })),
        ethernet()
    );
}

// describe.skipIf(!onWindows)('network probe on this machine')

#[cfg(windows)]
#[tokio::test]
async fn returns_a_well_formed_status() {
    use super::network::read_network;
    use super::ps_worker::{create_ps_worker, PsWorkerOptions};
    use crate::logger::Logger;

    let worker = create_ps_worker(PsWorkerOptions {
        log: Logger::silent(),
        init: None,
        exe: None,
        idle_ms: None,
        keep_warm: None,
    });
    let started = std::time::Instant::now();
    let status = read_network(&worker, None).await.expect("a status");
    let ms = started.elapsed().as_millis();
    if status.kind == SystemStatusNetworkKind::None {
        assert!(!status.connected);
    }
    if let Some(signal) = status.signal {
        assert!((0.0..=100.0).contains(&signal));
    }
    println!("[network] {} in {ms} ms", status.kind);
    worker.dispose();
}
