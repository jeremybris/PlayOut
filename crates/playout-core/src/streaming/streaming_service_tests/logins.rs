//! Sharing logins with paired computers, the hosts offered at the first start, the Emulation folder after pairing, and
//! what a host offers of a game's metadata.

use playout_shared::types::ScrapersSettingsPatch;

use super::super::discovery::FoundHost;
use super::super::streaming_service::offered_metadata;
use super::support::*;

fn laptop() -> RequestContext {
    ctx_named("client-1", "Laptop", "192.168.1.30")
}

// --- sharing logins with paired computers ------------------------------------------------------------------------------

async fn host_with_logins(
    change: impl FnOnce(&mut Settings) + 'static,
    secrets: Option<Arc<dyn SecretsStore>>,
) -> (Setup, Arc<dyn HostHandlers>) {
    host_pc(Options {
        secrets,
        settings: patch(move |x| {
            x.scrapers.steamgriddb.api_key = "fake-key-1".to_string();
            x.scrapers.steam.api_key = "fake-key-2".to_string();
            x.scrapers.steam.steam_id64 = "76561190000000000".to_string();
            change(x);
        }),
        ..Default::default()
    })
    .await
}

#[test]
fn as_host_a_paired_client_gets_this_pc_s_set_logins() {
    run(async {
        let (_s, handlers) = host_with_logins(|_| {}, None).await;
        assert_eq!(
            handlers.logins(&laptop()).unwrap(),
            Some(json!({
                "steamgriddb": { "apiKey": "fake-key-1" },
                "steam": { "apiKey": "fake-key-2", "steamId64": "76561190000000000" }
            }))
        );
    });
}

#[test]
fn as_host_nothing_403_logins_off_while_share_my_logins_is_off() {
    run(async {
        let (s, handlers) = host_with_logins(|x| x.streaming.share_logins = false, None).await;
        assert_eq!(handlers.logins(&laptop()).unwrap(), None);
        // Switched on again: shared without a restart.
        s.settings.set(|x| x.streaming.share_logins = true);
        assert_has(
            handlers.logins(&laptop()).unwrap(),
            json!({ "steamgriddb": { "apiKey": "fake-key-1" } }),
        );
    });
}

#[test]
fn as_host_a_pc_that_is_this_pc_s_own_host_gets_nothing() {
    run(async {
        let secrets = paired_secrets(&temp_dir(), &[("client-1", "192.168.1.30")]).await;
        let (_s, handlers) = host_with_logins(|_| {}, Some(secrets)).await;
        assert_eq!(handlers.logins(&laptop()).unwrap(), None);
    });
}

struct LoginsClient {
    s: Setup,
    asked: Arc<AtomicUsize>,
    /// The patches filled into the settings.
    filled: Calls<Value>,
    seen: Seen,
}

