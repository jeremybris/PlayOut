//! The addresses, hosting (what it opens and closes), the hand-off of a stream to a game, and two PCs pairing.

use async_trait::async_trait;
use playout_shared::types::{LaunchError, LaunchErrorKind, LaunchResult};
use tokio::sync::oneshot;

use super::super::firewall::{FirewallResult, HostFirewall};
use super::super::host_server::{MoonlightPairAnswer, PrepareError, PrepareResult};
use super::super::stream_launch::StreamLaunchRunResult;
use super::super::streaming_service::{is_lan_address, parse_host_address, HostAddress};
use super::super::sunshine::{Sunshine, SunshineDeps};
use super::super::upnp::PortMappingLease;
use super::support::*;
use crate::launcher::types::LaunchOptions;

// --- address helpers ---------------------------------------------------------------------------------------------------

#[test]
fn tells_lan_addresses_from_internet_ones() {
    assert!(is_lan_address("192.168.1.20"));
    assert!(is_lan_address("10.0.0.3"));
    assert!(is_lan_address("172.20.1.1"));
    assert!(is_lan_address("DESKTOP-ABC"));
    assert!(is_lan_address("gamer.local"));
    assert!(!is_lan_address("203.0.113.5"));
    assert!(!is_lan_address("home.example.com"));
}

#[test]
fn parses_host_and_host_port_and_refuses_ipv6_nothing_in_the_chain_speaks_it() {
    assert_eq!(
        parse_host_address(" 192.168.1.20 ", 47900).unwrap(),
        HostAddress {
            address: "192.168.1.20".to_string(),
            port: 47900,
        }
    );
    assert_eq!(
        parse_host_address("pc.example.com:5000", 47900).unwrap(),
        HostAddress {
            address: "pc.example.com".to_string(),
            port: 5000,
        }
    );
    assert_fails(parse_host_address("[fe80::1]:6000", 47900), "IPv4");
    assert_fails(parse_host_address("fd00::5", 47900), "IPv4");
    assert!(!is_lan_address("fd00::5"));
    assert!(parse_host_address("-x", 47900).is_err());
    assert!(parse_host_address("a b", 47900).is_err());
    assert!(parse_host_address("host:99999", 47900).is_err());
}

// --- hosting -----------------------------------------------------------------------------------------------------------

/// A firewall that answers when the test says so.
#[derive(Default)]
struct Prompt {
    ensured: Calls<(i64, i64)>,
    forgotten: AtomicUsize,
    answer: Mutex<Option<oneshot::Sender<FirewallResult>>>,
}

impl Prompt {
    fn answer(&self, result: FirewallResult) {
        let answer = self.answer.lock().take().expect("the prompt is up");
        answer.send(result).unwrap();
    }

