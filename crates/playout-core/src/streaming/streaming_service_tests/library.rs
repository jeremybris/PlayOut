//! The hosts' games on this PC: over the internet, one way, with this PC's edits and recompilations; Scan; what is copied
//! from a host; and the Emulation folder's sync.

use super::super::emulation_sync::SyncRefused;
use super::super::remote_library::is_media_revision;
use super::super::streaming_service::ImportFromHostUpdate;
use super::support::*;
use playout_shared::types::{GameRecompInfo, RemoteLibrary};

/// Steam games of these titles, as a host offers them.
fn offer_of(titles: &[&str]) -> Vec<Value> {
    let games = titles.iter().enumerate();
    games
        .map(|(i, title)| {
            offered(json!({ "id": format!("steam:{}", i + 1), "source": "steam", "title": title }))
        })
        .collect()
}

fn titles(library: &RemoteLibrary) -> Vec<&str> {
    library.games.iter().map(|g| g.title.as_str()).collect()
}

// --- the library over the internet, one way, and Scan ------------------------------------------------------------------

#[test]
fn matches_host_only_games_with_this_pc_s_recompilation_catalogs_filters_recompilations() {
    run(async {
        let dir = temp_dir();
        let hosts_match = json!({
            "titleKey": "pc:host",
            "count": 9,
            "installed": ["x"],
            "preferred": "x",
            "updatedAt": ""
        });
        let mine = json!({
            "titleKey": "n64:doom 64",
            "count": 2,
            "installed": [],
            "preferred": "a",
            "updatedAt": ""
        });
        let with_match = |id: &str, title: &str| {
            offered(json!({
                "id": id,
                "source": "steam",
                "title": title,
                "metadata": { "recomp": hosts_match }
            }))
        };
        let offer = vec![
            offered(json!({ "id": "steam:1", "source": "steam", "title": "Doom 64" })),
            with_match("steam:2", "Celeste"),
            with_match("steam:3", "Unknown Yet"),
        ];
        let loaded = Arc::new(AtomicBool::new(false));
        let info: GameRecompInfo = serde_json::from_value(mine.clone()).unwrap();
        let s = setup(Options {
            secrets: Some(paired(&dir).await),
            data_dir: Some(dir),
            io: to_host(Conn {
                library: library_of(offer),
                ..Default::default()
            }),
            recomp_for: Some(with!([loaded] Arc::new(move |g| {
                match g.title.as_str() {
                    _ if !loaded.load(Ordering::SeqCst) => None,
                    "Doom 64" => Some(Some(info.clone())),
                    "Unknown Yet" => None,
                    _ => Some(None),
                }
            }))),
            ..Default::default()
        })
        .await;
        s.start().await;
        let recomp_of = |library: &RemoteLibrary, title: &str| {
            let game = library.games.iter().find(|g| g.title == title).unwrap();
            js(&game.metadata.recomp)
        };
        let lib = s.service.refresh_remote_library().await;
        // Catalogs not loaded yet: none (a host's own match never comes through: its installed versions are not ours).
        assert_eq!(recomp_of(&lib, "Doom 64"), Value::Null);
        assert_eq!(recomp_of(&lib, "Celeste"), Value::Null);
        // Loaded: this PC's match.
        loaded.store(true, Ordering::SeqCst);
        let libraries = s.seen(PlayOutEventName::StreamingLibrary);
        emit(&s, PlayOutEventName::RecompChanged, json!({ "ids": [] }));
        until(|| !libraries.is_empty()).await;
        let lib = s.service.remote_library().await;
        assert_same(recomp_of(&lib, "Doom 64"), mine);
        assert_eq!(recomp_of(&lib, "Celeste"), Value::Null);
        assert_eq!(recomp_of(&lib, "Unknown Yet"), Value::Null);
    });
}

