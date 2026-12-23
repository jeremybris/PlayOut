//! A small UPnP Internet Gateway Device client: finds the router by SSDP, then asks it over SOAP for its external
//! address and to open or close port mappings. Only what the streaming host needs (no NAT-PMP/PCP, no event
//! subscriptions).
//!
//! Every network edge is injectable (UDP socket, fetch, the local addresses) so the tests run without a router.

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::net::Ipv4Addr;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::stream::{BoxStream, FuturesUnordered};
use futures::{FutureExt, StreamExt};
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use quick_xml::events::Event;
use quick_xml::Reader;
use serde::{Deserialize, Serialize};
use tokio::time::{sleep, timeout_at, Instant};
use url::Url;

use super::discovery::{
    network_interfaces, NetworkInterfaceFamily, NetworkInterfaceInfo, NetworkInterfaces,
};
use crate::logger::Logger;
use crate::util::text::js_trim;

const SSDP_ADDRESS: &str = "239.255.255.250";
const SSDP_PORT: u16 = 1900;
const SOAP_TIMEOUT_MS: u64 = 5000;
const DESCRIPTION_TIMEOUT_MS: u64 = 4000;
/// Device descriptions are a few KB; anything far larger is not a router talking to us.
const MAX_DESCRIPTION_BYTES: usize = 1024 * 1024;
/// SOAP answers to the few actions we send are a few hundred bytes.
const MAX_SOAP_BYTES: usize = 64 * 1024;
/// How long discover looks for a gateway when the caller does not say.
const DEFAULT_DISCOVER_TIMEOUT_MS: u64 = 3000;

/// The WAN connection services that can map ports, best first.
pub const WAN_SERVICES: [&str; 3] = [
    "urn:schemas-upnp-org:service:WANIPConnection:2",
    "urn:schemas-upnp-org:service:WANIPConnection:1",
    "urn:schemas-upnp-org:service:WANPPPConnection:1",
];

/// What M-SEARCH asks for: the services themselves, plus the IGD device types because some routers only answer
/// those (the device description then names the service either way).
const SEARCH_TARGETS: [&str; 5] = [
    WAN_SERVICES[0],
    WAN_SERVICES[1],
    WAN_SERVICES[2],
    "urn:schemas-upnp-org:device:InternetGatewayDevice:1",
    "urn:schemas-upnp-org:device:InternetGatewayDevice:2",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PortProtocol {
    #[serde(rename = "TCP")]
    Tcp,
    #[serde(rename = "UDP")]
    Udp,
}

impl PortProtocol {
    pub fn as_str(&self) -> &'static str {
        match self {
            PortProtocol::Tcp => "TCP",
            PortProtocol::Udp => "UDP",
        }
    }
}

impl fmt::Display for PortProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PortProtocol {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "TCP" => Ok(PortProtocol::Tcp),
            "UDP" => Ok(PortProtocol::Udp),
            _ => Err(anyhow!("unknown port protocol: {s}")),
        }
    }
}

/// PORT-NOTE: the ports are wider than a port (u32), so that one out of range is refused with an error by
/// [`UpnpGateway::add_port_mapping`], as in TS, instead of being cut to 16 bits by a caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortMappingRequest {
    pub protocol: PortProtocol,
    pub external_port: u32,
    pub internal_port: u32,
    /// The LAN address the router forwards to (this PC; see [`pick_internal_client`]).
    pub internal_client: String,
    pub description: String,
    /// 0 asks for a permanent mapping; IGD:2 routers refuse that, so callers should lease and renew.
    pub lease_seconds: u32,
}

/// The mapping to delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeletePortMappingRequest {
    pub protocol: PortProtocol,
    pub external_port: u32,
}

/// What the router granted for a mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortMappingLease {
    /// 0: a permanent mapping.
    pub lease_seconds: u32,
}

/// What a gateway can be asked, whatever protocol it speaks (UPnP here, NAT-PMP in `natpmp.rs`).
#[async_trait]
pub trait UpnpGatewayActions: Send + Sync {
    async fn external_ip(&self) -> anyhow::Result<String>;
    /// Answers with the lease the router actually granted: 0 means it only took a permanent mapping, which stays on
    /// the router if PlayOut never deletes it, so the caller should remember it for cleanup.
    async fn add_port_mapping(
        &self,
        request: PortMappingRequest,
    ) -> anyhow::Result<PortMappingLease>;
    async fn delete_port_mapping(&self, request: DeletePortMappingRequest) -> anyhow::Result<()>;
}

/// A router that can map ports: what it said about itself, and its actions. Errors the router itself answered with
/// are [`UpnpError`]s (`err.downcast_ref::<UpnpError>()`).
#[derive(Clone)]
pub struct UpnpGateway {
    /// The device description URL the router announced.
    pub location: String,
    /// The router's LAN address (the LOCATION host).
    pub host: String,
    pub service_type: String,
    pub control_url: String,
    pub friendly_name: Option<String>,
    pub actions: Arc<dyn UpnpGatewayActions>,
}

impl UpnpGateway {
    pub async fn external_ip(&self) -> anyhow::Result<String> {
        self.actions.external_ip().await
    }

    /// See [`UpnpGatewayActions::add_port_mapping`].
    pub async fn add_port_mapping(
        &self,
        request: PortMappingRequest,
    ) -> anyhow::Result<PortMappingLease> {
        self.actions.add_port_mapping(request).await
    }

    pub async fn delete_port_mapping(
        &self,
        request: DeletePortMappingRequest,
    ) -> anyhow::Result<()> {
        self.actions.delete_port_mapping(request).await
    }
}

