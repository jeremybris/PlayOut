//! Finding PlayOut hosts on the local network: the client broadcasts a short UDP datagram on the host port + 1 and
//! every host with the host service on answers with who it is. Only the local network: the router's port forwarding
//! maps the TCP port, never this one. The answer carries nothing secret (the fingerprint is public; pairing still
//! needs the PIN), and answers are rate-limited so a host cannot be used to bounce traffic at someone else.

use std::io;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::logger::Logger;

pub const DISCOVER_MESSAGE: &str = "PLAYOUT-DISCOVER 1";
const MAX_ANSWERS_PER_SECOND: u32 = 20;
/// The largest datagram there is: a smaller buffer would make Windows fail the read of a larger one.
const MAX_DATAGRAM: usize = 65_536;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryInfo {
    pub id: String,
    pub name: String,
    /// The host service's TCP port.
    pub port: u16,
    pub fingerprint: String,
}

/// A `DiscoveryInfo` and where it came from.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FoundHost {
    pub id: String,
    pub name: String,
    /// The host service's TCP port.
    pub port: u16,
    pub fingerprint: String,
    pub address: String,
}

/// Makes a UDP (IPv4) socket bound to a port on every address (0: any free port).
pub type SocketFactory = Arc<dyn Fn(u16) -> io::Result<UdpSocket> + Send + Sync>;

fn default_socket() -> SocketFactory {
    Arc::new(|port| {
        let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))?;
        socket.set_nonblocking(true)?;
        UdpSocket::from_std(socket)
    })
}

/// Windows reports "port unreachable" for an earlier send as a failed receive: nothing is wrong with the socket.
fn is_send_echo(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::ConnectionReset
}