#[test]
fn shows_host_only_games_through_this_pc_s_edits_and_builds_them_again_when_an_edit_is_saved() {
    run(async {
        let dir = temp_dir();
        let suffix = Arc::new(Mutex::new(""));
        let notify: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>> = Arc::default();
        let s = setup(Options {
            secrets: Some(paired(&dir).await),
            data_dir: Some(dir),
            io: to_host(Conn {
                library: library_of(offer_of(&["Hades", "Celeste"])),
                ..Default::default()
            }),
            library: LibraryParts {
                view_remote: Some(with!([suffix] Arc::new(move |mut g: Game| {
                    let title = format!("{}{}", g.title, *suffix.lock());
                    g.user = serde_json::from_value(json!({ "titleOverride": title })).unwrap();
                    g
                }))),
                on_remote_view_change: Some(with!([notify] Arc::new(move |listener| {
                    *notify.lock() = Some(listener);
                    let notify = notify.clone();
                    Box::new(move || *notify.lock() = None)
                }))),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        s.start().await;
        let lib = s.service.refresh_remote_library().await;
        let hades = lib.games.iter().find(|g| g.title == "Hades").unwrap();
        assert_eq!(hades.user.title_override.as_deref(), Some("Hades"));
        // The host's own copy (the Edit sheet's "scraped" layer) has none of this PC's edits.
        let base = s.service.remote_game_base(&hades.id).await.unwrap();
        assert_eq!(js(&base.user), json!({}));
        assert!(s
            .service
            .remote_game_base("remote:host-1:nope")
            .await
            .is_none());
        // A saved edit shows at once (no request to the host).
        *suffix.lock() = " (mine)";
        let libraries = s.seen(PlayOutEventName::StreamingLibrary);
        let saved = notify.lock().clone().expect("the service listens");
        saved();
        assert_eq!(libraries.len(), 1);
        let library = s.service.remote_library().await;
        let shown = library.games.iter().find(|g| g.id == hades.id).unwrap();
        assert_eq!(shown.user.title_override.as_deref(), Some("Hades (mine)"));
    });
}

#[test]
fn keeps_a_host_s_last_games_when_it_stops_answering_and_shows_them_after_a_restart() {
    run(async {
        let dir = temp_dir();
        let up = Arc::new(AtomicBool::new(true));
        let s = setup(Options {
            secrets: Some(paired(&dir).await),
            data_dir: Some(dir.clone()),
            io: to_host(Conn {
                info: answers(with!([up] move |()| {
                    if !up.load(Ordering::SeqCst) {
                        anyhow::bail!("ETIMEDOUT");
                    }
                    Ok(host_info())
                })),
                library: library_of(offer_of(&["Hades", "Celeste"])),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await;
        s.start().await;
        assert_eq!(s.service.refresh_remote_library().await.games.len(), 2);
        up.store(false, Ordering::SeqCst);
        let stale = s.service.refresh_remote_library().await;
        assert_eq!(titles(&stale), ["Hades", "Celeste"]);
        // Marked as what the host offered when last reached.
        assert_eq!(js(&stale.games[0])["remote"]["offline"], true);
        assert_has(s.host().await, json!({ "online": false }));
        // The offer is written in the background after the fetch: the restart below must find it on disk.
        let saved = dir.join("offers").join("host-1.json");
        until(|| saved.exists()).await;

        // A restart away from the host: its last games show at once, from disk.
        let again = setup(Options {
            secrets: Some(paired(&temp_dir()).await),
            data_dir: Some(dir),
            io: PartialStreamingIo {
                host_client: clients(Vec::new()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        again.start().await;
        assert_eq!(
            titles(&again.service.remote_library().await),
            ["Hades", "Celeste"]
        );
    });
}

#[test]
fn takes_no_games_from_a_computer_that_is_also_its_client_and_will_not_pair_the_other_way() {
    run(async {
        let secrets = paired(&temp_dir()).await;
        also_client(&secrets).await;
        let calls = Calls::<String>::default();
        let conn = Conn {
            library: answers(with!([calls] move |()| {
                calls.push("library");
                Ok(offer_of(&["Hades"]))
            })),
            unpair: answers(with!([calls] move |()| {
                calls.push("unpair");
                Ok(())
            })),
            ..Default::default()
        };
        let s = setup(Options {
            secrets: Some(secrets),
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
        s.start().await;
        assert!(s.service.refresh_remote_library().await.games.is_empty());
        calls.assert_lacks("library");
        assert_match(
            s.host().await["error"].as_str().unwrap(),
            "also a client of this PC",
        );
        assert_fails(
            s.service.pair_host("192.168.1.5", "1234").await,
            "client of this PC",
        );
        calls.assert_has("unpair");
    });
}

#[test]
fn a_client_s_scan_has_the_host_rescan_waits_for_it_then_takes_its_new_games() {
    run(async {
        let polls = Arc::new(AtomicUsize::new(0));
        // The second question finds the scan done.
        let conn = Conn {
            library: answers(with!([polls] move |()| {
                let scanned = polls.load(Ordering::SeqCst) >= 2;
                Ok(offer_of(if scanned { &["Hades", "Celeste"] } else { &["Hades"] }))
            })),
            scan_running: answers(with!([polls] move |()| {
                Ok(polls.fetch_add(1, Ordering::SeqCst) + 1 < 2)
            })),
            ..Default::default()
        };
        let s = setup(Options {
            secrets: Some(paired(&temp_dir()).await),
            io: to_host(conn),
            ..Default::default()
        })
        .await;
        s.start().await;
        assert_eq!(s.service.refresh_remote_library().await.games.len(), 1);
        s.service.scan_hosts().await;
        assert_eq!(polls.load(Ordering::SeqCst), 2);
        assert_eq!(
            titles(&s.service.remote_library().await),
            ["Hades", "Celeste"]
        );
    });
}

#[test]
fn sets_a_host_s_internet_address_refusing_a_local_one() {
    run(async {
        let s = setup(Options {
            secrets: Some(paired(&temp_dir()).await),
            io: PartialStreamingIo {
                host_client: clients(Vec::new()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        s.start().await;
        let set = |address| s.service.set_host_address("host-1", address);
        assert_fails(set(Some("192.168.1.99")).await, "local network");
        // One port for both addresses: a different one outside would break the local one.
        assert_fails(set(Some("home.example.net:47950")).await, "port 47900");
        let status = set(Some("home.example.net")).await.unwrap();
        assert_has(
            &status.client.hosts[0],
            json!({ "wanAddress": "home.example.net", "port": 47900 }),
        );
        let status = set(None).await.unwrap();
        assert_eq!(status.client.hosts[0].wan_address, None);
    });
}

#[test]
fn looks_up_this_pc_s_internet_address_when_the_router_forwards_nothing_automatically() {
    run(async {
        let calls = Calls::default();
        let fakes = host_io(&calls);
        let s = setup(Options {
            calls,
            io: PartialStreamingIo {
                upnp: no_upnp(),
                public_ip: Some(Arc::new(|| {
                    Box::pin(async { Some("203.0.113.7".to_string()) })
                })),
                ..fakes.io
            },
            settings: hosting_on(),
            ..Default::default()
        })
        .await;
        s.start().await;
        s.service.idle().await;
        assert_has(
            s.service.status().await.host.port_forwarding,
            json!({ "state": "unavailable", "externalIp": "203.0.113.7" }),
        );
    });
}

// --- copying from the hosts --------------------------------------------------------------------------------------------

type Imports = Calls<(String, ImportFromHostUpdate)>;

fn importing(imports: &Imports) -> Option<ImportFn> {
    let imports = imports.clone();
    Some(Arc::new(move |game_id, update| {
        imports.push((game_id.to_string(), update));
        Box::pin(async { Ok(()) })
    }))
}

/// Everything there is to copy was copied.
fn copied(progress: &Seen, from: usize) -> bool {
    progress.len() > from && progress.last().is_some_and(|p| p["total"] == 0)
}

#[test]
fn fills_this_pc_s_own_games_from_the_host_s_copy_and_fetches_every_host_game_s_art_covers_first() {
    run(async {
        let offer = vec![
            offered(json!({
                "id": "steam:1",
                "source": "steam",
                "title": "Hades",
                "metadata": {
                    "description": "Escape the underworld.",
                    "genres": ["Roguelike"],
                    "hltb": { "main": 22 },
                    // An IGDB score comes with the review scores sync instead (keyed and dated for this PC's copy).
                    "reviewScore": {
                        "source": "igdb",
                        "score": 93,
                        "updatedAt": "2026-10-01T00:00:00.000Z"
                    }
                },
                "mediaKinds": ["cover", "logo"]
            })),
            offered(json!({
                "id": "steam:2",
                "source": "steam",
                "title": "Celeste",
                "mediaKinds": ["hero", "cover"]
            })),
        ];
        let asked = Calls::<String>::default();
        // This PC has Hades already, with its own logo and genres but no cover or description.
        let mine = game(json!({
            "id": "steam:1",
            "source": "steam",
            "title": "Hades",
            "metadata": { "genres": ["Action"] },
            "media": { "logo": "media://cache/steam_1/logo.png" }
        }));
        let imports = Imports::default();
        let s = setup(Options {
            secrets: Some(paired(&temp_dir()).await),
            games: vec![mine].into(),
            import_from_host: importing(&imports),
            io: to_host(Conn {
                library: library_of(offer),
                media: answers(with!([asked] move |(game_id, kind)| {
                    asked.push(format!("{game_id}/{kind}"));
                    Ok(png())
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await;
        let progress = s.seen(PlayOutEventName::HostSyncProgress);
        s.refreshed().await;
        until(|| copied(&progress, 1)).await;
        assert_eq!(imports.len(), 1);
        let (game_id, update) = imports.at(0);
        assert_eq!(game_id, "steam:1");
        // Only what this PC lacks: the description and times, not its own genres; the cover, not its own logo.
        assert_same(
            &update.metadata,
            json!({ "description": "Escape the underworld.", "hltb": { "main": 22 } }),
        );
        let kinds: Vec<_> = update.art.iter().map(|a| a.kind.as_str()).collect();
        assert_eq!(kinds, ["cover"]);
        // The host-only game's art, every kind it has (fetched several at once).
        let mut celeste = sorted(asked.list());
        celeste.retain(|a| a.starts_with("steam:2/"));
        assert_eq!(celeste, ["steam:2/cover", "steam:2/hero"]);
        // One game filled and two images fetched.
        assert!(progress.any(|p| p["total"] == 3));
    });
}

// A Game Mag Ratings score.

#[test]
fn is_not_copied_every_pc_reads_game_mag_ratings_itself() {
    run(async {
        let offer = offered(json!({
            "id": "steam:1",
            "source": "steam",
            "title": "Hades",
            "metadata": {
                "description": "Escape the underworld.",
                "reviewScore": {
                    "source": "gmr",
                    "score": 91,
                    "count": 6,
                    "gmrAt": "2026-10-01T00:00:00.000Z",
                    "updatedAt": "2026-10-01T00:00:00.000Z"
                }
            }
        }));
        let imports = Imports::default();
        let s = setup(Options {
            secrets: Some(paired(&temp_dir()).await),
            games: vec![steam("steam:1", "Hades")].into(),
            import_from_host: importing(&imports),
            io: to_host(Conn {
                library: library_of(vec![offer]),
                media: answers(|_| Ok(png())),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await;
        let progress = s.seen(PlayOutEventName::HostSyncProgress);
        s.refreshed().await;
        until(|| copied(&progress, 1)).await;
        assert_eq!(imports.len(), 1);
        assert_same(
            &imports.at(0).1.metadata,
            json!({ "description": "Escape the underworld." }),
        );
    });
}

// An image the host lists anew but does not serve.

#[test]
fn is_asked_for_once_not_on_every_pass_while_the_earlier_image_stands_in_for_it() {
    run(async {
        let rev = Arc::new(Mutex::new("1"));
        let serves = Arc::new(AtomicBool::new(true));
        let asked = Calls::<String>::default();
        let s = setup(Options {
            secrets: Some(paired(&temp_dir()).await),
            io: to_host(Conn {
                library: answers(with!([rev] move |()| {
                    Ok(vec![offered(json!({
                        "id": "steam:2",
                        "source": "steam",
                        "title": "Celeste",
                        "mediaKinds": ["cover"],
                        "mediaRevs": { "cover": *rev.lock() }
                    }))])
                })),
                media: answers(with!([asked, serves] move |(game_id, kind)| {
                    asked.push(format!("{game_id}/{kind}"));
                    Ok(if serves.load(Ordering::SeqCst) { png() } else { None })
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await;
        let progress = s.seen(PlayOutEventName::HostSyncProgress);
        let pass = || async {
            let from = progress.len();
            s.service.refresh_remote_library().await;
            until(|| copied(&progress, from)).await;
        };
        let cover = |rev| s.service.remote_media("host-1", "steam:2", "cover", rev);
        s.start().await;
        pass().await;
        assert_eq!(asked.list(), ["steam:2/cover"]);
        let first = cover(Some("1")).await.unwrap();
        assert_match(&text(&first), r"-cover\.v1\.png$");
        assert!(is_media_revision(&text(&first), Some("1")));
        // The host matched the game again (another cover) but cannot serve it right now.
        *rev.lock() = "2";
        serves.store(false, Ordering::SeqCst);
        pass().await;
        assert_eq!(asked.len(), 2);
        // The card still shows the earlier image, known to be a stand-in (media_protocol does not let it be cached).
        let shown = cover(Some("2")).await.unwrap();
        assert_eq!(shown, first);
        assert!(!is_media_revision(&text(&shown), Some("2")));
        let before = asked.len();
        pass().await;
        pass().await;
        assert_eq!(asked.len(), before);
    });
}

// Only for the same game.

#[test]
fn never_fills_a_game_from_another_store_s_game_of_the_same_title_when_a_year_is_unknown() {
    run(async {
        let offer = offered(json!({
            "id": "steam:379720",
            "source": "steam",
            "title": "DOOM",
            "metadata": { "description": "The 2016 one.", "releaseDate": "2016-05-13" },
            "mediaKinds": ["cover"]
        }));
        // This PC's DOOM is GOG's 1993 game, not looked up yet (no year).
        let mine = game(json!({ "id": "gog:doom", "source": "gog", "title": "DOOM" }));
        let imports = Imports::default();
        let s = setup(Options {
            secrets: Some(paired(&temp_dir()).await),
            games: vec![mine].into(),
            import_from_host: importing(&imports),
            io: to_host(Conn {
                library: library_of(vec![offer]),
                media: answers(|_| Ok(png())),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await;
        s.start().await;
        let remote = js(s.service.refresh_remote_library().await);
        assert!(remote["alsoOnHost"].get("gog:doom").is_some());
        later(50).await;
        assert!(imports.is_empty());
    });
}

// --- the Emulation folder sync -----------------------------------------------------------------------------------------

#[test]
fn the_host_answers_only_with_the_setting_on_and_no_game_running() {
    run(async {
        let emu = temp_dir();
        write(under(&emu, "saves/a.srm"), "save");
        write(under(&emu, "roms/game.chd"), "rom");
        let (s, handlers) = host_pc(Options {
            emulation_dir: Some(emu),
            ..Default::default()
        })
        .await;
        let ctx = ctx_named("client-1", "Laptop", "192.168.1.30");
        let refusal = || async {
            let err = handlers.emulation_manifest(&ctx).await.unwrap_err();
            let refused = err.downcast_ref::<SyncRefused>().expect("a refusal");
            (refused.status, refused.code.to_string())
        };
        let manifest = handlers.emulation_manifest(&ctx).await.unwrap();
        let files: Vec<_> = manifest.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(files, ["saves/a.srm"]);

        s.launcher.set_running(Some("rom:psx:x"));
        assert_eq!(refusal().await, (409, "busy".to_string()));
        s.launcher.set_running(None);
        s.settings.set(|x| x.streaming.sync_emulation = false);
        assert_eq!(refusal().await, (403, "sync-off".to_string()));
    });
}

/// A PC with an Emulation folder, paired with this host.
async fn emulation_client(emulation: &Arc<FakeEmulation>) -> Setup {
    setup(Options {
        secrets: Some(paired(&temp_dir()).await),
        emulation_dir: Some(temp_dir()),
        io: to_host(Conn {
            emulation: emulation.clone(),
            ..Default::default()
        }),
        ..Default::default()
    })
    .await
}

#[test]
fn a_client_syncs_with_each_reachable_host_after_a_refresh_and_reports_how_it_went() {
    run(async {
        let emulation = FakeEmulation::empty_host_folder();
        let s = emulation_client(&emulation).await;
        s.refreshed().await;
        until(|| emulation.asked() > 0).await;
        wait_for(
            || s.host(),
            |host| {
                has(
                    &host["emulationSync"],
                    json!({ "state": "synced", "last": { "downloaded": 0, "uploaded": 0 } }),
                )
            },
        )
        .await;

        // The host refusing (a game running there) is shown as waiting, not as an error.
        *emulation.refuses.lock() = Some(HostRequestError::new(409, "busy", None));
        s.service.refresh_remote_library().await;
        wait_for(
            || s.host(),
            |host| {
                let sync = &host["emulationSync"];
                let waiting = json!({
                    "state": "waiting",
                    "message": "a game is running on Living Room"
                });
                has(sync, waiting) && sync.get("lastSync").is_some()
            },
        )
        .await;
    });
}

#[test]
fn a_client_does_not_sync_while_a_game_runs_on_it() {
    run(async {
        let emulation = Arc::new(FakeEmulation::default());
        let s = emulation_client(&emulation).await;
        s.launcher.set_running(Some("rom:psx:x"));
        s.refreshed().await;
        wait_for(
            || s.host(),
            |host| has(&host["emulationSync"], json!({ "state": "waiting" })),
        )
        .await;
        assert_eq!(emulation.asked(), 0);
    });
}