impl fmt::Debug for UpnpGateway {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpnpGateway")
            .field("location", &self.location)
            .field("host", &self.host)
            .field("service_type", &self.service_type)
            .field("control_url", &self.control_url)
            .field("friendly_name", &self.friendly_name)
            .finish_non_exhaustive()
    }
}

#[async_trait]
pub trait UpnpClient: Send + Sync {
    /// Find a gateway that can map ports, or None when the network has none (or UPnP is turned off).
    async fn discover(&self, timeout_ms: Option<u64>) -> Option<UpnpGateway>;
}

/// A datagram and who sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Datagram {
    pub data: Vec<u8>,
    pub address: String,
    pub port: u16,
}

/// The parts of a UDP socket SSDP (and NAT-PMP) needs, so tests can pass a fake.
///
/// PORT-NOTE: dgram's callbacks became futures: `on('message')` and `on('error')` are what `recv` answers with, and
/// the callbacks of `bind` and `send` are their results.
#[async_trait]
pub trait UdpSocket: Send + Sync {
    /// Take a port (0: any free one) on a local address (None: all of them).
    async fn bind(&self, port: u16, address: Option<&str>) -> io::Result<()>;
    async fn send(&self, msg: &[u8], port: u16, address: &str) -> io::Result<()>;
    /// The next datagram. An error does not end the socket: it can be asked again. Dropping the future loses nothing.
    async fn recv(&self) -> io::Result<Datagram>;
    fn set_multicast_ttl(&self, _ttl: u32) -> io::Result<()> {
        Ok(())
    }
    fn set_multicast_interface(&self, _address: &str) -> io::Result<()> {
        Ok(())
    }
    /// Give the port back. Safe to call more than once.
    fn close(&self);
}

/// Makes an unbound UDP socket.
pub type UdpSocketFactory = Arc<dyn Fn() -> io::Result<Arc<dyn UdpSocket>> + Send + Sync>;

/// The real socket: an IPv4 one, made when it is bound.
///
/// PORT-NOTE: TS asked for `reuseAddr`, which does nothing for the free port this always binds to.
#[derive(Default)]
struct DgramSocket {
    socket: Mutex<Option<Arc<tokio::net::UdpSocket>>>,
}

impl DgramSocket {
    fn bound(&self) -> io::Result<Arc<tokio::net::UdpSocket>> {
        self.socket
            .lock()
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "the socket is not open"))
    }
}

fn ipv4(address: &str) -> io::Result<Ipv4Addr> {
    address
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "not an IPv4 address"))
}

#[async_trait]
impl UdpSocket for DgramSocket {
    async fn bind(&self, port: u16, address: Option<&str>) -> io::Result<()> {
        let address = match address {
            Some(address) => ipv4(address)?,
            None => Ipv4Addr::UNSPECIFIED,
        };
        let socket = tokio::net::UdpSocket::bind((address, port)).await?;
        *self.socket.lock() = Some(Arc::new(socket));
        Ok(())
    }

    async fn send(&self, msg: &[u8], port: u16, address: &str) -> io::Result<()> {
        let socket = self.bound()?;
        socket.send_to(msg, (ipv4(address)?, port)).await?;
        Ok(())
    }

    async fn recv(&self) -> io::Result<Datagram> {
        let socket = self.bound()?;
        // The largest datagram there is: Windows fails the read of one larger than the buffer.
        let mut buf = vec![0u8; 65_536];
        let (len, from) = socket.recv_from(&mut buf).await?;
        buf.truncate(len);
        Ok(Datagram {
            data: buf,
            address: from.ip().to_string(),
            port: from.port(),
        })
    }

    fn set_multicast_ttl(&self, ttl: u32) -> io::Result<()> {
        self.bound()?.set_multicast_ttl_v4(ttl)
    }

    fn set_multicast_interface(&self, address: &str) -> io::Result<()> {
        socket2::SockRef::from(&*self.bound()?).set_multicast_if_v4(&ipv4(address)?)
    }

    fn close(&self) {
        *self.socket.lock() = None;
    }
}

/// The default [`UdpSocketFactory`]: real IPv4 sockets.
pub fn default_udp_socket() -> UdpSocketFactory {
    Arc::new(|| Ok(Arc::new(DgramSocket::default()) as Arc<dyn UdpSocket>))
}

#[derive(Clone, Default)]
pub struct UpnpDeps {
    pub create_socket: Option<UdpSocketFactory>,
    pub fetch: Option<Fetch>,
    pub log: Option<Logger>,
    /// The address to search from; by default every local IPv4 address is used, so a VPN adapter cannot hide the LAN.
    pub local_address: Option<Arc<dyn Fn() -> anyhow::Result<String> + Send + Sync>>,
}

/// A UPnP error answer from the router (`code` is the UPnP error code, e.g. 718).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct UpnpError {
    pub message: String,
    pub code: Option<u64>,
    pub action: String,
}

impl UpnpError {
    pub fn new(message: impl Into<String>, code: Option<u64>, action: &str) -> Self {
        UpnpError {
            message: message.into(),
            code,
            action: action.to_string(),
        }
    }
}

/// The UPnP error code of a failed action, when the router gave one.
fn upnp_code(err: &anyhow::Error) -> Option<u64> {
    err.downcast_ref::<UpnpError>().and_then(|err| err.code)
}

/// Plain words for the UPnP errors a router gives back for port mappings.
fn error_text(code: u64) -> Option<&'static str> {
    Some(match code {
        401 => "the router does not support this action",
        402 => "the router rejected the request as invalid",
        501 => "the router could not complete the action",
        606 => "the router does not allow this (UPnP changes are restricted)",
        713 => "the mapping index is out of range",
        714 => "no such port mapping",
        715 => "the router does not accept a wildcard source address",
        716 => "the router does not accept a wildcard external port",
        718 => "the port is already forwarded to another device",
        724 => "the router requires the same internal and external port",
        725 => "the router only supports permanent mappings",
        726 => "the router requires a wildcard remote host",
        727 => "the router requires a wildcard external port",
        728 => "the router has no free port mappings left",
        729 => "the port conflicts with another forwarding mechanism on the router",
        732 => "the router does not accept a wildcard internal port",
        _ => return None,
    })
}

