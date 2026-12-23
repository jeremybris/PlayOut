//! The client side: the hosts' games, how a host is found and kept, the copy of a ROM game, and the stream itself. The
//! downloads that stop, wait and go on are in `transfers`.

use super::super::streaming_service::{RETRY_FIRST_MS, RETRY_MAX_MS};
use super::support::*;
use crate::services::library_service::{ApplyMetadataOptions, ApplyMetadataUpdate};

mod transfers;

const MMX: &str = "remote:host-1:rom:snes:mmx";

/// host-1 offers these games, and each has the file `path` with this content.
fn one_file_host(offer: Vec<Value>, path: &'static str, content: &'static [u8]) -> Conn {
    Conn {
        library: library_of(offer),
        rom_files: files_of(&[(path, content.len() as u64)]),
        download_file: hook(move |file: FileRequest| async move { file.send(content).await }),
        ..Default::default()
    }
}

fn mega_man_x() -> Value {
    let mut game = offered_rom("rom:snes:mmx", "Mega Man X", "snes/Mega Man X.sfc");
    game["sizeBytes"] = json!(10);
    game
}

#[test]
fn builds_the_remote_library_from_the_hosts_that_answer_and_rebuilds_it_on_library_changes() {
    run(async {
        let secrets = paired_secrets(
            &temp_dir(),
            &[("host-1", "192.168.1.5"), ("host-2", "192.168.1.6")],
        )
        .await;
        let offer = vec![
            offered(json!({ "id": "steam:1", "source": "steam", "title": "Hades" })),
            offered(json!({ "id": "steam:2", "source": "steam", "title": "Celeste" })),
        ];
        let s = setup(Options {
            games: vec![steam("steam:1", "Hades")].into(),
            secrets: Some(secrets),
            io: to_host(Conn {
                library: library_of(offer),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await;
        let libraries = s.seen(PlayOutEventName::StreamingLibrary);
        let host_ids = |hosts: &Value| -> Vec<String> {
            let hosts = hosts.as_array().unwrap().iter();
            hosts
                .map(|i| i["hostId"].as_str().unwrap().to_string())
                .collect()
        };
        s.start().await;
        let remote = js(s.service.refresh_remote_library().await);
        assert_eq!(remote["games"].as_array().unwrap().len(), 1);
        assert_eq!(remote["games"][0]["id"], "remote:host-1:steam:2");
        assert_eq!(host_ids(&remote["alsoOnHost"]["steam:1"]), ["host-1"]);
        let hosts = s.service.status().await.client.hosts;
        let host = |id: &str| js(hosts.iter().find(|h| h.id == id).unwrap());
        assert_has(host("host-1"), json!({ "online": true, "games": 2 }));
        assert_has(host("host-2"), json!({ "online": false }));
        assert_match(host("host-2")["error"].as_str().unwrap(), "offline");

        // The client gets Celeste itself: the remote card goes away without asking the host again.
        s.games.push(steam("steam:2", "Celeste"));
        let before = libraries.len();
        library_changed(&s);
        until(|| libraries.len() > before).await;
        let last = libraries.last().unwrap();
        assert_eq!(last["games"], json!([]));
        assert_eq!(host_ids(&last["alsoOnHost"]["steam:2"]), ["host-1"]);
    });
}

#[test]
fn downloads_a_rom_into_the_rom_folder_rescans_and_reports_the_local_game() {
    run(async {
        let dir = temp_dir();
        let roms_root = dir.join("roms");
        let adopted: Calls<(String, Option<String>)> = Calls::default();
        let s = setup(Options {
            secrets: Some(paired(&dir).await),
            settings: roms_in(&roms_root),
            io: to_host(one_file_host(
                vec![mega_man_x()],
                "snes/Mega Man X.sfc",
                b"0123456789",
            )),
            library: LibraryParts {
                adopt_remote_metadata_edit: Some(with!([adopted] Arc::new(move |id, host_id| {
                    adopted.push((id.to_string(), host_id.map(str::to_string)));
                    true
                }))),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        s.scan.finds(
            &s.games,
            rom("rom:snes:local", "Mega Man X", "snes/Mega Man X.sfc"),
        );
        let progress = s.downloads();
        s.refreshed().await;
        s.download(MMX).await;
        progress.settled().await;
        assert_has(
            progress.last().unwrap(),
            json!({ "state": "done", "installedGameId": "rom:snes:local" }),
        );
        // The user's edit of the host's copy goes with the downloaded game.
        assert_eq!(
            adopted.list(),
            [(
                "rom:snes:local".to_string(),
                Some("rom:snes:mmx".to_string())
            )]
        );
        assert_eq!(read(roms_root.join("snes/Mega Man X.sfc")), "0123456789");
        assert!(s.scan.runs.any(|ids| *ids == Some(vec![SourceId::Rom])));
    });
}

#[test]
fn offers_a_recompilation_only_game_s_original_from_a_host_matched_by_recompilation_title_and_downloads_it(
) {
    run(async {
        let dir = temp_dir();
        let roms_root = dir.join("roms");
        let mut other = offered_rom("rom:snes:other", "Other", "snes/Other.sfc");
        // Another game the recompilation is not for.
        other["sizeBytes"] = json!(5);
        // This PC: the recompilation's own card (no game file).
        let card = game(json!({
            "id": "rom:snes:own",
            "source": "rom",
            "title": "Mega Man X",
            "externalId": "Recompilations/snes:mega man x",
            "installed": false,
            "extra": { "recompOnly": "snes:mega man x" }
        }));
        let applied: Calls<(String, ApplyMetadataUpdate, ApplyMetadataOptions)> = Calls::default();
        let s = setup(Options {
            games: vec![card].into(),
            secrets: Some(paired(&dir).await),
            settings: roms_in(&roms_root),
            io: to_host(one_file_host(
                vec![mega_man_x(), other],
                "snes/Mega Man X.sfc",
                b"0123456789",
            )),
            recomp_for: Some(Arc::new(|g| {
                Some((g.title == "Mega Man X").then(|| {
                    serde_json::from_value(json!({
                        "titleKey": "snes:mega man x",
                        "count": 1,
                        "installed": [],
                        "preferred": "r",
                        "updatedAt": ""
                    }))
                    .unwrap()
                }))
            })),
            library: LibraryParts {
                apply_metadata: Some(with!([applied] Arc::new(move |id, update, options| {
                    applied.push((id.to_string(), update, options))
                }))),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        // The file name does not say what it is: the downloaded game takes the host's title.
        s.scan.finds(
            &s.games,
            rom("rom:snes:local", "mmx-u", "snes/Mega Man X.sfc"),
        );
        let progress = s.downloads();
        s.start().await;
        let lib = js(s.service.refresh_remote_library().await);
        assert_has(
            &lib["recompSources"]["rom:snes:own"],
            json!([{ "hostId": "host-1", "hostGameId": "rom:snes:mmx", "downloadable": true }]),
        );
        // Downloadable by its remote: id whether or not it was folded into the card.
        s.download(MMX).await;
        progress.settled().await;
        assert_has(
            progress.last().unwrap(),
            json!({ "state": "done", "installedGameId": "rom:snes:local" }),
        );
        assert_eq!(read(roms_root.join("snes/Mega Man X.sfc")), "0123456789");
        let expected = (
            "rom:snes:local".to_string(),
            ApplyMetadataUpdate {
                title: Some("Mega Man X".to_string()),
                ..Default::default()
            },
            ApplyMetadataOptions {
                overwrite: Some(true),
                ..Default::default()
            },
        );
        assert!(applied.any(|call| *call == expected));
    });
}

#[derive(Clone)]
struct Imported {
    at: usize,
    game_id: String,
    kinds: Vec<String>,
    metadata: Value,
}

#[test]
fn gives_the_downloaded_rom_the_host_s_cover_and_details_before_it_reports_done() {
    run(async {
        let dir = temp_dir();
        let offer = offered(json!({
            "id": "rom:snes:mmx",
            "source": "rom",
            "title": "Mega Man X",
            "externalId": "snes/Mega Man X.sfc",
            "metadata": { "description": "Maverick hunter." },
            "mediaKinds": ["cover", "hero"],
            "sizeBytes": 3
        }));
        let imported: Calls<Imported> = Calls::default();
        let step = Arc::new(AtomicUsize::new(0));
        let s = setup(Options {
            secrets: Some(paired(&dir).await),
            settings: roms_in(&dir.join("roms")),
            import_from_host: Some(with!([imported, step] Arc::new(move |game_id, update| {
                imported.push(Imported {
                    at: step.fetch_add(1, Ordering::SeqCst),
                    game_id: game_id.to_string(),
                    kinds: sorted(update.art.iter().map(|a| a.kind.as_str())),
                    metadata: js(&update.metadata),
                });
                Box::pin(async { Ok(()) })
            }))),
            io: to_host(Conn {
                media: answers(|_| Ok(png())),
                ..one_file_host(vec![offer], "snes/Mega Man X.sfc", b"rom")
            }),
            ..Default::default()
        })
        .await;
        // The ROM scan adds the downloaded game with no art (no internet lookup has found any yet).
        let games = s.games.clone();
        s.scan.on_run(move || {
            if games.is_empty() {
                games.push(rom("rom:snes:local", "Mega Man X", "snes/Mega Man X.sfc"));
            }
        });
        let progress = s.downloads();
        let done_at: Arc<Mutex<Option<usize>>> = Arc::default();
        drop(s.events.on(
            PlayOutEventName::StreamingDownload,
            with!([done_at, step] move |event| {
                if event.payload_json().unwrap()["state"] == "done" {
                    done_at.lock().get_or_insert_with(|| step.fetch_add(1, Ordering::SeqCst));
                }
            }),
        ));
        s.refreshed().await;
        s.download(MMX).await;
        progress.settled().await;
        assert_has(
            progress.last().unwrap(),
            json!({ "state": "done", "installedGameId": "rom:snes:local" }),
        );
        let mut for_local = imported.list();
        for_local.retain(|i| i.game_id == "rom:snes:local");
        // The cover and details first, on their own; then the other images.
        assert_eq!(for_local[0].kinds, ["cover"]);
        assert_has(
            &for_local[0].metadata,
            json!({ "description": "Maverick hunter." }),
        );
        assert_eq!(for_local[1].kinds, ["hero"]);
        assert_eq!(for_local[1].metadata, json!({}));
        // Copied before the download reported done.
        assert!(for_local[1].at < done_at.lock().unwrap());
    });
}

#[test]
fn scans_once_more_when_the_first_rom_scan_one_already_running_misses_the_download() {
    run(async {
        let dir = temp_dir();
        let s = setup(Options {
            secrets: Some(paired(&dir).await),
            settings: roms_in(&dir.join("roms")),
            io: to_host(one_file_host(
                vec![offered_rom("rom:snes:a", "A", "snes/a.sfc")],
                "snes/a.sfc",
                b"ab",
            )),
            ..Default::default()
        })
        .await;
        let scans = Arc::new(AtomicUsize::new(0));
        let games = s.games.clone();
        s.scan.on_run(with!([scans] move || {
            // The first scan walked the folder before the file was there.
            if scans.fetch_add(1, Ordering::SeqCst) == 1 {
                games.push(rom("rom:snes:local", "A", "snes/a.sfc"));
            }
        }));
        let progress = s.downloads();
        s.refreshed().await;
        s.download("remote:host-1:rom:snes:a").await;
        progress.settled().await;
        assert_has(
            progress.last().unwrap(),
            json!({ "state": "done", "installedGameId": "rom:snes:local" }),
        );
        assert_eq!(scans.load(Ordering::SeqCst), 2);
    });
}

#[test]
fn learns_a_new_lan_address_only_when_the_pinned_host_answers_there() {
    run(async {
        let at = Arc::new(Mutex::new("192.168.1.66"));
        let s = setup(Options {
            secrets: Some(paired(&temp_dir()).await),
            io: PartialStreamingIo {
                // .66 repeats the host's public id and fingerprint but is not the host (no pinned TLS answer); .77 is.
                host_client: clients(vec![("192.168.1.77", Conn::default())]),
                discover_hosts: Some(with!([at] Arc::new(move |_| {
                    let answer = vec![found("host-1", *at.lock())];
                    Box::pin(async move { answer })
                }))),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        s.refreshed().await;
        assert_eq!(s.host().await["lanAddress"], "192.168.1.5");
        *at.lock() = "192.168.1.77";
        s.service.refresh_remote_library().await;
        assert_has(
            s.host().await,
            json!({ "lanAddress": "192.168.1.77", "online": true }),
        );
    });
}

/// host-1, off until `up`; `tries` counts how often it was asked.
fn starting_host(up: &Arc<AtomicBool>, tries: &Arc<AtomicUsize>) -> Conn {
    Conn {
        info: answers(with!([up, tries] move |()| {
            tries.fetch_add(1, Ordering::SeqCst);
            if !up.load(Ordering::SeqCst) {
                anyhow::bail!("connect ETIMEDOUT");
            }
            Ok(host_info())
        })),
        ..Default::default()
    }
}

#[test]
fn asks_a_host_again_at_once_when_it_answers_discovery_at_its_known_address_it_was_still_starting()
{
    run(async {
        // The first try comes while the host's server is still starting; by discovery it is up.
        let up = Arc::new(AtomicBool::new(false));
        let s = setup(Options {
            secrets: Some(paired(&temp_dir()).await),
            io: PartialStreamingIo {
                discover_hosts: Some(with!([up] Arc::new(move |_| {
                    up.store(true, Ordering::SeqCst);
                    Box::pin(async { vec![found("host-1", "192.168.1.5")] })
                }))),
                ..to_host(starting_host(&up, &Arc::default()))
            },
            ..Default::default()
        })
        .await;
        s.refreshed().await;
        assert_has(
            s.host().await,
            json!({ "lanAddress": "192.168.1.5", "online": true }),
        );
    });
}

// Not in the TS tests: a promise that threw always cleared its slot (`.finally`); a task that panics must do so too.
#[test]
fn a_refresh_that_broke_off_does_not_keep_the_next_one_from_running() {
    run(async {
        let breaks = Arc::new(AtomicBool::new(true));
        let s = setup(Options {
            secrets: Some(paired(&temp_dir()).await),
            io: to_host(Conn {
                info: answers(with!([breaks] move |()| {
                    assert!(!breaks.load(Ordering::SeqCst), "broken");
                    Ok(host_info())
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await;
        s.refreshed().await;
        assert_has(s.host().await, json!({ "online": false }));
        breaks.store(false, Ordering::SeqCst);
        s.service.refresh_remote_library().await;
        assert_has(s.host().await, json!({ "online": true }));
    });
}

/// Waits for real work while the clock of the timers stands still.
#[track_caller]
fn settle(mut ok: impl FnMut() -> bool) -> impl std::future::Future<Output = ()> {
    let from = std::panic::Location::caller();
    async move {
        for _ in 0..5000 {
            if ok() {
                return;
            }
            tokio::task::yield_now().await;
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("not settled at {from}");
    }
}

#[test]
fn tries_an_unreachable_host_again_after_30_s_doubling_to_2_minutes_until_it_answers_not_only_every_5_minutes(
) {
    run_paused(async {
        let up = Arc::new(AtomicBool::new(false));
        let tries = Arc::new(AtomicUsize::new(0));
        let s = setup(Options {
            secrets: Some(paired(&temp_dir()).await),
            io: to_host(starting_host(&up, &tries)),
            ..Default::default()
        })
        .await;
        let tries = || tries.load(Ordering::SeqCst);
        s.start().await;
        settle(|| tries() == 1).await;
        later(RETRY_FIRST_MS - 1).await;
        assert_eq!(tries(), 1);
        later(1).await;
        settle(|| tries() == 2).await;
        // Still down: the next try comes after twice as long, then every RETRY_MAX_MS for as long as it takes (a host
        // that waits at the sign-in screen after an update is reached minutes later, not at a 5-minute refresh).
        later(RETRY_FIRST_MS * 2 - 1).await;
        assert_eq!(tries(), 2);
        later(1).await;
        settle(|| tries() == 3).await;
        // (The regular 5-minute refresh may also land in between.)
        for _ in 0..4 {
            let before = tries();
            later(RETRY_MAX_MS).await;
            settle(|| tries() > before).await;
        }
        up.store(true, Ordering::SeqCst);
        later(RETRY_MAX_MS).await;
        let mut online = false;
        for _ in 0..500 {
            online = s.host().await["online"] == true;
            if online {
                break;
            }
            tokio::task::yield_now().await;
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(online);
        // Reached: no more early tries, only the regular refresh.
        let after = tries();
        later(RETRY_FIRST_MS * 4).await;
        assert_eq!(tries(), after);
    });
}

#[test]
fn retries_only_the_unreachable_host_stops_while_asleep_starts_over_at_30_s_on_waking_and_ends_at_quit(
) {
    run_paused(async {
        let secrets = paired_secrets(
            &temp_dir(),
            &[("host-1", "192.168.1.5"), ("host-2", "192.168.1.6")],
        )
        .await;
        let asked = Calls::<String>::default();
        let libraries = Arc::new(AtomicUsize::new(0));
        let on = Conn {
            info: answers(with!([asked] move |()| {
                asked.push("host-1");
                Ok(host_info())
            })),
            library: answers(with!([libraries] move |()| {
                libraries.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            })),
            ..Default::default()
        };
        let off = Conn {
            info: answers(with!([asked] move |()| {
                asked.push("host-2");
                Err(anyhow::anyhow!("connect ETIMEDOUT"))
            })),
            ..Default::default()
        };
        let s = setup(Options {
            secrets: Some(secrets),
            io: PartialStreamingIo {
                host_client: clients(vec![("192.168.1.5", on), ("192.168.1.6", off)]),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        let count = |id: &str| asked.count(|a| a == id);
        let libraries = || libraries.load(Ordering::SeqCst);
        s.start().await;
        settle(|| count("host-1") == 1 && count("host-2") == 1 && libraries() == 1).await;
        let fetched = libraries();
        // The retry asks the switched-off PC again, not the one that answers (nor its games, nor a sync with it).
        later(RETRY_FIRST_MS).await;
        settle(|| count("host-2") == 2).await;
        assert_eq!(count("host-1"), 1);
        assert_eq!(libraries(), fetched);
        // Asleep: no retry.
        s.service.suspend();
        later(RETRY_MAX_MS * 2).await;
        assert_eq!(count("host-2"), 2);
        // Awake: a full refresh at once, then the retries start over at 30 s.
        s.service.resume();
        settle(|| count("host-2") == 3).await;
        later(RETRY_FIRST_MS).await;
        settle(|| count("host-2") == 4).await;
        // Quit: no timer left behind.
        s.service.dispose().await;
        let before = asked.len();
        later(RETRY_MAX_MS * 3).await;
        assert_eq!(asked.len(), before);
    });
}

#[test]
fn keeps_the_host_s_internet_address_current_from_its_info_answer_but_never_a_typed_name() {
    run(async {
        let secrets = paired(&temp_dir()).await;
        let external_ip: Arc<Mutex<Option<&str>>> = Arc::default();
        let s = setup(Options {
            secrets: Some(secrets.clone()),
            io: to_host(Conn {
                info: answers(with!([external_ip] move |()| {
                    let external_ip = external_ip.lock().map(str::to_string);
                    Ok(HostInfo { external_ip, ..host_info() })
                })),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await;
        let wan = || secrets.get().hosts[0].wan_address.clone();
        // Paired on the LAN before the host's port forwarding worked: no internet address yet.
        s.refreshed().await;
        assert_eq!(wan(), None);
        *external_ip.lock() = Some("203.0.113.5");
        s.service.refresh_remote_library().await;
        assert_eq!(wan().as_deref(), Some("203.0.113.5"));
        // The provider handed out a new IP.
        *external_ip.lock() = Some("198.51.100.7");
        s.service.refresh_remote_library().await;
        assert_eq!(s.host().await["wanAddress"], "198.51.100.7");
        // A private or shared (CGNAT) address is never taken.
        *external_ip.lock() = Some("100.64.1.2");
        s.service.refresh_remote_library().await;
        assert_eq!(wan().as_deref(), Some("198.51.100.7"));
        // A name the user typed stays.
        secrets
            .update(Box::new(|d| {
                d.hosts[0].wan_address = Some("home.example.com".to_string())
            }))
            .await
            .unwrap();
        *external_ip.lock() = Some("198.51.100.9");
        s.service.refresh_remote_library().await;
        assert_eq!(wan().as_deref(), Some("home.example.com"));
    });
}
