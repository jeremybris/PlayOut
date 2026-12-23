//! NAT-PMP (RFC 6886): port forwarding on routers that do not speak UPnP (Apple's and many others). The router is asked
//! on UDP 5351 for its internet address and to forward a port, through the same gateway interface UPnP uses, so the
//! host maps its port the same way whichever the router speaks.

use std::io;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use parking_lot::Mutex;
use regex::Regex;
use tokio::time::Instant;

use super::upnp::{
    default_udp_socket, local_ipv4_addresses, DeletePortMappingRequest, PortMappingLease,
    PortMappingRequest, PortProtocol, UdpSocket, UdpSocketFactory, UpnpClient, UpnpError,
    UpnpGateway, UpnpGatewayActions,
};
use crate::logger::Logger;

pub const NAT_PMP_PORT: u16 = 5351;
const FIRST_WAIT_MS: u64 = 250;
const TRIES: u32 = 4;
/// How long discovery waits for any router to answer (its retries take 3.75 s in all).
const DISCOVER_TIMEOUT_MS: u64 = 4000;
/// The lease asked for when the caller does not say.
const DEFAULT_LEASE_SECONDS: u32 = 3600;

/// The router addresses to ask.
pub type GatewaysFn = Arc<dyn Fn() -> BoxFuture<'static, Vec<String>> + Send + Sync>;

#[derive(Clone, Default)]
pub struct NatPmpDeps {
    pub create_socket: Option<UdpSocketFactory>,
    /// The router addresses to ask (default: Windows' default routes, else each local network's .1).
    pub gateways: Option<GatewaysFn>,
    pub log: Option<Logger>,
}

static DEFAULT_ROUTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*0\.0\.0\.0\s+0\.0\.0\.0\s+([0-9]{1,3}(?:\.[0-9]{1,3}){3})\s")
        .expect("DEFAULT_ROUTE is a valid pattern")
});

/// The gateways of Windows' default routes (`route print -4 0.0.0.0`: "0.0.0.0  0.0.0.0  <gateway>  <interface>
/// <metric>").
pub fn parse_default_gateways(route_print: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in route_print.lines() {
        if let Some(found) = DEFAULT_ROUTE.captures(line) {
            if !out.iter().any(|gateway| *gateway == found[1]) {
                out.push(found[1].to_string());
            }
        }
    }
    out
}