#[derive(Clone)]
pub struct DiscoveryResponderDeps {
    /// UDP port to answer on (the host port + 1).
    pub port: u16,
    pub info: Arc<dyn Fn() -> DiscoveryInfo + Send + Sync>,
    pub log: Option<Logger>,
    pub create_socket: Option<SocketFactory>,
    /// The clock (epoch milliseconds). Default: the system's.
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

#[async_trait]
pub trait DiscoveryResponder: Send + Sync {
    /// Fails when the port cannot be taken.
    async fn start(&self) -> anyhow::Result<()>;
    async fn stop(&self);
}

struct Running {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

struct UdpResponder {
    deps: DiscoveryResponderDeps,
    running: Mutex<Option<Running>>,
}

pub fn create_discovery_responder(deps: DiscoveryResponderDeps) -> Arc<dyn DiscoveryResponder> {
    Arc::new(UdpResponder {
        deps,
        running: Mutex::new(None),
    })
}

async fn respond(deps: DiscoveryResponderDeps, socket: UdpSocket) {
    let now = deps
        .now
        .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis()));
    let mut buf = vec![0u8; MAX_DATAGRAM];
    let mut window_start = 0i64;
    let mut answered = 0u32;
    loop {
        let (len, from) = match socket.recv_from(&mut buf).await {
            Ok(received) => received,
            Err(err) if is_send_echo(&err) => continue,
            Err(err) => {
                if let Some(log) = &deps.log {
                    log.warn_with("discovery socket error:", &err);
                }
                // One that keeps failing must not spin.
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        if len > 64 || String::from_utf8_lossy(&buf[..len]).trim() != DISCOVER_MESSAGE {
            continue;
        }
        let t = now();
        if t - window_start >= 1000 {
            window_start = t;
            answered = 0;
        }
        answered = answered.saturating_add(1);
        if answered > MAX_ANSWERS_PER_SECOND {
            continue;
        }
        let DiscoveryInfo {
            id,
            name,
            port,
            fingerprint,
        } = (deps.info)();
        let answer = json!({
            "playout": 1,
            "id": id,
            "name": name,
            "port": port,
            "fingerprint": fingerprint,
        })
        .to_string();
        if let Err(err) = socket.send_to(answer.as_bytes(), from).await {
            if let Some(log) = &deps.log {
                log.debug(format!("discovery answer to {} failed: {err}", from.ip()));
            }
        }
    }
}

#[async_trait]
impl DiscoveryResponder for UdpResponder {
    async fn start(&self) -> anyhow::Result<()> {
        let mut running = self.running.lock();
        if running.is_some() {
            return Ok(());
        }
        let make = self
            .deps
            .create_socket
            .clone()
            .unwrap_or_else(default_socket);
        let socket = make(self.deps.port)?;
        let stop = CancellationToken::new();
        let task = tokio::spawn({
            let (deps, stop) = (self.deps.clone(), stop.clone());
            async move {
                tokio::select! {
                    () = stop.cancelled() => {}
                    () = respond(deps, socket) => {}
                }
            }
        });
        *running = Some(Running { stop, task });
        Ok(())
    }

    async fn stop(&self) {
        let running = self.running.lock().take();
        if let Some(running) = running {
            running.stop.cancel();
            // The port is free once the task has dropped its socket.
            let _ = running.task.await;
        }
    }
}

impl Drop for UdpResponder {
    fn drop(&mut self) {
        if let Some(running) = self.running.lock().take() {
            running.stop.cancel();
        }
    }
}

#[derive(Clone, Default)]
pub struct DiscoverOptions {
    /// UDP port the hosts answer on (the host port + 1).
    pub port: u16,
    /// Default 2500.
    pub timeout_ms: Option<u64>,
    /// Where to send the question; defaults to 255.255.255.255 and each interface's broadcast address.
    pub targets: Option<Vec<String>>,
    pub create_socket: Option<SocketFactory>,
    pub log: Option<Logger>,
}

/// Ask the local network for PlayOut hosts; answers every distinct host that answered within the time.
pub async fn discover_hosts(options: DiscoverOptions) -> Vec<FoundHost> {
    let make = options.create_socket.unwrap_or_else(default_socket);
    let targets: IndexSet<String> = match options.targets {
        Some(targets) => targets.into_iter().collect(),
        None => std::iter::once("255.255.255.255".to_string())
            .chain(broadcast_addresses(None))
            .collect(),
    };
    let log = options.log;
    let failed = |err: &io::Error| {
        if let Some(log) = &log {
            log.warn_with("host discovery failed:", err);
        }
    };
    let socket = match make(0) {
        Ok(socket) => socket,
        Err(err) => {
            failed(&err);
            return Vec::new();
        }
    };
    // Not on every platform/address; unicast targets still work.
    let _ = socket.set_broadcast(true);

    let mut found: IndexMap<String, FoundHost> = IndexMap::new();
    let ask = async {
        for target in &targets {
            let sent = socket
                .send_to(DISCOVER_MESSAGE.as_bytes(), (target.as_str(), options.port))
                .await;
            if let (Err(err), Some(log)) = (sent, &log) {
                log.debug(format!("discovery to {target} failed: {err}"));
            }
        }
    };
    let listen = async {
        let mut buf = vec![0u8; MAX_DATAGRAM];
        loop {
            match socket.recv_from(&mut buf).await {
                Ok((len, from)) => {
                    if let Some(host) = parse_answer(&buf[..len], &from.ip().to_string()) {
                        found.entry(host.id.clone()).or_insert(host);
                    }
                }
                Err(err) if is_send_echo(&err) => {}
                Err(err) => {
                    failed(&err);
                    return;
                }
            }
        }
    };
    let timeout = Duration::from_millis(options.timeout_ms.unwrap_or(2500));
    let _ = tokio::time::timeout(timeout, async {
        tokio::pin!(listen);
        // Answers are read while the question still goes out; a socket that failed ends both.
        tokio::select! {
            () = &mut listen => {}
            () = async { ask.await; std::future::pending::<()>().await } => {}
        }
    })
    .await;
    found.into_values().collect()
}

fn parse_answer(msg: &[u8], address: &str) -> Option<FoundHost> {
    if msg.len() > 4096 {
        return None;
    }
    let v: Value = serde_json::from_str(&String::from_utf8_lossy(msg)).ok()?;
    if v.get("playout")?.as_f64() != Some(1.0) {
        return None;
    }
    let utf16_len = |text: &str| text.encode_utf16().count();
    let id = v.get("id")?.as_str()?;
    if id.is_empty() || utf16_len(id) > 128 {
        return None;
    }
    let name = v
        .get("name")?
        .as_str()
        .filter(|name| utf16_len(name) <= 128)?;
    let port = v
        .get("port")?
        .as_f64()
        .filter(|port| port.fract() == 0.0 && (1.0..=65_535.0).contains(port))?;
    let fingerprint = v
        .get("fingerprint")?
        .as_str()
        .filter(|f| f.len() == 64 && f.bytes().all(|b| b.is_ascii_hexdigit()))?;
    Some(FoundHost {
        id: id.to_string(),
        name: name.to_string(),
        port: port as u16,
        fingerprint: fingerprint.to_lowercase(),
        address: address.to_string(),
    })
}

/// `NetworkInterfaceInfo.family`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NetworkInterfaceFamily {
    IPv4,
    IPv6,
}

/// Node's `os.NetworkInterfaceInfo`: one address of a network interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkInterfaceInfo {
    pub address: String,
    pub netmask: String,
    pub family: NetworkInterfaceFamily,
    /// Like `00:1a:2b:3c:4d:5e`; zeros when it has none.
    pub mac: String,
    /// The loopback interface.
    pub internal: bool,
    /// The address with its prefix length (`192.168.1.20/24`).
    pub cidr: Option<String>,
}

