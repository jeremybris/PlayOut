use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use parking_lot::Mutex;
use tokio::sync::mpsc;

use super::natpmp::{
    create_nat_pmp_client, parse_default_gateways, with_nat_pmp_fallback, NatPmpDeps,
};
use super::upnp::{
    Datagram, DeletePortMappingRequest, PortMappingLease, PortMappingRequest, PortProtocol,
    UdpSocket, UdpSocketFactory, UpnpClient, UpnpGateway, UpnpGatewayActions,
};

#[derive(Clone, Default)]
struct RouterOptions {
    ip: Option<&'static str>,
    refuse: Option<u16>,
    silent: bool,
}

type Requests = Arc<Mutex<Vec<Vec<u8>>>>;

struct RouterSocket {
    options: RouterOptions,
    requests: Requests,
    answers: mpsc::UnboundedSender<Datagram>,
    inbox: tokio::sync::Mutex<mpsc::UnboundedReceiver<Datagram>>,
}

#[async_trait]
impl UdpSocket for RouterSocket {
    async fn bind(&self, _port: u16, _address: Option<&str>) -> io::Result<()> {
        Ok(())
    }

    async fn send(&self, msg: &[u8], _port: u16, address: &str) -> io::Result<()> {
        self.requests.lock().push(msg.to_vec());
        if self.options.silent {
            return Ok(());
        }
        let opcode = msg[1];
        let mut answer = vec![0u8; if opcode == 0 { 12 } else { 16 }];
        answer[1] = opcode + 128;
        answer[2..4].copy_from_slice(&self.options.refuse.unwrap_or(0).to_be_bytes());
        if opcode == 0 {
            let ip = self.options.ip.unwrap_or("203.0.113.9");
            for (at, part) in ip.split('.').enumerate() {
                answer[8 + at] = part.parse().unwrap();
            }
        } else {
            answer[8..10].copy_from_slice(&msg[4..6]);
            answer[10..12].copy_from_slice(&msg[6..8]);
            answer[12..16].copy_from_slice(&msg[8..12]);
        }
        let _ = self.answers.send(Datagram {
            data: answer,
            address: address.to_string(),
            port: 5351,
        });
        Ok(())
    }

    async fn recv(&self) -> io::Result<Datagram> {
        match self.inbox.lock().await.recv().await {
            Some(answer) => Ok(answer),
            None => std::future::pending().await,
        }
    }

    fn close(&self) {}
}

/// A router answering NAT-PMP as RFC 6886 lays it out; the requests record what it was sent.
fn fake_router(options: RouterOptions) -> (Requests, UdpSocketFactory) {
    let requests = Requests::default();
    let seen = requests.clone();
    let create_socket: UdpSocketFactory = Arc::new(move || {
        let (answers, inbox) = mpsc::unbounded_channel();
        Ok(Arc::new(RouterSocket {
            options: options.clone(),
            requests: seen.clone(),
            answers,
            inbox: tokio::sync::Mutex::new(inbox),
        }) as Arc<dyn UdpSocket>)
    });
    (requests, create_socket)
}

fn client(create_socket: UdpSocketFactory) -> Arc<dyn UpnpClient> {
    create_nat_pmp_client(NatPmpDeps {
        create_socket: Some(create_socket),
        gateways: Some(Arc::new(|| async { vec!["10.0.0.1".to_string()] }.boxed())),
        log: None,
    })
}

fn u16_at(buf: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([buf[at], buf[at + 1]])
}

fn u32_at(buf: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(buf[at..at + 4].try_into().unwrap())
}

#[test]
fn reads_the_default_routes_gateways_from_windows_route_table() {
    let table = [
        "IPv4 Route Table",
        "Network Destination        Netmask          Gateway       Interface  Metric",
        "          0.0.0.0          0.0.0.0      192.168.1.1   192.168.1.10     25",
        "          0.0.0.0          0.0.0.0         10.0.0.1      10.0.0.85     35",
        "        127.0.0.0        255.0.0.0         On-link         127.0.0.1    331",
    ]
    .join("\r\n");
    assert_eq!(parse_default_gateways(&table), ["192.168.1.1", "10.0.0.1"]);
}