// ---------------------------------------------------------------------------------------------------------------------
// XML

/// What fast-xml-parser (attributes ignored, namespace prefixes removed, values kept as text and trimmed) made of an
/// element: its text when it holds no element, else its child elements.
#[derive(Debug, Clone, PartialEq)]
enum XmlValue {
    Text(String),
    Object(XmlObject),
}

/// Child elements by tag name, in document order; a name used more than once holds every one (an array in TS).
type XmlObject = IndexMap<String, Vec<XmlValue>>;

/// fast-xml-parser's `maxNestedTags`: deeper documents are refused.
const MAX_NESTED_TAGS: usize = 100;

struct OpenElement {
    name: String,
    text: String,
    children: XmlObject,
}

impl OpenElement {
    fn close(self) -> (String, XmlValue) {
        let value = if self.children.is_empty() {
            XmlValue::Text(js_trim(&self.text).to_string())
        } else {
            XmlValue::Object(self.children)
        };
        (self.name, value)
    }
}

/// A tag's name without its namespace prefix.
fn local_name(name: &[u8]) -> String {
    let name = String::from_utf8_lossy(name);
    match name.split_once(':') {
        Some((_, local)) => local.to_string(),
        None => name.into_owned(),
    }
}

/// The entities fast-xml-parser replaces by default, in its order (`&amp;` last); anything else stays as written.
fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    text.replace("&apos;", "'")
        .replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

/// Parse a document into its top-level elements. As lenient as fast-xml-parser was: closing tags are not matched by
/// name and elements still open at the end are closed there. A tag that is cut off, or a closing tag with nothing
/// open, is an error.
fn parse_xml(xml: &str) -> anyhow::Result<XmlObject> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().check_end_names = false;
    let mut root = XmlObject::new();
    let mut stack: Vec<OpenElement> = Vec::new();
    fn add(stack: &mut [OpenElement], root: &mut XmlObject, name: String, value: XmlValue) {
        let children = match stack.last_mut() {
            Some(parent) => &mut parent.children,
            None => root,
        };
        children.entry(name).or_default().push(value);
    }
    loop {
        match reader.read_event()? {
            Event::Start(start) => {
                if stack.len() >= MAX_NESTED_TAGS {
                    bail!("Maximum nested tags exceeded");
                }
                stack.push(OpenElement {
                    name: local_name(start.name().as_ref()),
                    text: String::new(),
                    children: XmlObject::new(),
                });
            }
            Event::Empty(empty) => {
                let name = local_name(empty.name().as_ref());
                add(&mut stack, &mut root, name, XmlValue::Text(String::new()));
            }
            Event::End(end) => {
                let Some(open) = stack.pop() else {
                    bail!(
                        "Closing tag '{}' has no opening tag.",
                        String::from_utf8_lossy(end.name().as_ref())
                    );
                };
                let (name, value) = open.close();
                add(&mut stack, &mut root, name, value);
            }
            Event::Text(text) => {
                if let Some(open) = stack.last_mut() {
                    open.text
                        .push_str(&decode_entities(&String::from_utf8_lossy(&text)));
                }
            }
            Event::CData(data) => {
                if let Some(open) = stack.last_mut() {
                    open.text.push_str(&String::from_utf8_lossy(&data));
                }
            }
            Event::Eof => break,
            // The declaration, comments, processing instructions and a DOCTYPE carry nothing a router needs to say.
            _ => {}
        }
    }
    while let Some(open) = stack.pop() {
        let (name, value) = open.close();
        add(&mut stack, &mut root, name, value);
    }
    Ok(root)
}

/// `object[key]` when it is one value (a repeated tag is an array in TS, which has none of the properties read).
fn single<'a>(object: &'a XmlObject, key: &str) -> Option<&'a XmlValue> {
    match object.get(key)?.as_slice() {
        [value] => Some(value),
        _ => None,
    }
}

/// `object[key]` when it is one element that holds elements.
fn child<'a>(object: &'a XmlObject, key: &str) -> Option<&'a XmlObject> {
    match single(object, key)? {
        XmlValue::Object(object) => Some(object),
        XmlValue::Text(_) => None,
    }
}

/// `asArray(object[key])`: every element of that name.
fn as_array<'a>(object: &'a XmlObject, key: &str) -> &'a [XmlValue] {
    object.get(key).map(Vec::as_slice).unwrap_or_default()
}

/// The trimmed text of `object[key]`; empty when it is missing, repeated or holds elements.
fn text<'a>(object: &'a XmlObject, key: &str) -> &'a str {
    match single(object, key) {
        Some(XmlValue::Text(text)) => js_trim(text),
        _ => "",
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// HTTP

/// What a [`Fetch`] is asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub url: String,
    /// Upper-case.
    pub method: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    /// fetch's `redirect: 'error'`: a redirect is a failed request. Otherwise the redirect itself is the answer
    /// (`redirect: 'manual'`); nothing here ever follows one.
    pub refuse_redirects: bool,
}

/// The answer to an [`HttpRequest`]; its body is still to be read (see [`read_capped`]).
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// None when there is none. Dropping it stops the transfer.
    pub body: Option<BoxStream<'static, anyhow::Result<Bytes>>>,
}