/// An interface's name -> its addresses.
pub type NetworkInterfaces = IndexMap<String, Vec<NetworkInterfaceInfo>>;

/// The directed broadcast address of each non-internal IPv4 interface (e.g. 192.168.1.255 for a /24). `interfaces`
/// defaults to this PC's (network_interfaces).
pub fn broadcast_addresses(interfaces: Option<&NetworkInterfaces>) -> Vec<String> {
    let own;
    let interfaces = match interfaces {
        Some(interfaces) => interfaces,
        None => {
            own = network_interfaces();
            &own
        }
    };
    let mut out: IndexSet<String> = IndexSet::new();
    for ni in interfaces.values().flatten() {
        if ni.family != NetworkInterfaceFamily::IPv4 || ni.internal {
            continue;
        }
        let (Ok(address), Ok(mask)) = (
            ni.address.parse::<Ipv4Addr>().map(u32::from),
            ni.netmask.parse::<Ipv4Addr>().map(u32::from),
        ) else {
            continue;
        };
        if mask != u32::MAX {
            out.insert(Ipv4Addr::from(address | !mask).to_string());
        }
    }
    out.into_iter().collect()
}

/// Node's `os.networkInterfaces()`: the addresses of every interface that is up; empty when the system does not say.
pub fn network_interfaces() -> NetworkInterfaces {
    let mut out = NetworkInterfaces::new();
    for (name, info) in os_interfaces::list() {
        out.entry(name).or_default().push(info);
    }
    out
}

/// The system calls behind network_interfaces (what libuv's `uv_interface_addresses` asks).
#[cfg(any(windows, unix))]
mod os_interfaces {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use super::{NetworkInterfaceFamily, NetworkInterfaceInfo};

    fn mac_text(bytes: &[u8]) -> String {
        let mut mac = [0u8; 6];
        for (to, from) in mac.iter_mut().zip(bytes) {
            *to = *from;
        }
        mac.map(|b| format!("{b:02x}")).join(":")
    }

    fn info(address: IpAddr, prefix: u32, mac: &[u8], internal: bool) -> NetworkInterfaceInfo {
        let (family, netmask) = match address {
            IpAddr::V4(_) => {
                let mask = u32::MAX.checked_shl(32 - prefix.min(32)).unwrap_or(0);
                (
                    NetworkInterfaceFamily::IPv4,
                    Ipv4Addr::from(mask).to_string(),
                )
            }
            IpAddr::V6(_) => {
                let mask = u128::MAX.checked_shl(128 - prefix.min(128)).unwrap_or(0);
                (
                    NetworkInterfaceFamily::IPv6,
                    Ipv6Addr::from(mask).to_string(),
                )
            }
        };
        NetworkInterfaceInfo {
            address: address.to_string(),
            netmask,
            family,
            mac: mac_text(mac),
            internal,
            cidr: Some(format!("{address}/{prefix}")),
        }
    }

