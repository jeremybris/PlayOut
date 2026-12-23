//! Port of `src/main/streaming/upnp.test.ts`.

use std::cell::Cell;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use bytes::Bytes;
use futures::{FutureExt, StreamExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use regex::Regex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;

use super::discovery::{NetworkInterfaceFamily, NetworkInterfaceInfo, NetworkInterfaces};
use super::upnp::*;

const LOCATION: &str = "http://192.168.1.1:5000/rootDesc.xml";

const DESCRIPTION: &str = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <device>
    <deviceType>urn:schemas-upnp-org:device:InternetGatewayDevice:1</deviceType>
    <friendlyName>Test Router</friendlyName>
    <serviceList><service>
      <serviceType>urn:schemas-upnp-org:service:Layer3Forwarding:1</serviceType>
      <controlURL>/ctl/L3F</controlURL>
    </service></serviceList>
    <deviceList><device>
      <deviceType>urn:schemas-upnp-org:device:WANDevice:1</deviceType>
      <deviceList><device>
        <deviceType>urn:schemas-upnp-org:device:WANConnectionDevice:1</deviceType>
        <serviceList>
          <service>
            <serviceType>urn:schemas-upnp-org:service:WANPPPConnection:1</serviceType>
            <controlURL>/ctl/PPP</controlURL>
          </service>
          <service>
            <serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
            <controlURL>/ctl/IPConn</controlURL>
          </service>
        </serviceList>
      </device></deviceList>
    </device></deviceList>
  </device>
</root>"#;

fn soap_response(action: &str, inner: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:{action}Response xmlns:u="urn:schemas-upnp-org:service:WANIPConnection:1">{inner}</u:{action}Response></s:Body></s:Envelope>"#
    )
}

fn soap_fault(code: u64, description: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>{code}</errorCode><errorDescription>{description}</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#
    )
}

fn iface(address: &str, netmask: &str, internal: bool) -> NetworkInterfaceInfo {
    NetworkInterfaceInfo {
        address: address.to_string(),
        netmask: netmask.to_string(),
        family: NetworkInterfaceFamily::IPv4,
        mac: "00:00:00:00:00:00".to_string(),
        internal,
        cidr: None,
    }
}

#[derive(Debug, Clone)]
struct Sent {
    msg: String,
    port: u16,
    address: String,
}

/// What a [`FakeSocket`] is bound to.
#[derive(Debug, Clone, PartialEq)]
enum Bound {
    Unbound,
    To(Option<String>),
}

struct FakeSocket {
    sent: Mutex<Vec<Sent>>,
    bound_to: Mutex<Bound>,
    closed: AtomicBool,
    inbox: Mutex<Vec<Datagram>>,
    arrived: Notify,
}

impl FakeSocket {
    fn new() -> Arc<Self> {
        Arc::new(FakeSocket {
            sent: Mutex::new(Vec::new()),
            bound_to: Mutex::new(Bound::Unbound),
            closed: AtomicBool::new(false),
            inbox: Mutex::new(Vec::new()),
            arrived: Notify::new(),
        })
    }

    fn reply_from(&self, text: &str, from: &str) {
        self.inbox.lock().push(Datagram {
            data: text.as_bytes().to_vec(),
            address: from.to_string(),
            port: 1900,
        });
        self.arrived.notify_one();
    }

    fn reply(&self, text: &str) {
        self.reply_from(text, "192.168.1.1");
    }

    fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn sent(&self) -> Vec<Sent> {
        self.sent.lock().clone()
    }
}

#[async_trait]
impl UdpSocket for FakeSocket {
    async fn bind(&self, _port: u16, address: Option<&str>) -> io::Result<()> {
        *self.bound_to.lock() = Bound::To(address.map(str::to_string));
        Ok(())
    }

    async fn send(&self, msg: &[u8], port: u16, address: &str) -> io::Result<()> {
        self.sent.lock().push(Sent {
            msg: String::from_utf8_lossy(msg).into_owned(),
            port,
            address: address.to_string(),
        });
        Ok(())
    }