impl HttpResponse {
    /// `res.ok`: a 2xx status.
    pub fn ok(&self) -> bool {
        (200..=299).contains(&self.status)
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// The HTTP seam (`typeof fetch`). A call, or the body it answered with, is cancelled by dropping it.
pub type Fetch =
    Arc<dyn Fn(HttpRequest) -> BoxFuture<'static, anyhow::Result<HttpResponse>> + Send + Sync>;

static CLIENT: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        // The router is on this network. Node's fetch used no proxy either.
        .no_proxy()
        .build()
        .map_err(|err| err.to_string())
});

/// The real thing: one request through `reqwest`. As with fetch, the text of a failure is "fetch failed" and its
/// cause is the error's source.
fn default_fetch(request: HttpRequest) -> BoxFuture<'static, anyhow::Result<HttpResponse>> {
    async move {
        // fetch refuses these; reqwest would turn them into an Authorization header.
        if Url::parse(&request.url)
            .is_ok_and(|url| !url.username().is_empty() || url.password().is_some())
        {
            bail!(
                "Request cannot be constructed from a URL that includes credentials: {}",
                request.url
            );
        }
        let client = CLIENT
            .as_ref()
            .map_err(|err| anyhow!("the HTTP client could not start: {err}"))?;
        let mut builder = client
            .request(
                reqwest::Method::from_bytes(request.method.as_bytes())?,
                &request.url,
            )
            // What Node's fetch adds to every request.
            .header("accept-language", "*")
            .header("sec-fetch-mode", "cors")
            .header("user-agent", "node");
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let response = builder
            .send()
            .await
            .map_err(|err| anyhow::Error::from(err).context("fetch failed"))?;
        let status = response.status().as_u16();
        if request.refuse_redirects && matches!(status, 301 | 302 | 303 | 307 | 308) {
            return Err(anyhow!("unexpected redirect").context("fetch failed"));
        }
        let headers = response
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_string(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect();
        let body = response
            .bytes_stream()
            .map(|chunk| chunk.map_err(|err| anyhow::Error::from(err).context("terminated")))
            .boxed();
        Ok(HttpResponse {
            status,
            headers,
            body: Some(body),
        })
    }
    .boxed()
}

/// The body as text, refusing anything past `max` bytes while it streams in: reading it whole would buffer whatever a
/// hostile or broken LAN device sends until the timeout.
pub async fn read_capped(res: HttpResponse, max: usize) -> anyhow::Result<String> {
    let declared = res
        .header("content-length")
        .and_then(|value| js_trim(value).parse::<f64>().ok())
        .filter(|declared| declared.is_finite());
    if let Some(declared) = declared.filter(|declared| *declared > max as f64) {
        bail!("response too large ({declared} bytes)");
    }
    let Some(mut body) = res.body else {
        return Ok(String::new());
    };
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        if bytes.len().saturating_add(chunk.len()) > max {
            bail!("response too large (over {max} bytes)");
        }
        bytes.extend_from_slice(&chunk);
    }
    // TextDecoder leaves a leading byte order mark out.
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

/// Bounds a request, or the reading of its answer (`AbortSignal.timeout`, which covered both).
async fn before<T>(
    deadline: Instant,
    work: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    match timeout_at(deadline, work).await {
        Ok(result) => result,
        Err(_) => Err(TimedOut.into()),
    }
}

/// The DOMException 'TimeoutError' of an `AbortSignal.timeout`.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("The operation was aborted due to timeout")]
struct TimedOut;

/// `url.hostname`: empty when the URL has none.
fn hostname(url: &Url) -> &str {
    url.host_str().unwrap_or_default()
}

fn is_http(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

// ---------------------------------------------------------------------------------------------------------------------
// Local addresses

fn ipv4_to_int(ip: &str) -> Option<u32> {
    let mut n: u32 = 0;
    let mut parts = 0;
    for part in ip.split('.') {
        parts += 1;
        if parts > 4 || !(1..=3).contains(&part.len()) || !part.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let v: u8 = part.parse().ok()?;
        n = (n << 8) | u32::from(v);
    }
    (parts == 4).then_some(n)
}

/// 0 = RFC 1918 LAN, 1 = other routable, 2 = CGNAT/overlay VPNs (100.64/10), which rarely face the router.
fn address_rank(ip: &str) -> u8 {
    let [a, b, _, _] = ipv4_to_int(ip).unwrap_or(0).to_be_bytes();
    match (a, b) {
        (10, _) | (172, 16..=31) | (192, 168) => 0,
        (100, 64..=127) => 2,
        _ => 1,
    }
}

fn ipv4_entries(interfaces: &NetworkInterfaces) -> Vec<&NetworkInterfaceInfo> {
    interfaces
        .values()
        .flatten()
        .filter(|info| {
            info.family == NetworkInterfaceFamily::IPv4
                && !info.internal
                // APIPA addresses mean the adapter got no DHCP lease: no router behind it.
                && !info.address.starts_with("169.254.")
        })
        .collect()
}

/// This PC's non-internal IPv4 addresses, LAN (private) ranges first. `interfaces` defaults to this PC's.
pub fn local_ipv4_addresses(interfaces: Option<&NetworkInterfaces>) -> Vec<String> {
    let own;
    let interfaces = match interfaces {
        Some(interfaces) => interfaces,
        None => {
            own = network_interfaces();
            &own
        }
    };
    let seen: IndexSet<&str> = ipv4_entries(interfaces)
        .into_iter()
        .map(|info| info.address.as_str())
        .collect();
    let mut addresses: Vec<String> = seen.into_iter().map(str::to_string).collect();
    // The sort is stable, so adapters keep the system order within a rank.
    addresses.sort_by_key(|address| address_rank(address));
    addresses
}

/// The local address on the gateway's subnet: the one the router can forward to. Falls back to the address sharing
/// the longest prefix with the gateway, then to the first LAN address; None when this PC has no IPv4 address at all.
/// `interfaces` defaults to this PC's.
pub fn pick_internal_client(
    gateway_host: &str,
    interfaces: Option<&NetworkInterfaces>,
) -> Option<String> {
    let own;
    let interfaces = match interfaces {
        Some(interfaces) => interfaces,
        None => {
            own = network_interfaces();
            &own
        }
    };
    let entries = ipv4_entries(interfaces);
    if entries.is_empty() {
        return None;
    }
    let Some(gateway) = ipv4_to_int(gateway_host) else {
        return local_ipv4_addresses(Some(interfaces)).into_iter().next();
    };
    for info in &entries {
        let (Some(addr), Some(mask)) = (ipv4_to_int(&info.address), ipv4_to_int(&info.netmask))
        else {
            continue;
        };
        if mask != 0 && addr & mask == gateway & mask {
            return Some(info.address.clone());
        }
    }
    let mut best: Option<(&str, u32)> = None;
    for info in &entries {
        let Some(addr) = ipv4_to_int(&info.address) else {
            continue;
        };
        let bits = (addr ^ gateway).leading_zeros();
        let better = match best {
            None => true,
            Some((best, best_bits)) => {
                bits > best_bits
                    || (bits == best_bits && address_rank(&info.address) < address_rank(best))
            }
        };
        if better {
            best = Some((&info.address, bits));
        }
    }
    best.map(|(address, _)| address.to_string())
}

// ---------------------------------------------------------------------------------------------------------------------
// SSDP

pub fn search_message(target: &str) -> Vec<u8> {
    [
        "M-SEARCH * HTTP/1.1",
        &format!("HOST: {SSDP_ADDRESS}:{SSDP_PORT}"),
        "MAN: \"ssdp:discover\"",
        "MX: 2",
        &format!("ST: {target}"),
        "",
        "",
    ]
    .join("\r\n")
    .into_bytes()
}

/// A usable SSDP answer: where the device describes itself, and what it answered for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsdpResponse {
    pub location: String,
    pub st: String,
}