    /// The address in a `sockaddr` (IPv4 or IPv6).
    ///
    /// # Safety
    /// `at` is null or points to a whole `sockaddr` of the family it names, readable for the call.
    unsafe fn ip_of(at: *const u8, family: i32, inet: i32, inet6: i32) -> Option<IpAddr> {
        if at.is_null() {
            return None;
        }
        // sockaddr_in keeps its address at byte 4, sockaddr_in6 at byte 8, in network order, on every system.
        if family == inet {
            Some(IpAddr::from(at.add(4).cast::<[u8; 4]>().read_unaligned()))
        } else if family == inet6 {
            Some(IpAddr::from(at.add(8).cast::<[u8; 16]>().read_unaligned()))
        } else {
            None
        }
    }

    #[cfg(windows)]
    pub fn list() -> Vec<(String, NetworkInterfaceInfo)> {
        use std::ffi::c_void;

        /// SOCKET_ADDRESS. A structure of its own: its padding counts in the one that holds it.
        #[repr(C)]
        struct SocketAddress {
            sockaddr: *const u8,
            sockaddr_length: i32,
        }

        /// The start of IP_ADAPTER_UNICAST_ADDRESS_LH, up to the last field read here.
        #[repr(C)]
        struct Unicast {
            length: u32,
            flags: u32,
            next: *const Unicast,
            address: SocketAddress,
            prefix_origin: i32,
            suffix_origin: i32,
            dad_state: i32,
            valid_lifetime: u32,
            preferred_lifetime: u32,
            lease_lifetime: u32,
            on_link_prefix_length: u8,
        }

        /// The start of IP_ADAPTER_ADDRESSES_LH, up to the last field read here.
        #[repr(C)]
        struct Adapter {
            length: u32,
            if_index: u32,
            next: *const Adapter,
            adapter_name: *const u8,
            first_unicast: *const Unicast,
            first_anycast: *const c_void,
            first_multicast: *const c_void,
            first_dns_server: *const c_void,
            dns_suffix: *const u16,
            description: *const u16,
            friendly_name: *const u16,
            physical_address: [u8; 8],
            physical_address_length: u32,
            flags: u32,
            mtu: u32,
            if_type: u32,
            oper_status: i32,
        }

        #[link(name = "iphlpapi")]
        extern "system" {
            fn GetAdaptersAddresses(
                family: u32,
                flags: u32,
                reserved: *mut c_void,
                addresses: *mut c_void,
                size: *mut u32,
            ) -> u32;
        }

        const AF_UNSPEC: u32 = 0;
        const AF_INET: i32 = 2;
        const AF_INET6: i32 = 23;
        // GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER
        const FLAGS: u32 = 0x2 | 0x4 | 0x8;
        const ERROR_BUFFER_OVERFLOW: u32 = 111;
        const IF_OPER_STATUS_UP: i32 = 1;
        const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;

        let mut out = Vec::new();
        let mut size: u32 = 16 * 1024;
        // u64s, for the alignment the structures need. The list can grow between two calls: a few tries.
        let mut buf: Vec<u64> = Vec::new();
        let mut result = ERROR_BUFFER_OVERFLOW;
        for _ in 0..5 {
            buf = vec![0u64; (size as usize).div_ceil(8)];
            // SAFETY: `buf` is writable for at least `size` bytes, `size` is a valid u32 to read and write, and the
            // reserved argument is null as documented.
            result = unsafe {
                GetAdaptersAddresses(
                    AF_UNSPEC,
                    FLAGS,
                    std::ptr::null_mut(),
                    buf.as_mut_ptr().cast(),
                    &mut size,
                )
            };
            if result != ERROR_BUFFER_OVERFLOW {
                break;
            }
        }
        if result != 0 {
            return out;
        }
        // SAFETY: the call succeeded, so `buf` starts with a list of adapters whose pointers all lead into `buf`
        // (which outlives the loop) or are null; names are NUL-terminated.
        unsafe {
            let mut adapter = buf.as_ptr().cast::<Adapter>();
            while !adapter.is_null() {
                let a = &*adapter;
                adapter = a.next;
                if a.oper_status != IF_OPER_STATUS_UP || a.friendly_name.is_null() {
                    continue;
                }
                let mut len = 0;
                while *a.friendly_name.add(len) != 0 {
                    len += 1;
                }
                let name =
                    String::from_utf16_lossy(std::slice::from_raw_parts(a.friendly_name, len));
                let mac_len = (a.physical_address_length as usize).min(a.physical_address.len());
                let mac = &a.physical_address[..mac_len];
                let internal = a.if_type == IF_TYPE_SOFTWARE_LOOPBACK;
                let mut unicast = a.first_unicast;
                while !unicast.is_null() {
                    let u = &*unicast;
                    unicast = u.next;
                    if u.address.sockaddr.is_null() {
                        continue;
                    }
                    let family = i32::from(u.address.sockaddr.cast::<u16>().read_unaligned());
                    if let Some(address) = ip_of(u.address.sockaddr, family, AF_INET, AF_INET6) {
                        let prefix = u32::from(u.on_link_prefix_length);
                        out.push((name.clone(), info(address, prefix, mac, internal)));
                    }
                }
            }
        }
        out
    }

