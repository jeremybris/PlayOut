use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;

use super::discovery::{
    broadcast_addresses, create_discovery_responder, discover_hosts, network_interfaces,
    DiscoverOptions, DiscoveryInfo, DiscoveryResponderDeps, FoundHost, NetworkInterfaceFamily,
    NetworkInterfaceInfo,
};

fn fp() -> String {
    "ab".repeat(32)
}

/// A free UDP port (bind to 0, read it, close).
fn free_port() -> u16 {
    let s = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
    s.local_addr().expect("address").port()
}

fn deps(port: u16, id: &str, name: &str, service_port: u16) -> DiscoveryResponderDeps {
    let info = DiscoveryInfo {
        id: id.into(),
        name: name.into(),
        port: service_port,
        fingerprint: fp(),
    };
    DiscoveryResponderDeps {
        port,
        info: Arc::new(move || info.clone()),
        log: None,
        create_socket: None,
        now: None,
    }
}

#[tokio::test]
async fn finds_a_responding_host_and_ignores_other_datagrams() {
    let port = free_port();
    let responder = create_discovery_responder(deps(port, "host-1", "Living Room PC", 47900));
    responder.start().await.expect("start");

    let found = discover_hosts(DiscoverOptions {
        port,
        targets: Some(vec!["127.0.0.1".into(), "127.0.0.1".into()]),
        timeout_ms: Some(500),
        ..Default::default()
    })
    .await;
    assert_eq!(
        found,
        vec![FoundHost {
            id: "host-1".into(),
            name: "Living Room PC".into(),
            port: 47900,
            fingerprint: fp(),
            address: "127.0.0.1".into(),
        }]
    );

    // Anything but the question gets no answer.
    let probe = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind");
    probe
        .send_to(b"HELLO", ("127.0.0.1", port))
        .await
        .expect("send");
    let mut buf = [0u8; 2048];
    let answer = tokio::time::timeout(Duration::from_millis(200), probe.recv_from(&mut buf)).await;
    assert!(answer.is_err(), "an answer came");
    responder.stop().await;
    // Stopped: the port is free again.
    std::net::UdpSocket::bind(("0.0.0.0", port)).expect("the port is free");
}

#[tokio::test]
async fn resolves_empty_when_nobody_answers() {
    let port = free_port();
    let found = discover_hosts(DiscoverOptions {
        port,
        targets: Some(vec!["127.0.0.1".into()]),
        timeout_ms: Some(200),
        ..Default::default()
    })
    .await;
    assert_eq!(found, vec![]);
}

#[tokio::test]
async fn rejects_start_when_the_port_is_taken() {
    let taken = std::net::UdpSocket::bind("0.0.0.0:0").expect("bind");
    let port = taken.local_addr().expect("address").port();
    let responder = create_discovery_responder(deps(port, "x", "x", 1));
    assert!(responder.start().await.is_err());
}

fn ipv4(address: &str, netmask: &str, prefix: u32, internal: bool) -> Vec<NetworkInterfaceInfo> {
    vec![NetworkInterfaceInfo {
        address: address.into(),
        netmask: netmask.into(),
        family: NetworkInterfaceFamily::IPv4,
        mac: "00:00:00:00:00:00".into(),
        internal,
        cidr: Some(format!("{address}/{prefix}")),
    }]
}

#[test]
fn computes_each_interface_broadcast_address() {
    let interfaces = IndexMap::from([
        (
            "Ethernet".to_string(),
            ipv4("192.168.1.20", "255.255.255.0", 24, false),
        ),
        (
            "Wi-Fi".to_string(),
            ipv4("10.0.5.3", "255.255.240.0", 20, false),
        ),
        (
            "Loopback".to_string(),
            ipv4("127.0.0.1", "255.0.0.0", 8, true),
        ),
    ]);
    assert_eq!(
        broadcast_addresses(Some(&interfaces)),
        ["192.168.1.255", "10.0.15.255"]
    );
}

/// Not in the TypeScript, where Node answers this: the port's own system calls.
#[cfg(any(windows, unix))]
#[test]
fn lists_this_pc_s_interfaces_the_loopback_among_them() {
    let loopback = network_interfaces()
        .into_values()
        .flatten()
        .find(|ni| ni.address == "127.0.0.1")
        .expect("the loopback address");
    assert!(loopback.internal);
    assert_eq!(loopback.netmask, "255.0.0.0");
    assert_eq!(loopback.family, NetworkInterfaceFamily::IPv4);
}