/// The LOCATION of an SSDP answer, or None when the datagram is not a usable answer.
pub fn parse_ssdp_response(text: &str) -> Option<SsdpResponse> {
    // Lines end in LF or CRLF; what is read of them is trimmed.
    let mut lines = text.split('\n');
    let status = lines.next()?.as_bytes();
    let is_ok = status.len() >= 12
        && status[..7].eq_ignore_ascii_case(b"HTTP/1.")
        && matches!(status[7], b'0' | b'1')
        && &status[8..12] == b" 200";
    if !is_ok {
        return None;
    }
    let mut headers: IndexMap<String, &str> = IndexMap::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':').filter(|(name, _)| !name.is_empty()) else {
            continue;
        };
        headers.insert(js_trim(name).to_lowercase(), js_trim(value));
    }
    let location = headers.get("location").filter(|l| !l.is_empty())?;
    if !Url::parse(location).is_ok_and(|url| is_http(&url)) {
        return None;
    }
    Some(SsdpResponse {
        location: location.to_string(),
        st: headers.get("st").copied().unwrap_or_default().to_string(),
    })
}

// ---------------------------------------------------------------------------------------------------------------------
// Device description

/// A WAN connection service a device description names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceCandidate {
    pub service_type: String,
    pub control_url: String,
    pub friendly_name: Option<String>,
}

fn service_rank(service_type: &str) -> Option<usize> {
    WAN_SERVICES.iter().position(|s| *s == service_type)
}

/// Every WAN connection service in the description, best type first, with controlURL resolved against URLBase (or the
/// LOCATION when there is none, as UPnP 1.1 requires). A control URL on another host than the LOCATION is dropped: a
/// real router serves both itself, and following one elsewhere would let any LAN device aim our SOAP requests (which
/// carry this PC's address) at localhost or the internet.
///
/// Fails when the description is XML the parser cannot follow.
pub fn find_wan_services(xml: &str, location: &str) -> anyhow::Result<Vec<ServiceCandidate>> {
    let Ok(location_url) = Url::parse(location) else {
        return Ok(Vec::new());
    };
    let doc = parse_xml(xml)?;
    let Some(root) = child(&doc, "root") else {
        return Ok(Vec::new());
    };
    let base = match text(root, "URLBase") {
        "" => location,
        base => base,
    };
    let search = ServiceSearch {
        location_host: hostname(&location_url),
        // One that does not parse resolves nothing.
        base: Url::parse(base).ok(),
    };
    let mut found = Vec::new();
    for device in as_array(root, "device") {
        search.visit(device, 0, None, &mut found);
    }
    found.sort_by_key(|service| service_rank(&service.service_type));
    Ok(found)
}

struct ServiceSearch<'a> {
    location_host: &'a str,
    base: Option<Url>,
}