    #[cfg(unix)]
    pub fn list() -> Vec<(String, NetworkInterfaceInfo)> {
        use std::collections::HashMap;
        use std::ffi::CStr;

        let mut out = Vec::new();
        let mut first: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: `first` is a valid place for the list's head, freed below.
        if unsafe { libc::getifaddrs(&mut first) } != 0 {
            return out;
        }
        let up = (libc::IFF_UP | libc::IFF_RUNNING) as u32;
        let mut macs: HashMap<String, Vec<u8>> = HashMap::new();
        // SAFETY: the list and everything it points to stays valid until freeifaddrs, after the last use.
        unsafe {
            let mut at = first;
            while !at.is_null() {
                let ifa = &*at;
                at = ifa.ifa_next;
                if ifa.ifa_addr.is_null() || ifa.ifa_flags as u32 & up != up {
                    continue;
                }
                let name = CStr::from_ptr(ifa.ifa_name).to_string_lossy().into_owned();
                let family = i32::from((*ifa.ifa_addr).sa_family);
                #[cfg(any(target_os = "linux", target_os = "android"))]
                if family == libc::AF_PACKET {
                    let link = ifa.ifa_addr.cast::<libc::sockaddr_ll>().read_unaligned();
                    macs.insert(name, link.sll_addr[..6].to_vec());
                    continue;
                }
                let ip = |addr: *const libc::sockaddr| {
                    ip_of(addr.cast(), family, libc::AF_INET, libc::AF_INET6)
                };
                let Some(address) = ip(ifa.ifa_addr) else {
                    continue;
                };
                let prefix = match ip(ifa.ifa_netmask) {
                    Some(IpAddr::V4(mask)) => u32::from(mask).leading_ones(),
                    Some(IpAddr::V6(mask)) => u128::from(mask).leading_ones(),
                    None => 0,
                };
                let internal = ifa.ifa_flags as u32 & libc::IFF_LOOPBACK as u32 != 0;
                out.push((name, info(address, prefix, &[], internal)));
            }
            libc::freeifaddrs(first);
        }
        for (name, info) in &mut out {
            if let Some(mac) = macs.get(name) {
                info.mac = mac_text(mac);
            }
        }
        out
    }
}

#[cfg(not(any(windows, unix)))]
mod os_interfaces {
    pub fn list() -> Vec<(String, super::NetworkInterfaceInfo)> {
        Vec::new()
    }
}