#[tokio::test]
async fn finds_the_router_reads_its_internet_address_forwards_and_removes_a_port() {
    let (requests, create_socket) = fake_router(RouterOptions::default());
    let gateway = client(create_socket).discover(None).await.unwrap();
    assert_eq!(gateway.service_type, "NAT-PMP");
    assert_eq!(gateway.external_ip().await.unwrap(), "203.0.113.9");
    let lease = gateway
        .add_port_mapping(PortMappingRequest {
            protocol: PortProtocol::Tcp,
            external_port: 47900,
            internal_port: 47900,
            internal_client: "10.0.0.85".to_string(),
            description: "PlayOut host".to_string(),
            lease_seconds: 3600,
        })
        .await
        .unwrap();
    assert_eq!(lease.lease_seconds, 3600);
    let map = requests.lock().last().unwrap().clone();
    assert_eq!(map[..2], [0, 2]);
    assert_eq!(
        (u16_at(&map, 4), u16_at(&map, 6), u32_at(&map, 8)),
        (47900, 47900, 3600)
    );
    gateway
        .delete_port_mapping(DeletePortMappingRequest {
            protocol: PortProtocol::Udp,
            external_port: 47998,
        })
        .await
        .unwrap();
    let del = requests.lock().last().unwrap().clone();
    assert_eq!((del[1], u16_at(&del, 4), u32_at(&del, 8)), (1, 47998, 0));
}

#[tokio::test(start_paused = true)]
async fn gives_up_on_a_router_that_does_not_answer_and_reports_a_refusal() {
    let (_, silent) = fake_router(RouterOptions {
        silent: true,
        ..RouterOptions::default()
    });
    assert!(client(silent).discover(None).await.is_none());
    let (_, refusing) = fake_router(RouterOptions {
        refuse: Some(2),
        ..RouterOptions::default()
    });
    assert!(client(refusing).discover(None).await.is_none());
}

/// Finds `gateway`, counting how often it was asked.
struct Finds {
    gateway: Option<UpnpGateway>,
    asked: AtomicUsize,
}

impl Finds {
    fn new(gateway: Option<UpnpGateway>) -> Arc<Self> {
        Arc::new(Finds {
            gateway,
            asked: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl UpnpClient for Finds {
    async fn discover(&self, _timeout_ms: Option<u64>) -> Option<UpnpGateway> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.gateway.clone()
    }
}

/// The actions of a gateway nothing is asked of.
struct NoActions;

#[async_trait]
impl UpnpGatewayActions for NoActions {
    async fn external_ip(&self) -> anyhow::Result<String> {
        anyhow::bail!("not used")
    }

    async fn add_port_mapping(&self, _: PortMappingRequest) -> anyhow::Result<PortMappingLease> {
        anyhow::bail!("not used")
    }

    async fn delete_port_mapping(&self, _: DeletePortMappingRequest) -> anyhow::Result<()> {
        anyhow::bail!("not used")
    }
}

#[tokio::test]
async fn is_asked_only_when_upnp_finds_no_router() {
    let actions: Arc<dyn UpnpGatewayActions> = Arc::new(NoActions);
    let upnp_gateway = UpnpGateway {
        location: String::new(),
        host: "upnp".to_string(),
        service_type: String::new(),
        control_url: String::new(),
        friendly_name: None,
        actions: actions.clone(),
    };
    let natpmp = Finds::new(None);
    let found = with_nat_pmp_fallback(Finds::new(Some(upnp_gateway)), natpmp.clone(), None)
        .discover(None)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&found.actions, &actions));
    assert_eq!(natpmp.asked.load(Ordering::SeqCst), 0);
    with_nat_pmp_fallback(Finds::new(None), natpmp.clone(), None)
        .discover(None)
        .await;
    assert!(natpmp.asked.load(Ordering::SeqCst) > 0);
}