impl ServiceSearch<'_> {
    fn visit(
        &self,
        node: &XmlValue,
        depth: u32,
        root_name: Option<&str>,
        found: &mut Vec<ServiceCandidate>,
    ) {
        let XmlValue::Object(node) = node else {
            return;
        };
        if depth > 8 {
            return;
        }
        // The router's own name is on the root device; embedded WAN devices carry generic ones.
        let friendly_name =
            root_name.or_else(|| Some(text(node, "friendlyName")).filter(|name| !name.is_empty()));
        let services = child(node, "serviceList").map_or(&[][..], |list| as_array(list, "service"));
        for service in services {
            let XmlValue::Object(service) = service else {
                continue;
            };
            let service_type = text(service, "serviceType");
            let control = text(service, "controlURL");
            if control.is_empty() || service_rank(service_type).is_none() {
                continue;
            }
            // A controlURL that does not resolve cannot be called.
            let Some(url) = self.base.as_ref().and_then(|base| base.join(control).ok()) else {
                continue;
            };
            if !is_http(&url) || hostname(&url) != self.location_host {
                continue;
            }
            found.push(ServiceCandidate {
                service_type: service_type.to_string(),
                control_url: url.to_string(),
                friendly_name: friendly_name.map(str::to_string),
            });
        }
        let devices = child(node, "deviceList").map_or(&[][..], |list| as_array(list, "device"));
        for device in devices {
            self.visit(device, depth + 1, friendly_name, found);
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// SOAP

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub fn soap_envelope(service_type: &str, action: &str, args: &[(&str, String)]) -> String {
    let body: String = args
        .iter()
        .map(|(k, v)| format!("<{k}>{}</{k}>", escape_xml(v)))
        .collect();
    format!(
        concat!(
            r#"<?xml version="1.0"?>"#,
            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" "#,
            r#"s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">"#,
            r#"<s:Body><u:{action} xmlns:u="{service_type}">{body}</u:{action}></s:Body>"#,
            r#"</s:Envelope>"#
        ),
        action = action,
        service_type = escape_xml(service_type),
        body = body,
    )
}

/// The UPnPError inside a SOAP fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoapFault {
    pub code: Option<u64>,
    pub description: String,
}

/// The UPnPError inside a SOAP fault, if the body is one.
pub fn parse_soap_fault(xml: &str) -> Option<SoapFault> {
    let doc = parse_xml(xml).ok()?;
    let body = child(child(&doc, "Envelope")?, "Body")?;
    let empty = XmlObject::new();
    let fault = match body.get("Fault")?.as_slice() {
        // An empty element is no fault at all; one that holds only text, or a repeated one, is a fault that says
        // nothing.
        [XmlValue::Text(text)] if text.is_empty() => return None,
        [XmlValue::Object(fault)] => fault,
        _ => &empty,
    };
    let upnp = child(fault, "detail")
        .and_then(|detail| child(detail, "UPnPError"))
        .unwrap_or(&empty);
    let raw = text(upnp, "errorCode");
    let code = raw
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| raw.parse().ok())
        .flatten();
    let description = match text(upnp, "errorDescription") {
        "" => text(fault, "faultstring"),
        description => description,
    };
    Some(SoapFault {
        code,
        description: description.to_string(),
    })
}

fn valid_port(port: u32) -> bool {
    (1..=65_535).contains(&port)
}

/// The UPnP side of [`UpnpGatewayActions`]: SOAP calls to one service's control URL.
struct SoapGateway {
    service_type: String,
    control_url: String,
    http: Fetch,
    log: Option<Logger>,
}

impl SoapGateway {
    /// Run an action; answers with the elements of its response.
    async fn call(&self, action: &str, args: &[(&str, String)]) -> anyhow::Result<XmlObject> {
        let deadline = Instant::now() + Duration::from_millis(SOAP_TIMEOUT_MS);
        let request = HttpRequest {
            url: self.control_url.clone(),
            method: "POST",
            headers: vec![
                (
                    "Content-Type".to_string(),
                    "text/xml; charset=\"utf-8\"".to_string(),
                ),
                (
                    "SOAPAction".to_string(),
                    format!("\"{}#{action}\"", self.service_type),
                ),
            ],
            body: Some(soap_envelope(&self.service_type, action, args)),
            // A redirect could carry the request (and this PC's address) to another host.
            refuse_redirects: true,
        };
        let res = before(deadline, (self.http)(request))
            .await
            .map_err(|err| {
                let reason = if err.is::<TimedOut>() {
                    "timed out".to_string()
                } else {
                    err.to_string()
                };
                UpnpError::new(
                    format!("UPnP {action}: the router did not answer ({reason})"),
                    None,
                    action,
                )
            })?;
        let (ok, status) = (res.ok(), res.status);
        let body = match before(deadline, read_capped(res, MAX_SOAP_BYTES)).await {
            Ok(body) => body,
            Err(err) if ok => {
                return Err(UpnpError::new(
                    format!("UPnP {action}: unreadable answer ({err})"),
                    None,
                    action,
                )
                .into());
            }
            // A failed action is reported by its HTTP status below even when the fault body is unusable.
            Err(_) => String::new(),
        };
        if !ok {
            let fault = parse_soap_fault(&body);
            let code = fault.as_ref().and_then(|fault| fault.code);
            let detail = match code.and_then(error_text) {
                Some(known) => known.to_string(),
                None => fault
                    .map(|fault| fault.description)
                    .filter(|description| !description.is_empty())
                    .unwrap_or_else(|| format!("HTTP {status}")),
            };
            let suffix = code.map_or_else(String::new, |code| format!(" (error {code})"));
            return Err(UpnpError::new(
                format!("UPnP {action} failed: {detail}{suffix}"),
                code,
                action,
            )
            .into());
        }
        let doc = parse_xml(&body)?;
        Ok(child(&doc, "Envelope")
            .and_then(|envelope| child(envelope, "Body"))
            .and_then(|body| child(body, &format!("{action}Response")))
            .cloned()
            .unwrap_or_default())
    }
}

#[async_trait]
impl UpnpGatewayActions for SoapGateway {
    async fn external_ip(&self) -> anyhow::Result<String> {
        let res = self.call("GetExternalIPAddress", &[]).await?;
        let ip = text(&res, "NewExternalIPAddress");
        // Disconnected WAN links answer with an empty string or 0.0.0.0 rather than an error.
        if ip == "0.0.0.0" || ipv4_to_int(ip).is_none() {
            return Err(UpnpError::new(
                "UPnP: the router has no external address",
                None,
                "GetExternalIPAddress",
            )
            .into());
        }
        Ok(ip.to_string())
    }