    fn forgotten(&self) -> usize {
        self.forgotten.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl HostFirewall for Prompt {
    async fn ensure(&self, tcp: i64, udp: i64) -> anyhow::Result<FirewallResult> {
        let (answer, answered) = oneshot::channel();
        *self.answer.lock() = Some(answer);
        self.ensured.push((tcp, udp));
        Ok(answered.await?)
    }

    async fn forget_declined(&self) -> anyhow::Result<()> {
        self.forgotten.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// `status().host`, as JSON.
async fn host_status(s: &Setup) -> Value {
    js(s.service.status().await.host)
}

#[test]
fn is_ready_while_the_firewall_prompt_is_up_shows_a_declined_prompt_and_asks_again_when_switched_on_again(
) {
    run(async {
        let calls = Calls::default();
        let fakes = host_io(&calls);
        let firewall = Arc::new(Prompt::default());
        let s = setup(Options {
            calls,
            io: fakes.io,
            firewall: Some(firewall.clone()),
            settings: hosting_on(),
            ..Default::default()
        })
        .await;
        s.start().await;
        s.service.idle().await;
        until(|| !firewall.ensured.is_empty()).await;
        assert_eq!(firewall.ensured.at(0), (47900, 47901));
        assert_eq!(host_status(&s).await["state"], "ready");
        firewall.answer(FirewallResult::Declined);
        let host = wait_for(|| host_status(&s), |host| host["state"] == "error").await;
        assert_match(
            host["error"].as_str().unwrap(),
            "Windows Firewall blocks other PCs",
        );
        assert_eq!(firewall.forgotten(), 0);
        s.settings.set(|s| s.streaming.host_enabled = false);
        s.service.idle().await;
        s.settings.set(|s| s.streaming.host_enabled = true);
        until(|| firewall.forgotten() == 1).await;
        until(|| firewall.ensured.len() == 2).await;
        firewall.answer(FirewallResult::Declined);
    });
}

#[test]
fn starts_in_order_server_discovery_pipe_port_forwarding_sunshine_and_stops_everything() {
    run(async {
        let calls = Calls::default();
        let fakes = host_io(&calls);
        let server = fakes.server.clone();
        let s = setup(Options {
            calls: calls.clone(),
            io: fakes.io,
            settings: hosting_on(),
            ..Default::default()
        })
        .await;
        s.start().await;
        s.service.idle().await;
        assert_eq!(
            calls.list(),
            [
                "server.listen 47900",
                "responder.start 47901",
                "pipe.listen",
                "upnp.map TCP 47900 -> 192.168.1.10",
                // Sunshine's own ports, by PlayOut: Sunshine's UPnP is off (its mappings would outlive its forced stop).
                "upnp.map TCP 47984 -> 192.168.1.10",
                "upnp.map TCP 47989 -> 192.168.1.10",
                "upnp.map TCP 48010 -> 192.168.1.10",
                "upnp.map UDP 47998 -> 192.168.1.10",
                "upnp.map UDP 47999 -> 192.168.1.10",
                "upnp.map UDP 48000 -> 192.168.1.10",
                "sunshine.ensureInstalled",
                "sunshine.configure name=PlayOut TESTPC",
                "sunshine.ensureCredentials",
                "sunshine.start",
            ]
        );
        assert_eq!(
            server.lock().as_ref().unwrap().host.as_deref(),
            Some("0.0.0.0")
        );
        let on = host_status(&s).await;
        assert_eq!(on["state"], "ready");
        assert_eq!(
            on["portForwarding"],
            json!({ "state": "mapped", "externalIp": "203.0.113.5" })
        );
        assert_eq!(on["controllerDriver"], true);

        calls.clear();
        s.settings.set(|s| s.streaming.host_enabled = false);
        s.service.idle().await;
        for call in [
            "server.close",
            "responder.stop",
            "pipe.close",
            "sunshine.stop",
            "upnp.unmap TCP 47900",
            "upnp.unmap TCP 47984",
            "upnp.unmap UDP 48000",
        ] {
            calls.assert_has(call);
        }
        let off = host_status(&s).await;
        assert_eq!(off["state"], "off");
        assert_eq!(off["portForwarding"]["state"], "off");
    });
}

#[test]
fn keeps_what_works_same_network_only_without_upnp_an_error_when_sunshine_fails() {
    run(async {
        let calls = Calls::default();
        let fakes = host_io(&calls);
        let sunshine = FakeSunshine {
            ensure_installed: answers(|()| Err(anyhow::anyhow!("download failed"))),
            ..FakeSunshine::new(&calls)
        };
        let s = setup(Options {
            calls: calls.clone(),
            io: PartialStreamingIo {
                upnp: no_upnp(),
                create_sunshine: sunshine.io(),
                ..fakes.io
            },
            settings: hosting_on(),
            ..Default::default()
        })
        .await;
        s.start().await;
        s.service.idle().await;
        let host = host_status(&s).await;
        assert_eq!(host["portForwarding"]["state"], "unavailable");
        assert_eq!(host["state"], "error");
        assert!(host["error"].as_str().unwrap().contains("download failed"));
        // The host service itself still runs: pairing and ROM downloads work without Sunshine.
        calls.assert_has("server.listen 47900");
        calls.assert_lacks("server.close");
        assert_eq!(host["listening"], true);
        assert!(s
            .service
            .start_pairing()
            .await
            .unwrap()
            .host
            .pairing
            .is_some());
    });
}

#[test]
fn behind_double_nat_or_cgnat_same_network_only_nothing_left_forwarded_no_internet_address_sent() {
    run(async {
        let calls = Calls::default();
        let fakes = host_io_with(Gateway {
            calls: calls.clone(),
            external_ip: Some("100.64.1.2"),
            ..Default::default()
        });
        let server = fakes.server.clone();
        let s = setup(Options {
            calls: calls.clone(),
            io: fakes.io,
            settings: hosting_on(),
            ..Default::default()
        })
        .await;
        s.start().await;
        s.service.idle().await;
        let pf = host_status(&s).await["portForwarding"].clone();
        assert_eq!(pf["state"], "unavailable");
        assert_lacks(&pf, "externalIp");
        assert_match(pf["error"].as_str().unwrap(), "CGNAT");
        calls.assert_has("upnp.unmap TCP 47900");
        calls.assert_has("upnp.unmap UDP 48000");
        assert_eq!(handlers_of(&server).info().external_ip, None);
    });
}

#[test]
fn says_so_when_the_stream_ports_are_not_forwarded_and_warns_a_client_on_another_network() {
    run(async {
        let calls: Calls<String> = Calls::default();
        let fakes = host_io_with(Gateway {
            calls: calls.clone(),
            add_port_mapping: answers(
                with!([calls] move |req: super::super::upnp::PortMappingRequest| {
                    if req.protocol.to_string() == "UDP" {
                        anyhow::bail!("ConflictInMappingEntry");
                    }
                    calls.push(format!("upnp.map {} {}", req.protocol, req.external_port));
                    Ok(PortMappingLease { lease_seconds: req.lease_seconds })
                }),
            ),
            ..Default::default()
        });
        let server = fakes.server.clone();
        let s = setup(Options {
            calls,
            games: vec![steam("steam:7", "Hades")].into(),
            io: fakes.io,
            settings: hosting_on(),
            ..Default::default()
        })
        .await;
        s.start().await;
        s.service.idle().await;
        let pf = host_status(&s).await["portForwarding"].clone();
        assert_has(
            &pf,
            json!({ "state": "mapped", "externalIp": "203.0.113.5" }),
        );
        assert_match(
            pf["error"].as_str().unwrap(),
            "Streaming ports could not be forwarded",
        );
        let handlers = handlers_of(&server);
        let away = ctx_named("client-1", "Attic", "198.51.100.20");
        match handlers.prepare_stream(&away, "steam:7").await.unwrap() {
            PrepareResult::Ok {
                warning: Some(warning),
                ..
            } => assert_match(&warning, "streaming ports"),
            other => panic!("no warning: {other:?}"),
        }
        handlers.stop_stream(&away).await.unwrap();
        let home = ctx_named("client-1", "Attic", "192.168.1.30");
        assert_eq!(
            handlers.prepare_stream(&home, "steam:7").await.unwrap(),
            prepared()
        );
    });
}

type LeaseAnswer = Arc<Mutex<Option<oneshot::Sender<u32>>>>;

/// A router that answers a mapping when the test says so (the last one asked).
fn slow_router(calls: &Calls<String>) -> (Gateway, LeaseAnswer) {
    let answer = LeaseAnswer::default();
    let gateway = Gateway {
        calls: calls.clone(),
        add_port_mapping: hook(
            with!([calls, answer] move |req: super::super::upnp::PortMappingRequest| {
                calls.push(format!("upnp.map {} {}", req.protocol, req.external_port));
                let (tell, told) = oneshot::channel();
                *answer.lock() = Some(tell);
                async move { Ok(PortMappingLease { lease_seconds: told.await? }) }
            }),
        ),
        ..Default::default()
    };
    (gateway, answer)
}

fn answer_lease(answer: &LeaseAnswer, seconds: u32) {
    answer.lock().take().unwrap().send(seconds).unwrap();
}

#[test]
fn turning_hosting_off_mid_start_closes_the_listener_at_once_and_deletes_a_mapping_that_arrives_late(
) {
    run(async {
        let calls = Calls::default();
        let (gateway, answer) = slow_router(&calls);
        let s = setup(Options {
            calls: calls.clone(),
            io: host_io_with(gateway).io,
            settings: hosting_on(),
            ..Default::default()
        })
        .await;
        s.start().await;
        until(|| calls.has("upnp.map TCP 47900")).await;
        s.settings.set(|s| s.streaming.host_enabled = false);
        // Not after the router answers: now.
        until(|| calls.has("server.close")).await;
        assert!(!s.service.status().await.host.listening);
        answer_lease(&answer, 3600);
        s.service.idle().await;
        calls.assert_has("upnp.unmap TCP 47900");
        calls.assert_lacks("upnp.map TCP 47984");
        calls.assert_lacks("sunshine.start");
    });
}

#[test]
fn quitting_while_the_router_answers_still_deletes_the_mapping_and_records_no_permanent_one() {
    run(async {
        let calls = Calls::default();
        let (gateway, answer) = slow_router(&calls);
        let secrets = secrets_in(&temp_dir());
        let s = setup(Options {
            calls: calls.clone(),
            secrets: Some(secrets.clone()),
            io: host_io_with(gateway).io,
            settings: hosting_on(),
            ..Default::default()
        })
        .await;
        s.start().await;
        until(|| calls.has("upnp.map TCP 47900")).await;
        // The quit goes on while the router answers: the answer comes once the quit waits.
        tokio::join!(s.service.dispose(), async {
            answer_lease(&answer, 0);
        });
        calls.assert_has("upnp.unmap TCP 47900");
        assert!(secrets.get().permanent_mappings.is_empty());
    });
}

#[test]
fn removing_a_client_makes_sunshine_forget_moonlight_pairings_now_or_at_its_next_start() {
    run(async {
        let calls = Calls::default();
        let fakes = host_io(&calls);
        let server = fakes.server.clone();
        let unpairs = Arc::new(AtomicUsize::new(0));
        let sunshine = FakeSunshine {
            unpair_all: answers(with!([unpairs] move |()| {
                unpairs.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })),
            ..FakeSunshine::new(&calls)
        };
        let s = setup(Options {
            calls,
            io: PartialStreamingIo {
                create_sunshine: sunshine.io(),
                ..fakes.io
            },
            settings: hosting_on(),
            ..Default::default()
        })
        .await;
        let unpairs = || unpairs.load(Ordering::SeqCst);
        s.start().await;
        s.service.idle().await;
        s.service.remove_client("client-1").await.unwrap();
        assert_eq!(unpairs(), 1);
        // The client unpairing itself does the same.
        handlers_of(&server)
            .unpair(&ctx_named("client-2", "Attic", "192.168.1.30"))
            .await
            .unwrap();
        assert_eq!(unpairs(), 2);

        s.settings.set(|s| s.streaming.host_enabled = false);
        s.service.idle().await;
        s.service.remove_client("client-3").await.unwrap();
        assert_eq!(unpairs(), 2);
        s.settings.set(|s| s.streaming.host_enabled = true);
        s.service.idle().await;
        assert_eq!(unpairs(), 3);
    });
}

#[test]
fn refuses_a_pin_while_hosting_is_off() {
    run(async {
        let s = setup(Options::default()).await;
        s.start().await;
        assert_fails(
            s.service.start_pairing().await,
            "Let other PlayOut computers connect",
        );
    });
}

// --- host stream hand-off ----------------------------------------------------------------------------------------------

struct Hosting {
    s: Setup,
    handlers: Arc<dyn HostHandlers>,
    pipe: FakePipe,
}

impl Hosting {
    async fn prepare(&self, ctx: &RequestContext, game_id: &str) -> PrepareResult {
        self.handlers.prepare_stream(ctx, game_id).await.unwrap()
    }

    /// Sunshine runs the armed game through the pipe.
    async fn run(&self) -> StreamLaunchRunResult {
        let on_run = self.pipe.deps.lock().as_ref().unwrap().on_run.clone();
        on_run().await
    }

    async fn stream_status(&self, ctx: &RequestContext) -> Value {
        js(self.handlers.stream_status(ctx).await.unwrap())
    }
}

async fn hosting(change: impl FnOnce(PartialStreamingIo) -> PartialStreamingIo) -> Hosting {
    let calls = Calls::default();
    let fakes = host_io(&calls);
    let server = fakes.server.clone();
    let s = setup(Options {
        calls,
        games: vec![steam("steam:1", "Hades"), steam("steam:2", "Other")].into(),
        io: change(fakes.io),
        settings: hosting_on(),
        ..Default::default()
    })
    .await;
    s.start().await;
    s.service.idle().await;
    Hosting {
        s,
        handlers: handlers_of(&server),
        pipe: fakes.pipe,
    }
}

fn laptop() -> RequestContext {
    ctx_named("client-1", "Laptop", "192.168.1.20")
}

fn attic() -> RequestContext {
    ctx_named("client-2", "Attic PC", "192.168.1.30")
}

fn prepared() -> PrepareResult {
    PrepareResult::Ok {
        sunshine_port: 47989,
        warning: None,
    }
}

#[track_caller]
fn assert_refused(result: PrepareResult, expected: PrepareError) {
    match result {
        PrepareResult::Failed { error, .. } => assert_eq!(error, expected),
        other => panic!("not refused: {other:?}"),
    }
}

fn started(game_id: &str) -> StreamLaunchRunResult {
    StreamLaunchRunResult::Started {
        game_id: game_id.to_string(),
    }
}

#[test]
fn prepares_runs_the_armed_game_through_the_pipe_and_stops_it() {
    run(async {
        let h = hosting(|io| io).await;
        assert_eq!(h.prepare(&laptop(), "steam:1").await, prepared());
        assert_eq!(h.run().await, started("steam:1"));
        // A paired PC's stream: the launch says so (PC Saves then starts it with a saves question open).
        assert_eq!(
            h.s.launcher.launched.list(),
            [(
                "steam:1".to_string(),
                Some(LaunchOptions {
                    streamed: Some(true),
                    ..Default::default()
                })
            )]
        );
        assert_eq!(
            host_status(&h.s).await["streaming"],
            json!({ "clientName": "Laptop", "gameId": "steam:1", "title": "Hades" })
        );
        // Armed once: a second run without a new prepare starts nothing.
        assert!(matches!(h.run().await, StreamLaunchRunResult::Error { .. }));

        *h.pipe.active.lock() = Some("steam:1".to_string());
        h.handlers.stop_stream(&laptop()).await.unwrap();
        h.s.calls.assert_has("sunshine.closeApp");
        assert_eq!(h.s.launcher.stopped.list(), ["steam:1"]);

        let on_client_gone = h.pipe.deps.lock().as_ref().unwrap().on_client_gone.clone();
        on_client_gone("steam:1").await.unwrap();
        assert_eq!(h.s.service.status().await.host.streaming, None);
    });
}

#[test]
fn only_the_client_that_started_a_stream_can_stop_it_another_client_s_prepare_is_busy() {
    run(async {
        let h = hosting(|io| io).await;
        assert_eq!(h.prepare(&laptop(), "steam:1").await, prepared());
        // Armed for the laptop: the attic PC neither takes it over nor cancels it.
        assert_refused(h.prepare(&attic(), "steam:1").await, PrepareError::Busy);
        h.handlers.stop_stream(&attic()).await.unwrap();
        assert_eq!(h.run().await, started("steam:1"));
        *h.pipe.active.lock() = Some("steam:1".to_string());
        assert_refused(h.prepare(&attic(), "steam:1").await, PrepareError::Busy);
        h.handlers.stop_stream(&attic()).await.unwrap();
        h.s.calls.assert_lacks("sunshine.closeApp");
        assert!(h.s.launcher.stopped.is_empty());
        h.handlers.stop_stream(&laptop()).await.unwrap();
        assert_eq!(h.s.launcher.stopped.list(), ["steam:1"]);
    });
}

#[test]
fn forgets_the_stream_when_sunshine_closes_on_its_own_and_drops_its_launcher() {
    run(async {
        let on_exit: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>> = Arc::default();
        let h = hosting(|io| PartialStreamingIo {
            create_sunshine: Some(with!([on_exit] Arc::new(move |deps: SunshineDeps| {
                *on_exit.lock() = deps.on_exit;
                let sunshine: Arc<dyn Sunshine> = Arc::new(FakeSunshine::default());
                sunshine
            }))),
            ..io
        })
        .await;
        h.prepare(&laptop(), "steam:1").await;
        assert_eq!(h.run().await, started("steam:1"));
        assert!(h.s.service.status().await.host.streaming.is_some());
        assert_refused(h.prepare(&attic(), "steam:1").await, PrepareError::Busy);

        // Sunshine dies; its launcher stays connected to the pipe (nothing says the client is gone).
        let on_exit = on_exit.lock().clone().unwrap();
        on_exit();
        h.s.calls.assert_has("pipe.dropClient");
        assert_eq!(h.s.service.status().await.host.streaming, None);
        assert_eq!(h.prepare(&attic(), "steam:1").await, prepared());
    });
}

#[test]
fn answers_busy_while_another_game_runs_and_refuses_games_it_does_not_offer() {
    run(async {
        let h = hosting(|io| io).await;
        h.s.launcher.set_running(Some("steam:2"));
        assert_refused(h.prepare(&laptop(), "steam:1").await, PrepareError::Busy);
        assert_refused(
            h.prepare(&laptop(), "steam:99").await,
            PrepareError::NotInstalled,
        );
    });
}

#[test]
fn keeps_a_launch_failure_for_the_client_that_asked_reports_it_once_and_forgets_it_after_2_minutes()
{
    run(async {
        const MISSING: &str = "Mesen (MESEN) is not installed or could not be found";
        let clock = Arc::new(AtomicI64::new(ms("2026-11-07T12:00:00Z")));
        let h = hosting(|io| PartialStreamingIo {
            now: set_clock(&clock),
            ..io
        })
        .await;
        *h.s.launcher.answer.lock() = LaunchResult {
            ok: false,
            error: Some(LaunchError {
                kind: LaunchErrorKind::EmulatorMissing,
                message: MISSING.to_string(),
                emulator_id: None,
                core_file: None,
            }),
            started_at: None,
        };
        assert_eq!(h.stream_status(&laptop()).await, json!({}));

        h.prepare(&laptop(), "steam:1").await;
        assert_eq!(
            h.run().await,
            StreamLaunchRunResult::Error {
                error: MISSING.to_string()
            }
        );
        assert_eq!(h.s.service.status().await.host.streaming, None);
        // Only the client whose start failed sees it, and only once.
        assert_eq!(h.stream_status(&attic()).await, json!({}));
        assert_eq!(
            h.stream_status(&laptop()).await,
            json!({ "lastError": { "gameId": "steam:1", "message": MISSING } })
        );
        assert_eq!(h.stream_status(&laptop()).await, json!({}));

        // Too old to describe what the client just saw.
        h.prepare(&laptop(), "steam:1").await;
        h.run().await;
        clock.fetch_add(2 * 60_000 + 1, Ordering::SeqCst);
        assert_eq!(h.stream_status(&laptop()).await, json!({}));

        // A new prepare clears an unread failure of the previous start.
        h.prepare(&laptop(), "steam:1").await;
        h.run().await;
        h.prepare(&laptop(), "steam:1").await;
        assert_eq!(h.stream_status(&laptop()).await, json!({}));
    });
}

#[test]
fn approves_moonlight_only_with_the_pin_the_client_sent() {
    run(async {
        let h = hosting(|io| io).await;
        let pair = |pin| {
            let handlers = h.handlers.clone();
            async move { handlers.moonlight_pair(&laptop(), pin).await.unwrap() }
        };
        assert!(!pair(None).await.ok);
        assert_eq!(
            pair(Some("4321")).await,
            MoonlightPairAnswer {
                ok: true,
                error: None
            }
        );
        h.s.calls.assert_has("sunshine.approve 4321");
    });
}

// --- pairing two PCs ---------------------------------------------------------------------------------------------------

#[test]
fn pairs_over_the_real_host_service_then_pairs_moonlight_with_a_fresh_pin() {
    run(async {
        let host_calls = Calls::default();
        let art = temp_dir().join("cover.png");
        let image = |last: [u8; 3]| [&[0x89, 0x50, 0x4e, 0x47][..], &last].concat();
        write(&art, image([1, 2, 3]));
        let host_side = setup(Options {
            calls: host_calls.clone(),
            host_name: Some("LIVINGROOM"),
            games: vec![
                game(json!({
                    "id": "steam:10",
                    "source": "steam",
                    "title": "Hades",
                    "media": { "cover": "media://cache/steam_10/cover.png" }
                })),
                rom("rom:snes:abc", "Mega Man X", "snes/mmx.sfc"),
            ]
            .into(),
            media_file: Some(with!([art] Arc::new(move |url| {
                url.ends_with("/cover.png").then(|| art.clone())
            }))),
            io: PartialStreamingIo {
                create_discovery_responder: responder_io(&Calls::default()),
                ensure_launch_token: Some(Arc::new(|_| Box::pin(async { Ok("b".repeat(64)) }))),
                create_stream_launch_server: FakePipe::default().io(),
                ..Default::default()
            },
            settings: patch(|s| {
                s.streaming.host_enabled = true;
                s.streaming.host_port = 0;
            }),
            ..Default::default()
        })
        .await;
        host_side.start().await;
        host_side.service.idle().await;
        let host = host_side.service.status().await.host;
        assert_eq!(host.state.as_str(), "ready");
        assert!(host.port > 0);
        let address = format!("127.0.0.1:{}", host.port);

        let moonlight = FakeMoonlight::default();
        let client_side = setup(Options {
            host_name: Some("LAPTOP"),
            io: PartialStreamingIo {
                create_moonlight: moonlight.clone().io(),
                new_pin: Some(Arc::new(|| "4321".to_string())),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        client_side.start().await;
        let client = &client_side.service;

        assert_fails(
            client.pair_host(&address, "0000").await,
            "not showing a PIN",
        );
        let shown = host_side.service.start_pairing().await.unwrap().host;
        let pin = shown.pairing.unwrap().pin;
        let wrong = if pin == "1111" { "2222" } else { "1111" };
        assert_fails(client.pair_host(&address, wrong).await, "Wrong PIN");
        let paired = client.pair_host(&address, &pin).await.unwrap();
        assert_has(
            &paired,
            json!({ "name": "LIVINGROOM", "online": true, "lanAddress": "127.0.0.1" }),
        );

        let host = host_side.service.status().await.host;
        assert_eq!(host.clients.len(), 1);
        assert_eq!(host.clients[0].name, "LAPTOP");
        // The PIN is used up.
        assert_eq!(host.pairing, None);

        // Moonlight pairs in the background with its own PIN, approved by the host.
        until(|| host_calls.has("sunshine.approve 4321")).await;
        until(|| moonlight.paired.lock().contains("127.0.0.1")).await;

        let remote = client.refresh_remote_library().await;
        assert_eq!(
            sorted(remote.games.iter().map(|g| &g.title)),
            ["Hades", "Mega Man X"]
        );
        let hades = remote.games.iter().find(|g| g.title == "Hades").unwrap();
        assert_eq!(hades.id, format!("remote:{}:steam:10", paired.id));
        assert_eq!(
            hades.media.cover,
            Some(format!("media://remote/{}/steam%3A10/cover", paired.id))
        );

        // Art comes through the host connection into the client's cache.
        let media = |kind: &'static str, rev: Option<&'static str>| {
            client.remote_media(&paired.id, "steam:10", kind, rev)
        };
        let file = media("cover", None).await.unwrap();
        assert_match(&text(&file), r"\.png$");
        assert_eq!(std::fs::read(&file).unwrap(), std::fs::read(&art).unwrap());
        assert_eq!(media("hero", None).await, None);

        // The host matched the game again and has another cover: the cache alone would keep the first one for good.
        write(&art, image([9, 9, 9]));
        assert_eq!(media("cover", None).await.as_ref(), Some(&file));
        // With the revision the host's offer names, the image is fetched again and the old file goes.
        let fresh = media("cover", Some("1800000000000")).await.unwrap();
        assert_match(&text(&fresh), r"-cover\.v1800000000000\.png$");
        assert_eq!(std::fs::read(&fresh).unwrap(), std::fs::read(&art).unwrap());
        assert!(!file.exists());
        // The same revision is served from the cache, whatever the host has by now.
        write(&art, image([5, 5, 5]));
        let again = media("cover", Some("1800000000000")).await.unwrap();
        assert_eq!(again, fresh);
        assert_eq!(std::fs::read(&again).unwrap()[4..], [9, 9, 9]);
        // A revision the host cannot serve (it no longer has the image) keeps showing the last one fetched.
        assert_eq!(media("hero", Some("5")).await, None);
        assert_eq!(media("cover", Some("../x")).await, Some(fresh));

        // Removing the host also unpairs on the host.
        client.remove_host(&paired.id).await.unwrap();
        assert!(client.status().await.client.hosts.is_empty());
        assert!(host_side.service.status().await.host.clients.is_empty());
    });
}