async fn route_gateways() -> Vec<String> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let mut command = tokio::process::Command::new("route");
    command
        .args(["print", "-4", "0.0.0.0"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let printed = async {
        let child = command.spawn()?;
        crate::util::child_job::end_with_playout(&child);
        child.wait_with_output().await
    };
    match tokio::time::timeout(Duration::from_millis(5000), printed).await {
        Ok(Ok(output)) if output.status.success() => {
            parse_default_gateways(&String::from_utf8_lossy(&output.stdout))
        }
        _ => Vec::new(),
    }
}

/// Where to ask: the default routes' gateways, then each local network's usual router address (x.y.z.1).
async fn candidate_gateways() -> Vec<String> {
    let mut out = route_gateways().await;
    for ip in local_ipv4_addresses(None) {
        let Some((network, _)) = ip.rsplit_once('.') else {
            continue;
        };
        let guess = format!("{network}.1");
        if !out.contains(&guess) && guess != ip {
            out.push(guess);
        }
    }
    out
}

fn u16_at(buf: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([buf[at], buf[at + 1]])
}

fn u32_at(buf: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

fn ip_of(buf: &[u8], at: usize) -> String {
    format!(
        "{}.{}.{}.{}",
        buf[at],
        buf[at + 1],
        buf[at + 2],
        buf[at + 3]
    )
}

fn result_text(result: u16) -> String {
    match result {
        1 => "unsupported version".to_string(),
        2 => "not authorized or refused".to_string(),
        3 => "network failure".to_string(),
        4 => "out of resources".to_string(),
        5 => "unsupported opcode".to_string(),
        _ => format!("error {result}"),
    }
}

/// A socket that is closed when it is no longer needed, also when its request is given up halfway.
struct OpenSocket(Arc<dyn UdpSocket>);

impl Drop for OpenSocket {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// One request to the router, retried with doubling waits; answers with its answer of `opcode + 128`.
async fn ask(
    make_socket: &UdpSocketFactory,
    gateway: &str,
    request: &[u8],
    opcode: u8,
) -> anyhow::Result<Vec<u8>> {
    let open = OpenSocket(make_socket()?);
    let socket = &open.0;
    socket.bind(0, None).await?;
    for tries in 0..TRIES {
        let until = Instant::now() + Duration::from_millis(FIRST_WAIT_MS * 2u64.pow(tries));
        socket.send(request, NAT_PMP_PORT, gateway).await?;
        while let Ok(received) = tokio::time::timeout_at(until, socket.recv()).await {
            let answer = match received {
                Ok(answer) => answer,
                // Windows reports a refused send this way at the next read; the router may still answer a retry (Node
                // never sees these either).
                Err(err) if err.kind() == io::ErrorKind::ConnectionReset => continue,
                Err(err) => return Err(err.into()),
            };
            let msg = answer.data;
            if answer.address != gateway || msg.len() < 8 || msg[0] != 0 || msg[1] != opcode + 128 {
                continue;
            }
            let result = u16_at(&msg, 2);
            if result != 0 {
                let message = format!("NAT-PMP: {}", result_text(result));
                return Err(UpnpError::new(message, Some(result.into()), "NAT-PMP").into());
            }
            return Ok(msg);
        }
    }
    Err(anyhow!("NAT-PMP: the router did not answer"))
}

async fn ask_external_ip(make_socket: &UdpSocketFactory, gateway: &str) -> anyhow::Result<String> {
    let answer = ask(make_socket, gateway, &[0, 0], 0).await?;
    if answer.len() < 12 {
        bail!("NAT-PMP: short answer");
    }
    Ok(ip_of(&answer, 8))
}

/// The actions of a router that answered.
struct NatPmpGateway {
    make_socket: UdpSocketFactory,
    address: String,
    /// The internet address it answered discovery with, until it is asked for.
    cached_ip: Mutex<Option<String>>,
}

impl NatPmpGateway {
    async fn map(
        &self,
        protocol: PortProtocol,
        internal_port: u32,
        external_port: u32,
        lifetime: u32,
    ) -> anyhow::Result<u32> {
        let opcode = match protocol {
            PortProtocol::Udp => 1,
            PortProtocol::Tcp => 2,
        };
        let port = |port: u32| {
            u16::try_from(port).map_err(|_| anyhow!("NAT-PMP: {port} is not a port number"))
        };
        let mut req = vec![0, opcode, 0, 0];
        req.extend(port(internal_port)?.to_be_bytes());
        req.extend(port(external_port)?.to_be_bytes());
        req.extend(lifetime.to_be_bytes());
        let answer = ask(&self.make_socket, &self.address, &req, opcode).await?;
        if answer.len() < 16 {
            bail!("NAT-PMP: short answer");
        }
        let mapped = u16_at(&answer, 10);
        if lifetime != 0 && u32::from(mapped) != external_port {
            bail!("NAT-PMP: the router gave port {mapped} instead of {external_port}");
        }
        Ok(u32_at(&answer, 12))
    }
}

#[async_trait]
impl UpnpGatewayActions for NatPmpGateway {
    async fn external_ip(&self) -> anyhow::Result<String> {
        let cached = self.cached_ip.lock().take();
        match cached {
            Some(ip) => Ok(ip),
            None => ask_external_ip(&self.make_socket, &self.address).await,
        }
    }

    async fn add_port_mapping(
        &self,
        request: PortMappingRequest,
    ) -> anyhow::Result<PortMappingLease> {
        // NAT-PMP mappings always lease; the host renews them as it does UPnP's.
        let wanted = match request.lease_seconds {
            0 => DEFAULT_LEASE_SECONDS,
            seconds => seconds,
        };
        let granted = self
            .map(
                request.protocol,
                request.internal_port,
                request.external_port,
                wanted,
            )
            .await?;
        Ok(PortMappingLease {
            lease_seconds: if granted != 0 { granted } else { wanted },
        })
    }

    async fn delete_port_mapping(&self, request: DeletePortMappingRequest) -> anyhow::Result<()> {
        self.map(request.protocol, request.external_port, 0, 0)
            .await?;
        Ok(())
    }
}

struct NatPmpClient {
    make_socket: UdpSocketFactory,
    gateways: GatewaysFn,
    log: Option<Logger>,
}

impl NatPmpClient {
    /// The router at `address`, if it answers.
    async fn try_gateway(&self, address: String) -> Option<UpnpGateway> {
        match ask_external_ip(&self.make_socket, &address).await {
            Ok(ip) => {
                if let Some(log) = &self.log {
                    log.info(format!("NAT-PMP: router {address} answered"));
                }
                Some(UpnpGateway {
                    location: format!("natpmp://{address}"),
                    host: address.clone(),
                    service_type: "NAT-PMP".to_string(),
                    control_url: String::new(),
                    friendly_name: Some("NAT-PMP router".to_string()),
                    actions: Arc::new(NatPmpGateway {
                        make_socket: self.make_socket.clone(),
                        address,
                        cached_ip: Mutex::new(Some(ip)),
                    }),
                })
            }
            Err(err) => {
                if let Some(log) = &self.log {
                    log.debug(format!("NAT-PMP: {address}: {err}"));
                }
                None
            }
        }
    }
}

#[async_trait]
impl UpnpClient for NatPmpClient {
    async fn discover(&self, timeout_ms: Option<u64>) -> Option<UpnpGateway> {
        let list = (self.gateways)().await;
        // Every candidate at once, the first to answer wins: a host start never waits on each silent address in turn.
        let mut attempts: FuturesUnordered<_> = list
            .into_iter()
            .map(|address| self.try_gateway(address))
            .collect();
        let first = async {
            while let Some(answered) = attempts.next().await {
                if answered.is_some() {
                    return answered;
                }
            }
            None
        };
        let limit = Duration::from_millis(timeout_ms.unwrap_or(DISCOVER_TIMEOUT_MS));
        tokio::time::timeout(limit, first).await.ok().flatten()
    }
}

pub fn create_nat_pmp_client(deps: NatPmpDeps) -> Arc<dyn UpnpClient> {
    Arc::new(NatPmpClient {
        make_socket: deps.create_socket.unwrap_or_else(default_udp_socket),
        gateways: deps
            .gateways
            .unwrap_or_else(|| Arc::new(|| candidate_gateways().boxed())),
        log: deps.log,
    })
}

struct NatPmpFallback {
    upnp: Arc<dyn UpnpClient>,
    natpmp: Arc<dyn UpnpClient>,
    log: Option<Logger>,
}

#[async_trait]
impl UpnpClient for NatPmpFallback {
    async fn discover(&self, timeout_ms: Option<u64>) -> Option<UpnpGateway> {
        if let Some(gateway) = self.upnp.discover(timeout_ms).await {
            return Some(gateway);
        }
        if let Some(log) = &self.log {
            log.info("UPnP: no gateway found; trying NAT-PMP");
        }
        self.natpmp.discover(timeout_ms).await
    }
}

/// UPnP first, then NAT-PMP: the first kind of router that answers forwards the port.
pub fn with_nat_pmp_fallback(
    upnp: Arc<dyn UpnpClient>,
    natpmp: Arc<dyn UpnpClient>,
    log: Option<Logger>,
) -> Arc<dyn UpnpClient> {
    Arc::new(NatPmpFallback { upnp, natpmp, log })
}