    async fn add_port_mapping(
        &self,
        request: PortMappingRequest,
    ) -> anyhow::Result<PortMappingLease> {
        if !valid_port(request.external_port) || !valid_port(request.internal_port) {
            bail!(
                "Invalid port for a UPnP mapping: {}/{}",
                request.external_port,
                request.internal_port
            );
        }
        // Routers cut descriptions anywhere past ~64 chars; keep it short and plain.
        let description: Vec<u16> = request.description.encode_utf16().take(64).collect();
        let description = String::from_utf16_lossy(&description);
        let args = |lease_seconds: u32| {
            [
                ("NewRemoteHost", String::new()),
                ("NewExternalPort", request.external_port.to_string()),
                ("NewProtocol", request.protocol.to_string()),
                ("NewInternalPort", request.internal_port.to_string()),
                ("NewInternalClient", request.internal_client.clone()),
                ("NewEnabled", "1".to_string()),
                ("NewPortMappingDescription", description.clone()),
                ("NewLeaseDuration", lease_seconds.to_string()),
            ]
        };
        let lease_seconds = request.lease_seconds;
        match self.call("AddPortMapping", &args(lease_seconds)).await {
            Ok(_) => Ok(PortMappingLease { lease_seconds }),
            // Older routers only take permanent mappings: retry once that way rather than give up, and say so, because
            // such a mapping stays on the router if PlayOut never gets to delete it.
            Err(err) if upnp_code(&err) == Some(725) && lease_seconds != 0 => {
                if let Some(log) = &self.log {
                    log.warn(format!(
                        "UPnP: router only allows permanent mappings, mapping {} {} without a lease",
                        request.protocol, request.external_port
                    ));
                }
                self.call("AddPortMapping", &args(0)).await?;
                Ok(PortMappingLease { lease_seconds: 0 })
            }
            Err(err) => Err(err),
        }
    }

    async fn delete_port_mapping(&self, request: DeletePortMappingRequest) -> anyhow::Result<()> {
        let args = [
            ("NewRemoteHost", String::new()),
            ("NewExternalPort", request.external_port.to_string()),
            ("NewProtocol", request.protocol.to_string()),
        ];
        match self.call("DeletePortMapping", &args).await {
            Ok(_) => Ok(()),
            // Already gone (lease ran out, router rebooted): that is what we wanted.
            Err(err) if upnp_code(&err) == Some(714) => Ok(()),
            Err(err) => Err(err),
        }
    }
}