    async fn recv(&self) -> io::Result<Datagram> {
        loop {
            {
                let mut inbox = self.inbox.lock();
                if !inbox.is_empty() {
                    return Ok(inbox.remove(0));
                }
            }
            self.arrived.notified().await;
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

fn ssdp_ok() -> String {
    format!("HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\nST: urn:schemas-upnp-org:service:WANIPConnection:1\r\nLOCATION: {LOCATION}\r\nSERVER: Test\r\n\r\n")
}

/// `new Response(body, { status })`.
fn response(status: u16, body: impl Into<Bytes>) -> HttpResponse {
    let body: Bytes = body.into();
    HttpResponse {
        status,
        headers: Vec::new(),
        body: Some(futures::stream::once(async move { Ok(body) }).boxed()),
    }
}

fn with_header(mut res: HttpResponse, name: &str, value: &str) -> HttpResponse {
    res.headers.push((name.to_string(), value.to_string()));
    res
}

type Calls = Arc<Mutex<Vec<HttpRequest>>>;

fn fake_fetch(
    route: impl Fn(&HttpRequest) -> anyhow::Result<HttpResponse> + Send + Sync + 'static,
) -> (Fetch, Calls) {
    let calls: Calls = Arc::default();
    let fetch: Fetch = {
        let calls = calls.clone();
        Arc::new(move |request: HttpRequest| {
            calls.lock().push(request.clone());
            let answer = route(&request);
            async move { answer }.boxed()
        })
    };
    (fetch, calls)
}

fn header<'a>(request: &'a HttpRequest, name: &str) -> &'a str {
    request
        .headers
        .iter()
        .find(|(key, _)| key == name)
        .map_or("", |(_, value)| value.as_str())
}

fn soap_action(request: &HttpRequest) -> String {
    header(request, "SOAPAction")
        .replace('"', "")
        .split('#')
        .nth(1)
        .unwrap_or_default()
        .to_string()
}

fn client_of(socket: &Arc<FakeSocket>, fetch: Fetch) -> Arc<dyn UpnpClient> {
    let socket = socket.clone();
    create_upnp_client(UpnpDeps {
        create_socket: Some(Arc::new(move || Ok(socket.clone() as Arc<dyn UdpSocket>))),
        fetch: Some(fetch),
        log: None,
        local_address: Some(Arc::new(|| Ok("192.168.1.20".to_string()))),
    })
}

type Pending = tokio::task::JoinHandle<Option<UpnpGateway>>;

/// Start a discovery and let it bind and send (the TS `client.discover(..); await flush()`).
async fn discover(client: Arc<dyn UpnpClient>, timeout_ms: u64) -> Pending {
    let pending = tokio::spawn(async move { client.discover(Some(timeout_ms)).await });
    flush().await;
    pending
}

async fn flush() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

fn upnp_error(err: &anyhow::Error) -> &UpnpError {
    err.downcast_ref::<UpnpError>().expect("a UpnpError")
}

// parseSsdpResponse

#[test]
fn reads_location_and_st_case_insensitively() {
    assert_eq!(
        parse_ssdp_response(&ssdp_ok().replace("LOCATION", "Location")),
        Some(SsdpResponse {
            location: LOCATION.to_string(),
            st: "urn:schemas-upnp-org:service:WANIPConnection:1".to_string(),
        })
    );
}

#[test]
fn ignores_notifications_missing_or_non_http_locations() {
    assert_eq!(
        parse_ssdp_response("NOTIFY * HTTP/1.1\r\nLOCATION: http://x/\r\n\r\n"),
        None
    );
    assert_eq!(
        parse_ssdp_response("HTTP/1.1 200 OK\r\nST: x\r\n\r\n"),
        None
    );
    assert_eq!(
        parse_ssdp_response("HTTP/1.1 200 OK\r\nLOCATION: file:///c:/x\r\n\r\n"),
        None
    );
}

// findWanServices

fn control_urls(xml: &str) -> Vec<String> {
    find_wan_services(xml, LOCATION)
        .unwrap()
        .into_iter()
        .map(|s| s.control_url)
        .collect()
}

#[test]
fn finds_nested_wan_services_ip_before_ppp_resolved_against_the_location() {
    let services = find_wan_services(DESCRIPTION, LOCATION).unwrap();
    let found: Vec<(&str, &str)> = services
        .iter()
        .map(|s| (s.service_type.as_str(), s.control_url.as_str()))
        .collect();
    assert_eq!(
        found,
        [
            (
                "urn:schemas-upnp-org:service:WANIPConnection:1",
                "http://192.168.1.1:5000/ctl/IPConn"
            ),
            (
                "urn:schemas-upnp-org:service:WANPPPConnection:1",
                "http://192.168.1.1:5000/ctl/PPP"
            ),
        ]
    );
}

#[test]
fn prefers_url_base_when_the_description_has_one() {
    let xml = DESCRIPTION.replacen(
        "<device>",
        "<URLBase>http://192.168.1.1:8080/</URLBase><device>",
        1,
    );
    assert_eq!(control_urls(&xml)[0], "http://192.168.1.1:8080/ctl/IPConn");
}

#[test]
fn drops_control_urls_on_another_host_than_the_location() {
    let elsewhere = DESCRIPTION.replacen("/ctl/IPConn", "http://127.0.0.1:47990/api/apps", 1);
    assert_eq!(
        control_urls(&elsewhere),
        ["http://192.168.1.1:5000/ctl/PPP"]
    );
    let base = DESCRIPTION.replacen(
        "<device>",
        "<URLBase>http://203.0.113.5/</URLBase><device>",
        1,
    );
    assert_eq!(find_wan_services(&base, LOCATION).unwrap(), []);
}

#[test]
fn returns_nothing_for_devices_that_are_not_gateways() {
    assert_eq!(
        find_wan_services(
            "<root><device><friendlyName>TV</friendlyName></device></root>",
            LOCATION
        )
        .unwrap(),
        []
    );
    assert_eq!(find_wan_services("not xml", LOCATION).unwrap(), []);
}

/// Not in the TypeScript suite: fast-xml-parser refused such a document by itself.
#[test]
fn refuses_a_description_nested_without_end() {
    assert!(find_wan_services(&"<a>".repeat(300_000), LOCATION).is_err());
}

// readCapped

/// A body of chunks of 'a's; the flag says whether it was dropped before its end.
fn streamed(chunks: &[usize]) -> (HttpResponse, Arc<AtomicBool>) {
    struct Source {
        chunks: std::vec::IntoIter<usize>,
        ended: Cell<bool>,
        cancelled: Arc<AtomicBool>,
    }
    impl Drop for Source {
        fn drop(&mut self) {
            if !self.ended.get() {
                self.cancelled.store(true, Ordering::SeqCst);
            }
        }
    }
    let cancelled = Arc::new(AtomicBool::new(false));
    let source = Source {
        chunks: chunks.to_vec().into_iter(),
        ended: Cell::new(false),
        cancelled: cancelled.clone(),
    };
    let body = futures::stream::unfold(source, |mut source| async move {
        match source.chunks.next() {
            Some(len) => Some((Ok(Bytes::from(vec![b'a'; len])), source)),
            None => {
                source.ended.set(true);
                None
            }
        }
    })
    .boxed();
    let res = HttpResponse {
        status: 200,
        headers: Vec::new(),
        body: Some(body),
    };
    (res, cancelled)
}

#[tokio::test]
async fn reads_a_body_within_the_limit() {
    assert_eq!(
        read_capped(response(200, "héllo"), 100).await.unwrap(),
        "héllo"
    );
    let empty = HttpResponse {
        status: 200,
        headers: Vec::new(),
        body: None,
    };
    assert_eq!(read_capped(empty, 100).await.unwrap(), "");
    // The flag of the tests below only tells a body cut short.
    let (res, cancelled) = streamed(&[60, 30]);
    assert_eq!(read_capped(res, 100).await.unwrap().len(), 90);
    assert!(!cancelled.load(Ordering::SeqCst));
}

#[tokio::test]
async fn refuses_a_declared_length_over_the_limit_without_reading() {
    let res = with_header(response(200, "abc"), "content-length", "5000");
    let err = read_capped(res, 100).await.unwrap_err();
    assert!(err.to_string().contains("too large (5000 bytes)"), "{err}");
}

#[tokio::test]
async fn stops_reading_a_stream_once_it_passes_the_limit() {
    let (res, cancelled) = streamed(&[60, 60, 60, 60]);
    let err = read_capped(res, 100).await.unwrap_err();
    assert!(err.to_string().contains("over 100 bytes"), "{err}");
    assert!(cancelled.load(Ordering::SeqCst));
}

// SOAP helpers

#[test]
fn escapes_argument_values() {
    let xml = soap_envelope(
        "urn:x:1",
        "AddPortMapping",
        &[("NewPortMappingDescription", "A & <B>".to_string())],
    );
    assert!(
        xml.contains("<NewPortMappingDescription>A &amp; &lt;B&gt;</NewPortMappingDescription>")
    );
    assert!(xml.contains(r#"<u:AddPortMapping xmlns:u="urn:x:1">"#));
}

#[test]
fn reads_the_upnp_error_of_a_fault() {
    assert_eq!(
        parse_soap_fault(&soap_fault(718, "ConflictInMappingEntry")),
        Some(SoapFault {
            code: Some(718),
            description: "ConflictInMappingEntry".to_string(),
        })
    );
    assert_eq!(parse_soap_fault(&soap_response("X", "")), None);
}

// local addresses

fn interfaces() -> NetworkInterfaces {
    IndexMap::from([
        (
            "Loopback".to_string(),
            vec![iface("127.0.0.1", "255.0.0.0", true)],
        ),
        (
            "Tailscale".to_string(),
            vec![iface("100.101.102.103", "255.192.0.0", false)],
        ),
        (
            "Public".to_string(),
            vec![iface("203.0.113.5", "255.255.255.0", false)],
        ),
        (
            "Ethernet".to_string(),
            vec![
                iface("192.168.1.20", "255.255.255.0", false),
                NetworkInterfaceInfo {
                    family: NetworkInterfaceFamily::IPv6,
                    ..iface("fe80::1", "ffff::", false)
                },
            ],
        ),
        (
            "APIPA".to_string(),
            vec![iface("169.254.3.4", "255.255.0.0", false)],
        ),
        (
            "HyperV".to_string(),
            vec![iface("172.20.0.1", "255.255.240.0", false)],
        ),
    ])
}

#[test]
fn lists_non_internal_ipv4_private_ranges_first_and_overlays_last() {
    assert_eq!(
        local_ipv4_addresses(Some(&interfaces())),
        [
            "192.168.1.20",
            "172.20.0.1",
            "203.0.113.5",
            "100.101.102.103"
        ]
    );
}

#[test]
fn picks_the_address_on_the_gateway_subnet() {
    let interfaces = interfaces();
    let pick = |host: &str| pick_internal_client(host, Some(&interfaces));
    assert_eq!(pick("192.168.1.1").as_deref(), Some("192.168.1.20"));
    assert_eq!(pick("172.20.5.1").as_deref(), Some("172.20.0.1"));
}

#[test]
fn falls_back_to_the_longest_shared_prefix_then_the_first_lan_address() {
    let interfaces = interfaces();
    let pick = |host: &str| pick_internal_client(host, Some(&interfaces));
    assert_eq!(pick("192.168.7.1").as_deref(), Some("192.168.1.20"));
    assert_eq!(pick("router.local").as_deref(), Some("192.168.1.20"));
    assert_eq!(
        pick_internal_client("192.168.1.1", Some(&NetworkInterfaces::new())),
        None
    );
}

// createUpnpClient.discover

#[tokio::test]
async fn searches_reads_the_description_and_returns_a_gateway() {
    let socket = FakeSocket::new();
    let (http, calls) = fake_fetch(|request| {
        Ok(if request.url == LOCATION {
            response(200, DESCRIPTION)
        } else if soap_action(request) == "GetExternalIPAddress" {
            response(
                200,
                soap_response(
                    "GetExternalIPAddress",
                    "<NewExternalIPAddress>198.51.100.7</NewExternalIPAddress>",
                ),
            )
        } else {
            response(404, "")
        })
    });
    let pending = discover(client_of(&socket, http), 500).await;
    assert_eq!(
        *socket.bound_to.lock(),
        Bound::To(Some("192.168.1.20".to_string()))
    );
    let sent = socket.sent();
    assert!(!sent.is_empty());
    assert_eq!(sent[0].port, 1900);
    assert_eq!(sent[0].address, "239.255.255.250");
    assert!(sent.iter().any(|s| s
        .msg
        .contains("ST: urn:schemas-upnp-org:service:WANIPConnection:1")));
    socket.reply(&ssdp_ok());
    socket.reply(&ssdp_ok()); // a second answer for the same LOCATION is not fetched again
    let gateway = pending.await.unwrap().expect("a gateway");
    assert_eq!(gateway.host, "192.168.1.1");
    assert_eq!(
        gateway.service_type,
        "urn:schemas-upnp-org:service:WANIPConnection:1"
    );
    assert_eq!(gateway.friendly_name.as_deref(), Some("Test Router"));
    assert!(socket.closed());
    assert_eq!(calls.lock().iter().filter(|c| c.url == LOCATION).count(), 1);
    assert_eq!(gateway.external_ip().await.unwrap(), "198.51.100.7");
}

#[tokio::test]
async fn uses_the_connected_service_when_the_router_has_both_ip_and_ppp() {
    let socket = FakeSocket::new();
    let (http, _) = fake_fetch(|request| {
        Ok(if request.url == LOCATION {
            response(200, DESCRIPTION)
        } else if request.url.ends_with("/ctl/IPConn") {
            response(
                200,
                soap_response(
                    "GetExternalIPAddress",
                    "<NewExternalIPAddress></NewExternalIPAddress>",
                ),
            )
        } else {
            response(
                200,
                soap_response(
                    "GetExternalIPAddress",
                    "<NewExternalIPAddress>198.51.100.9</NewExternalIPAddress>",
                ),
            )
        })
    });
    let pending = discover(client_of(&socket, http), 500).await;
    socket.reply(&ssdp_ok());
    let gateway = pending.await.unwrap().expect("a gateway");
    assert_eq!(
        gateway.service_type,
        "urn:schemas-upnp-org:service:WANPPPConnection:1"
    );
}

#[tokio::test(start_paused = true)]
async fn returns_null_after_the_timeout_when_nothing_answers() {
    let socket = FakeSocket::new();
    let (http, _) = fake_fetch(|_| Ok(response(200, "")));
    let pending = discover(client_of(&socket, http), 3000).await;
    assert_eq!(socket.sent().len(), 5);
    tokio::time::advance(Duration::from_millis(1001)).await;
    flush().await;
    // asked twice: the retry covers a dropped datagram
    assert_eq!(socket.sent().len(), 10);
    assert!(!pending.is_finished());
    tokio::time::advance(Duration::from_millis(2000)).await;
    flush().await;
    assert!(pending.is_finished());
    assert!(pending.await.unwrap().is_none());
    assert_eq!(socket.sent().len(), 10);
    assert!(socket.closed());
}

#[tokio::test]
async fn returns_null_when_the_only_answer_is_not_a_gateway() {
    let socket = FakeSocket::new();
    let (http, calls) = fake_fetch(|_| {
        Ok(response(
            200,
            "<root><device><friendlyName>TV</friendlyName></device></root>",
        ))
    });
    let pending = discover(client_of(&socket, http), 50).await;
    socket.reply(&ssdp_ok());
    assert!(pending.await.unwrap().is_none());
    assert_eq!(calls.lock().len(), 1);
}

#[tokio::test]
async fn ignores_an_answer_whose_location_is_not_on_the_sender() {
    let socket = FakeSocket::new();
    let (http, calls) = fake_fetch(|_| Ok(response(200, DESCRIPTION)));
    let pending = discover(client_of(&socket, http), 50).await;
    socket.reply_from(&ssdp_ok(), "192.168.1.66");
    socket.reply_from(
        &ssdp_ok().replace(LOCATION, "http://127.0.0.1:47990/"),
        "192.168.1.1",
    );
    assert!(pending.await.unwrap().is_none());
    assert!(calls.lock().is_empty());
    assert!(socket.inbox.lock().is_empty());
}

#[tokio::test]
async fn does_not_follow_redirects_when_reading_the_description() {
    let socket = FakeSocket::new();
    let (http, calls) = fake_fetch(|_| Ok(response(200, "")));
    let pending = discover(client_of(&socket, http), 50).await;
    socket.reply(&ssdp_ok());
    pending.await.unwrap();
    assert!(calls.lock()[0].refuse_redirects);
}

#[tokio::test]
async fn opens_one_socket_per_local_address_by_default() {
    let sockets: Arc<Mutex<Vec<Arc<FakeSocket>>>> = Arc::default();
    let (http, _) = fake_fetch(|_| Ok(response(200, "")));
    let client = create_upnp_client(UpnpDeps {
        create_socket: Some({
            let sockets = sockets.clone();
            Arc::new(move || {
                let socket = FakeSocket::new();
                sockets.lock().push(socket.clone());
                Ok(socket as Arc<dyn UdpSocket>)
            })
        }),
        fetch: Some(http),
        ..UpnpDeps::default()
    });
    client.discover(Some(20)).await;
    let sockets = sockets.lock();
    assert!(!sockets.is_empty());
    assert!(sockets.iter().all(|s| s.closed()));
}

/// Not in the TypeScript suite: the real socket and the real HTTP request, against a router on the loopback.
#[tokio::test]
async fn the_real_edges_send_receive_and_refuse_redirects() {
    let make = default_udp_socket();
    let (a, b) = (make().unwrap(), make().unwrap());
    assert!(a.recv().await.is_err());
    a.bind(0, Some("127.0.0.1")).await.unwrap();
    b.bind(0, Some("127.0.0.1")).await.unwrap();
    a.set_multicast_ttl(4).unwrap();
    a.set_multicast_interface("127.0.0.1").unwrap();
    // b learns a's port from what a sends to the port b tells it: ask the system through a plain socket.
    let plain = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let plain_port = plain.local_addr().unwrap().port();
    a.send(b"question", plain_port, "127.0.0.1").await.unwrap();
    let mut buf = [0u8; 64];
    let (len, from) = plain.recv_from(&mut buf).await.unwrap();
    assert_eq!(&buf[..len], b"question");
    b.send(b"answer", from.port(), "127.0.0.1").await.unwrap();
    let datagram = a.recv().await.unwrap();
    assert_eq!(datagram.data, b"answer");
    assert_eq!(datagram.address, "127.0.0.1");
    a.close();
    a.close();
    assert!(a.recv().await.is_err());

    // The router: its description lives where the first request is redirected to, or at once.
    for redirect in [false, true] {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let location = format!("http://{}/desc.xml", server.local_addr().unwrap());
        let hits = Arc::new(AtomicU64::new(0));
        let serving = tokio::spawn({
            let (hits, location) = (hits.clone(), location.clone());
            async move {
                loop {
                    let (mut stream, _) = server.accept().await.unwrap();
                    hits.fetch_add(1, Ordering::SeqCst);
                    let mut request = vec![0u8; 8192];
                    let _ = stream.read(&mut request).await;
                    let (status, extra, body) = if redirect {
                        ("302 Found", format!("Location: {location}2\r\n"), "")
                    } else {
                        ("200 OK", String::new(), DESCRIPTION)
                    };
                    let answer = format!(
                        "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(answer.as_bytes()).await;
                }
            }
        });
        let socket = FakeSocket::new();
        let client = create_upnp_client(UpnpDeps {
            create_socket: Some({
                let socket = socket.clone();
                Arc::new(move || Ok(socket.clone() as Arc<dyn UdpSocket>))
            }),
            local_address: Some(Arc::new(|| Ok("127.0.0.1".to_string()))),
            ..UpnpDeps::default()
        });
        // The description is awaited past the search time, so this only bounds the redirected case.
        let pending = discover(client, 300).await;
        socket.reply_from(&ssdp_ok().replace(LOCATION, &location), "127.0.0.1");
        let gateway = pending.await.unwrap();
        serving.abort();
        assert_eq!(gateway.is_some(), !redirect);
        if redirect {
            assert_eq!(hits.load(Ordering::SeqCst), 1);
        }
    }
}

/// Not in the TypeScript suite: fetch itself refused a URL with a user name or password in it.
#[tokio::test]
async fn does_not_request_a_location_that_carries_credentials() {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = server.local_addr().unwrap();
    let socket = FakeSocket::new();
    let client = create_upnp_client(UpnpDeps {
        create_socket: Some({
            let socket = socket.clone();
            Arc::new(move || Ok(socket.clone() as Arc<dyn UdpSocket>))
        }),
        local_address: Some(Arc::new(|| Ok("127.0.0.1".to_string()))),
        ..UpnpDeps::default()
    });
    let pending = discover(client, 100).await;
    let location = format!("http://user:secret@{address}/desc.xml");
    socket.reply_from(&ssdp_ok().replace(LOCATION, &location), "127.0.0.1");
    assert!(pending.await.unwrap().is_none());
    assert!(socket.inbox.lock().is_empty());
    // Nothing ever connected.
    assert!(server.accept().now_or_never().is_none());
}

// gateway SOAP actions

async fn gateway_with(
    route: impl Fn(&HttpRequest) -> anyhow::Result<HttpResponse> + Send + Sync + 'static,
) -> (UpnpGateway, Calls) {
    let socket = FakeSocket::new();
    let single = Regex::new(
        r"<service>\s*<serviceType>urn:schemas-upnp-org:service:WANPPPConnection:1[\s\S]*?</service>",
    )
    .unwrap()
    .replace(DESCRIPTION, "")
    .into_owned();
    let (http, calls) = fake_fetch(move |request| {
        if request.url == LOCATION {
            Ok(response(200, single.clone()))
        } else {
            route(request)
        }
    });
    let pending = discover(client_of(&socket, http), 500).await;
    socket.reply(&ssdp_ok());
    let gateway = pending.await.unwrap().expect("no gateway");
    (gateway, calls)
}

fn mapping(protocol: PortProtocol, port: u32, lease_seconds: u32) -> PortMappingRequest {
    PortMappingRequest {
        protocol,
        external_port: port,
        internal_port: port,
        internal_client: "192.168.1.20".to_string(),
        description: "x".to_string(),
        lease_seconds,
    }
}

#[tokio::test]
async fn sends_add_port_mapping_with_every_argument() {
    let (gateway, calls) =
        gateway_with(|_| Ok(response(200, soap_response("AddPortMapping", "")))).await;
    let lease = gateway
        .add_port_mapping(PortMappingRequest {
            description: "PlayOut streaming".to_string(),
            ..mapping(PortProtocol::Tcp, 47900, 3600)
        })
        .await
        .unwrap();
    assert_eq!(
        lease,
        PortMappingLease {
            lease_seconds: 3600
        }
    );
    let request = calls.lock().last().cloned().unwrap();
    assert_eq!(request.url, "http://192.168.1.1:5000/ctl/IPConn");
    assert_eq!(request.method, "POST");
    assert!(request.refuse_redirects);
    assert_eq!(
        header(&request, "SOAPAction"),
        "\"urn:schemas-upnp-org:service:WANIPConnection:1#AddPortMapping\""
    );
    let body = request.body.unwrap();
    for part in [
        "<NewRemoteHost></NewRemoteHost>",
        "<NewExternalPort>47900</NewExternalPort>",
        "<NewProtocol>TCP</NewProtocol>",
        "<NewInternalPort>47900</NewInternalPort>",
        "<NewInternalClient>192.168.1.20</NewInternalClient>",
        "<NewEnabled>1</NewEnabled>",
        "<NewPortMappingDescription>PlayOut streaming</NewPortMappingDescription>",
        "<NewLeaseDuration>3600</NewLeaseDuration>",
    ] {
        assert!(body.contains(part), "{part} in {body}");
    }
}

#[tokio::test]
async fn turns_a_conflict_into_a_readable_upnp_error() {
    let (gateway, _) =
        gateway_with(|_| Ok(response(500, soap_fault(718, "ConflictInMappingEntry")))).await;
    let err = gateway
        .add_port_mapping(mapping(PortProtocol::Udp, 47998, 0))
        .await
        .unwrap_err();
    assert_eq!(upnp_error(&err).code, Some(718));
    assert_eq!(
        upnp_error(&err).message,
        "UPnP AddPortMapping failed: the port is already forwarded to another device (error 718)"
    );
}

#[tokio::test]
async fn retries_without_a_lease_when_the_router_only_allows_permanent_mappings() {
    let leases: Arc<Mutex<Vec<String>>> = Arc::default();
    let (gateway, _) = gateway_with({
        let leases = leases.clone();
        move |request| {
            let lease = Regex::new(r"<NewLeaseDuration>(\d+)<")
                .unwrap()
                .captures(request.body.as_deref().unwrap_or_default())
                .map(|m| m[1].to_string())
                .unwrap_or_default();
            leases.lock().push(lease.clone());
            Ok(if lease == "0" {
                response(200, soap_response("AddPortMapping", ""))
            } else {
                response(500, soap_fault(725, "OnlyPermanentLeasesSupported"))
            })
        }
    })
    .await;
    let lease = gateway
        .add_port_mapping(mapping(PortProtocol::Tcp, 47900, 3600))
        .await
        .unwrap();
    assert_eq!(lease, PortMappingLease { lease_seconds: 0 });
    assert_eq!(*leases.lock(), ["3600", "0"]);
}

#[tokio::test]
async fn refuses_an_oversized_soap_answer() {
    let (gateway, _) = gateway_with(|_| {
        Ok(with_header(
            response(200, "x".repeat(65 * 1024 + 1)),
            "content-length",
            "",
        ))
    })
    .await;
    let err = gateway.external_ip().await.unwrap_err();
    assert!(
        err.to_string()
            .contains("unreadable answer (response too large"),
        "{err}"
    );
}

#[tokio::test]
async fn rejects_invalid_ports_before_calling_the_router() {
    let (gateway, calls) = gateway_with(|_| Ok(response(200, ""))).await;
    let before = calls.lock().len();
    let err = gateway
        .add_port_mapping(PortMappingRequest {
            internal_port: 1,
            ..mapping(PortProtocol::Tcp, 70000, 0)
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Invalid port"), "{err}");
    assert_eq!(calls.lock().len(), before);
}

#[tokio::test]
async fn treats_deleting_a_missing_mapping_as_done_other_errors_as_errors() {
    let code = Arc::new(AtomicU64::new(714));
    let (gateway, _) = gateway_with({
        let code = code.clone();
        move |_| {
            Ok(response(
                500,
                soap_fault(code.load(Ordering::SeqCst), "NoSuchEntryInArray"),
            ))
        }
    })
    .await;
    let request = DeletePortMappingRequest {
        protocol: PortProtocol::Tcp,
        external_port: 47900,
    };
    gateway.delete_port_mapping(request).await.unwrap();
    code.store(606, Ordering::SeqCst);
    let err = gateway.delete_port_mapping(request).await.unwrap_err();
    assert!(err.to_string().contains("error 606"), "{err}");
}

#[tokio::test]
async fn reports_a_router_that_does_not_answer() {
    let (gateway, _) = gateway_with(|_| Err(anyhow!("fetch failed"))).await;
    let err = gateway.external_ip().await.unwrap_err();
    assert!(
        err.to_string().contains("did not answer (fetch failed)"),
        "{err}"
    );
}

#[tokio::test]
async fn rejects_an_empty_external_address() {
    let (gateway, _) = gateway_with(|_| {
        Ok(response(
            200,
            soap_response(
                "GetExternalIPAddress",
                "<NewExternalIPAddress>0.0.0.0</NewExternalIPAddress>",
            ),
        ))
    })
    .await;
    let err = gateway.external_ip().await.unwrap_err();
    assert!(err.to_string().contains("no external address"), "{err}");
}