impl LoginsClient {
    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

/// A client paired with host-1, whose connection answers `answer` for logins.
async fn client_with_logins(
    answer: impl Fn() -> anyhow::Result<Option<Value>> + Send + Sync + 'static,
) -> LoginsClient {
    let asked = Arc::new(AtomicUsize::new(0));
    let filled = Calls::<Value>::default();
    let settings: Arc<Mutex<Option<Arc<FakeSettings>>>> = Arc::default();
    // What the app does: the patch goes into Settings.
    let fill: FillLoginsFn = Arc::new(
        with!([filled, settings] move |patch: ScrapersSettingsPatch| {
            filled.push(js(&patch));
            let settings = settings.lock().clone().unwrap();
            settings.set(|x| patch.apply_to(&mut x.scrapers));
        }),
    );
    let s = setup(Options {
        secrets: Some(paired(&temp_dir()).await),
        fill_logins: Some(fill),
        settings: patch(|x| x.scrapers.thegamesdb.api_key = "my-own-key".to_string()),
        io: to_host(Conn {
            logins: answers(with!([asked] move |()| {
                asked.fetch_add(1, Ordering::SeqCst);
                answer()
            })),
            ..Default::default()
        }),
        ..Default::default()
    })
    .await;
    *settings.lock() = Some(s.settings.clone());
    let seen = s.seen(PlayOutEventName::StreamingLogins);
    LoginsClient {
        s,
        asked,
        filled,
        seen,
    }
}

#[test]
fn as_client_takes_the_host_s_logins_for_the_services_it_has_none_of_once() {
    run(async {
        let c = client_with_logins(|| {
            Ok(Some(json!({
                "steamgriddb": { "apiKey": "fake-key-1" },
                "thegamesdb": { "apiKey": "fake-key-2" },
                "steam": { "apiKey": "fake-key-3", "steamId64": "76561190000000000" }
            })))
        })
        .await;
        c.s.refreshed().await;
        until(|| !c.seen.is_empty()).await;
        // Not TheGamesDB: this PC has its own key.
        assert_eq!(
            c.filled.list(),
            [json!({
                "steamgriddb": { "apiKey": "fake-key-1" },
                "steam": { "apiKey": "fake-key-3", "steamId64": "76561190000000000" }
            })]
        );
        assert_eq!(
            c.seen.list(),
            [json!({ "hostName": "Living Room", "services": ["SteamGridDB", "Steam"] })]
        );
        let scrapers = c.s.settings.now().scrapers;
        assert_eq!(scrapers.thegamesdb.api_key, "my-own-key");
        assert_eq!(scrapers.steamgriddb.api_key, "fake-key-1");

        // The next refresh asks again, but this PC has them now: nothing more is filled or shown.
        let asked = c.asked();
        c.s.service.refresh_remote_library().await;
        until(|| c.asked() > asked).await;
        later(50).await;
        assert_eq!(c.filled.len(), 1);
        assert_eq!(c.seen.len(), 1);
    });
}

#[test]
fn as_client_nothing_is_filled_when_the_host_shares_none_403_404_read_as_null() {
    run(async {
        let c = client_with_logins(|| Ok(None)).await;
        c.s.refreshed().await;
        until(|| c.asked() > 0).await;
        later(50).await;
        assert!(c.filled.is_empty());
        assert!(c.seen.is_empty());
    });
}

#[test]
fn as_client_a_failed_logins_request_leaves_the_library_online() {
    run(async {
        let c =
            client_with_logins(|| Err(HostRequestError::new(500, "internal", None).into())).await;
        c.s.refreshed().await;
        until(|| c.asked() > 0).await;
        later(50).await;
        assert!(c.filled.is_empty());
        assert_has(c.s.host().await, json!({ "online": true }));
    });
}

/// Notes each patch, without filling it in.
fn noting(filled: &Calls<Value>) -> Option<FillLoginsFn> {
    let filled = filled.clone();
    Some(Arc::new(move |patch| filled.push(js(&patch))))
}

#[test]
fn as_client_takes_them_right_after_pairing() {
    run(async {
        let conn = Conn {
            logins: answers(|()| {
                Ok(Some(
                    json!({ "igdb": { "clientId": "fake-id", "clientSecret": "fake-secret" } }),
                ))
            }),
            ..Default::default()
        };
        let filled = Calls::<Value>::default();
        let s = setup(Options {
            fill_logins: noting(&filled),
            io: PartialStreamingIo {
                host_client: pairing_clients(
                    vec![("192.168.1.5", conn)],
                    Some(pair_response("host-1", "Living Room")),
                ),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        let seen = s.seen(PlayOutEventName::StreamingLogins);
        s.start().await;
        s.service.pair_host("192.168.1.5", "1234").await.unwrap();
        until(|| !seen.is_empty()).await;
        let expected = json!({ "igdb": { "clientId": "fake-id", "clientSecret": "fake-secret" } });
        assert!(filled.any(|patch| *patch == expected));
        assert_eq!(
            seen.list(),
            [json!({ "hostName": "Living Room", "services": ["IGDB"] })]
        );
    });
}

#[test]
fn as_client_takes_nothing_from_a_host_that_is_also_its_client() {
    run(async {
        let secrets = paired(&temp_dir()).await;
        also_client(&secrets).await;
        let asked = Arc::new(AtomicUsize::new(0));
        let filled = Calls::<Value>::default();
        let s = setup(Options {
            secrets: Some(secrets),
            fill_logins: noting(&filled),
            io: to_host(Conn {
                logins: answers(with!([asked] move |()| {
                    asked.fetch_add(1, Ordering::SeqCst);
                    Ok(Some(json!({ "steamgriddb": { "apiKey": "fake-key-1" } })))
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await;
        s.refreshed().await;
        later(50).await;
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert!(filled.is_empty());
    });
}

// --- first start -------------------------------------------------------------------------------------------------------

/// The network's hosts; `looked` counts the lookups.
fn network(looked: &Arc<AtomicUsize>, hosts: Vec<FoundHost>) -> PartialStreamingIo {
    let looked = looked.clone();
    PartialStreamingIo {
        discover_hosts: Some(Arc::new(move |_| {
            looked.fetch_add(1, Ordering::SeqCst);
            let hosts = hosts.clone();
            Box::pin(async move { hosts })
        })),
        ..Default::default()
    }
}

#[test]
fn looks_for_nothing_when_it_is_not_the_first_start() {
    run(async {
        let looked = Arc::new(AtomicUsize::new(0));
        for first_start in [None, Some(false)] {
            let s = setup(Options {
                first_start,
                io: network(&looked, vec![found("host-2", "192.168.1.6")]),
                ..Default::default()
            })
            .await;
            assert_eq!(s.service.first_start_hosts().await, []);
        }
        assert_eq!(looked.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn looks_for_nothing_when_a_host_is_already_paired() {
    run(async {
        let looked = Arc::new(AtomicUsize::new(0));
        let s = setup(Options {
            first_start: Some(true),
            secrets: Some(paired(&temp_dir()).await),
            io: PartialStreamingIo {
                host_client: clients(Vec::new()),
                ..network(&looked, vec![found("host-2", "192.168.1.6")])
            },
            ..Default::default()
        })
        .await;
        assert_eq!(s.service.first_start_hosts().await, []);
        assert_eq!(looked.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn offers_the_network_s_hosts_looking_once_however_often_it_is_asked() {
    run(async {
        let looked = Arc::new(AtomicUsize::new(0));
        let hosts = vec![
            found("host-1", "192.168.1.5"),
            found("host-2", "192.168.1.6"),
        ];
        let s = setup(Options {
            first_start: Some(true),
            io: network(&looked, hosts),
            ..Default::default()
        })
        .await;
        let (a, b) = tokio::join!(s.service.first_start_hosts(), s.service.first_start_hosts());
        let expected = json!([
            {
                "id": "host-1",
                "name": "Living Room",
                "address": "192.168.1.5",
                "port": 47900,
                "paired": false
            },
            {
                "id": "host-2",
                "name": "Office",
                "address": "192.168.1.6",
                "port": 47900,
                "paired": false
            }
        ]);
        assert_eq!(js(a), expected);
        assert_eq!(js(b), expected);
        assert_eq!(js(s.service.first_start_hosts().await), expected);
        assert_eq!(looked.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn offers_nothing_more_once_a_host_is_paired_without_looking_again() {
    run(async {
        let looked = Arc::new(AtomicUsize::new(0));
        let s = setup(Options {
            first_start: Some(true),
            io: PartialStreamingIo {
                host_client: pairing_clients(
                    vec![("192.168.1.6", Conn::default())],
                    Some(pair_response("host-2", "Office")),
                ),
                ..network(&looked, vec![found("host-2", "192.168.1.6")])
            },
            ..Default::default()
        })
        .await;
        let hosts = s.service.first_start_hosts().await;
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].id, "host-2");
        s.service.pair_host("192.168.1.6", "1234").await.unwrap();
        assert_eq!(s.service.first_start_hosts().await, []);
        assert_eq!(looked.load(Ordering::SeqCst), 1);
    });
}

// PORT-NOTE: the TS lookup could reject (EADDRINUSE); the Rust one has no error to give, so what fails here is the
// lookup's own task (a panic).
#[test]
fn answers_an_empty_list_when_looking_fails() {
    run(async {
        let s = setup(Options {
            first_start: Some(true),
            io: PartialStreamingIo {
                discover_hosts: Some(Arc::new(|_| Box::pin(async { panic!("EADDRINUSE") }))),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        assert_eq!(s.service.first_start_hosts().await, []);
    });
}

// --- pairing and the Emulation folder ----------------------------------------------------------------------------------

/// A PC with an Emulation folder that can pair with this host.
fn pairing_with(conn: Conn) -> Options {
    Options {
        emulation_dir: Some(temp_dir()),
        io: PartialStreamingIo {
            host_client: pairing_clients(
                vec![("192.168.1.5", conn)],
                Some(pair_response("host-1", "Living Room")),
            ),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn syncs_the_emulation_folder_with_a_new_host_right_after_pairing_not_at_the_next_refresh() {
    run(async {
        let emulation = FakeEmulation::empty_host_folder();
        let s = setup(pairing_with(Conn {
            emulation: emulation.clone(),
            ..Default::default()
        }))
        .await;
        s.start().await;
        // No host yet: nothing synced at start.
        later(50).await;
        assert_eq!(emulation.asked(), 0);
        s.service.pair_host("192.168.1.5", "1234").await.unwrap();
        // No refresh asked for: the pairing alone starts the pass.
        until(|| emulation.asked() > 0).await;
        wait_for(
            || s.host(),
            |host| host["emulationSync"]["state"] == "synced",
        )
        .await;
    });
}

#[test]
fn does_not_sync_after_pairing_with_the_setting_off() {
    run(async {
        let emulation = Arc::new(FakeEmulation::default());
        let libraries = Arc::new(AtomicUsize::new(0));
        let conn = Conn {
            emulation: emulation.clone(),
            library: answers(with!([libraries] move |()| {
                libraries.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            })),
            ..Default::default()
        };
        let s = setup(Options {
            settings: patch(|x| x.streaming.sync_emulation = false),
            ..pairing_with(conn)
        })
        .await;
        s.start().await;
        s.service.pair_host("192.168.1.5", "1234").await.unwrap();
        until(|| libraries.load(Ordering::SeqCst) > 0).await;
        later(50).await;
        assert_eq!(emulation.asked(), 0);
    });
}

// --- offered_metadata --------------------------------------------------------------------------------------------------

fn portal() -> Game {
    game(json!({
        "id": "steam:620",
        "source": "steam",
        "externalId": "620",
        "platformId": "pc",
        "title": "Portal 2",
        "metadata": { "genres": ["Scraped"], "developers": ["Valve"] },
        "user": {
            "titleOverride": "My Portal",
            "metadataEdits": { "genres": ["Private"], "description": "My notes" }
        }
    }))
}

#[test]
fn lays_the_cloud_over_the_scraped_metadata_never_this_pc_s_own_edits() {
    let base = portal();
    let cloud = serde_json::from_value(json!({ "developers": ["Valve Corporation"] })).unwrap();
    let offered = js(offered_metadata(&base, Some(&cloud)));
    assert_eq!(offered["metadata"]["genres"], json!(["Scraped"]));
    assert_eq!(
        offered["metadata"]["developers"],
        json!(["Valve Corporation"])
    );
    assert_lacks(&offered["metadata"], "description");
    assert_lacks(&offered["user"], "metadataEdits");
    // the stored game is untouched
    assert_eq!(
        js(&base)["user"]["metadataEdits"]["genres"],
        json!(["Private"])
    );
}

#[test]
fn offers_the_scraped_metadata_as_it_is_without_a_cloud_entry() {
    let base = portal();
    assert_eq!(offered_metadata(&base, None).metadata, base.metadata);
}