fn create_gateway(
    location: &str,
    service: ServiceCandidate,
    http: Fetch,
    log: Option<Logger>,
) -> UpnpGateway {
    UpnpGateway {
        location: location.to_string(),
        host: Url::parse(location)
            .map(|url| hostname(&url).to_string())
            .unwrap_or_default(),
        service_type: service.service_type.clone(),
        control_url: service.control_url.clone(),
        friendly_name: service.friendly_name,
        actions: Arc::new(SoapGateway {
            service_type: service.service_type,
            control_url: service.control_url,
            http,
            log,
        }),
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Client

struct SsdpClient {
    make_socket: UdpSocketFactory,
    http: Fetch,
    log: Option<Logger>,
    local_address: Option<Arc<dyn Fn() -> anyhow::Result<String> + Send + Sync>>,
}

pub fn create_upnp_client(deps: UpnpDeps) -> Arc<dyn UpnpClient> {
    Arc::new(SsdpClient {
        make_socket: deps.create_socket.unwrap_or_else(default_udp_socket),
        http: deps.fetch.unwrap_or_else(|| Arc::new(default_fetch)),
        log: deps.log,
        local_address: deps.local_address,
    })
}

/// Closes the search's sockets when the search ends, however it ends.
struct OpenSockets(Vec<Arc<dyn UdpSocket>>);

impl OpenSockets {
    fn close(&mut self) {
        for socket in self.0.drain(..) {
            socket.close();
        }
    }
}

impl Drop for OpenSockets {
    fn drop(&mut self) {
        self.close();
    }
}

impl SsdpClient {
    fn debug(&self, message: impl fmt::Display) {
        if let Some(log) = &self.log {
            log.debug(message);
        }
    }

    /// The candidates of one LOCATION, or none when it is not an IGD (printers and TVs answer M-SEARCH too).
    async fn describe(&self, location: &str) -> Vec<ServiceCandidate> {
        let deadline = Instant::now() + Duration::from_millis(DESCRIPTION_TIMEOUT_MS);
        let read = async {
            let res = (self.http)(HttpRequest {
                url: location.to_string(),
                method: "GET",
                headers: Vec::new(),
                body: None,
                // A redirect could bounce the request to a host the answer did not come from.
                refuse_redirects: true,
            })
            .await?;
            if !res.ok() {
                return Ok(Vec::new());
            }
            let xml = read_capped(res, MAX_DESCRIPTION_BYTES).await?;
            find_wan_services(&xml, location)
        };
        match before(deadline, read).await {
            Ok(candidates) => candidates,
            Err(err) => {
                self.debug(format_args!("UPnP: could not read {location}: {err}"));
                Vec::new()
            }
        }
    }

    /// The first candidate that reports an external address; None without candidates. Routers with both an IP and a
    /// PPP connection service often have only one of them connected; when none answers, the best-ranked one is still
    /// returned so mapping can be tried (a few routers refuse GetExternalIPAddress but map ports fine).
    async fn choose(
        &self,
        location: &str,
        candidates: Vec<ServiceCandidate>,
    ) -> Option<UpnpGateway> {
        let gateways: Vec<UpnpGateway> = candidates
            .into_iter()
            .map(|c| create_gateway(location, c, self.http.clone(), self.log.clone()))
            .collect();
        if gateways.len() > 1 {
            for gateway in &gateways {
                if gateway.external_ip().await.is_ok() {
                    return Some(gateway.clone());
                }
                // Try the next connection service.
            }
        }
        gateways.into_iter().next()
    }

    async fn send_search(&self, socket: &dyn UdpSocket) {
        for target in SEARCH_TARGETS {
            if let Err(err) = socket
                .send(&search_message(target), SSDP_PORT, SSDP_ADDRESS)
                .await
            {
                self.debug(format_args!("UPnP: M-SEARCH send failed: {err}"));
            }
        }
    }

    /// Search from one local address and pass on what comes back, until dropped.
    async fn search_from(
        &self,
        socket: Arc<dyn UdpSocket>,
        address: Option<String>,
        ask_again_after: Duration,
        answers: tokio::sync::mpsc::UnboundedSender<Datagram>,
    ) {
        let name = address.as_deref().unwrap_or("any");
        if let Err(err) = socket.bind(0, address.as_deref()).await {
            self.debug(format_args!("UPnP: could not bind to {name}: {err}"));
            return;
        }
        // The defaults are fine when these fail.
        if socket.set_multicast_ttl(4).is_ok() {
            if let Some(address) = &address {
                let _ = socket.set_multicast_interface(address);
            }
        }
        let ask = async {
            self.send_search(&*socket).await;
            // SSDP is UDP and routers drop the odd datagram: ask once more before giving up.
            sleep(ask_again_after).await;
            self.send_search(&*socket).await;
        };
        let listen = async {
            loop {
                match socket.recv().await {
                    Ok(datagram) => {
                        let _ = answers.send(datagram);
                    }
                    Err(err) => {
                        self.debug(format_args!("UPnP: socket error on {name}: {err}"));
                        // One that keeps failing must not spin.
                        sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        };
        futures::join!(ask, listen);
    }

    /// The LOCATION to read for a datagram, unless it is no usable answer or one seen before.
    fn new_location(&self, datagram: &Datagram, seen: &mut HashSet<String>) -> Option<String> {
        let answer = parse_ssdp_response(&String::from_utf8_lossy(&datagram.data))?;
        if seen.contains(&answer.location) {
            return None;
        }
        // A router describes itself; a LOCATION on another host (localhost, the internet) is a spoofed or confused
        // answer, and fetching it would let anything that can reach this port steer our requests.
        let url = Url::parse(&answer.location).ok()?;
        if hostname(&url) != datagram.address {
            self.debug(format_args!(
                "UPnP: ignoring {} announced by {}",
                answer.location, datagram.address
            ));
            return None;
        }
        seen.insert(answer.location.clone());
        Some(answer.location)
    }

    async fn search(&self, timeout_ms: u64) -> Option<UpnpGateway> {
        // One socket per local address: Windows sends multicast out of a single adapter otherwise, and with a VPN or
        // Hyper-V switch present that is often not the one facing the router.
        let mut addresses: Vec<Option<String>> = match &self.local_address {
            Some(local_address) => local_address().ok().into_iter().map(Some).collect(),
            None => local_ipv4_addresses(None).into_iter().map(Some).collect(),
        };
        if addresses.is_empty() {
            addresses.push(None);
        }

        let mut sockets = OpenSockets(Vec::new());
        let (answers, mut answered) = tokio::sync::mpsc::unbounded_channel();
        let ask_again_after = Duration::from_millis((timeout_ms / 3).min(1000));
        let mut searches = FuturesUnordered::new();
        for address in addresses.into_iter().take(8) {
            let socket = match (self.make_socket)() {
                Ok(socket) => socket,
                Err(err) => {
                    if let Some(log) = &self.log {
                        log.warn(format!("UPnP: could not open a UDP socket: {err}"));
                    }
                    continue;
                }
            };
            sockets.0.push(socket.clone());
            searches.push(self.search_from(socket, address, ask_again_after, answers.clone()));
        }
        if sockets.0.is_empty() {
            return None;
        }

        let time_up = sleep(Duration::from_millis(timeout_ms));
        tokio::pin!(time_up);
        let mut searching = true;
        let mut seen: HashSet<String> = HashSet::new();
        let mut described = FuturesUnordered::new();
        while searching || !described.is_empty() {
            tokio::select! {
                Some(datagram) = answered.recv(), if searching => {
                    if let Some(location) = self.new_location(&datagram, &mut seen) {
                        described.push(async move {
                            let candidates = self.describe(&location).await;
                            self.choose(&location, candidates).await
                        });
                    }
                }
                // One that ends could not bind; the others go on.
                Some(()) = searches.next(), if searching => {}
                Some(gateway) = described.next() => {
                    if gateway.is_some() {
                        return gateway;
                    }
                }
                () = &mut time_up, if searching => {
                    // Stop listening; descriptions already being fetched may still produce the gateway.
                    searching = false;
                    searches.clear();
                    sockets.close();
                }
            }
        }
        None
    }
}

#[async_trait]
impl UpnpClient for SsdpClient {
    async fn discover(&self, timeout_ms: Option<u64>) -> Option<UpnpGateway> {
        let gateway = self
            .search(timeout_ms.unwrap_or(DEFAULT_DISCOVER_TIMEOUT_MS))
            .await;
        if let Some(log) = &self.log {
            match &gateway {
                Some(gateway) => log.info(format!(
                    "UPnP: gateway {} ({})",
                    gateway.friendly_name.as_ref().unwrap_or(&gateway.host),
                    gateway.service_type
                )),
                None => log.info("UPnP: no gateway found"),
            }
        }
        gateway
    }
}
