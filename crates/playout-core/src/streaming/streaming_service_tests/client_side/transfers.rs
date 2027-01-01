//! The client side, second half: downloads in the install queue (waiting, stopped, paused, a host going away), the errors
//! people see, and streaming.

use playout_shared::types::InstallQueueEntryKind;

use super::super::super::host_client::HostRequestError;
use super::super::super::moonlight::{
    MoonlightDisplayMode, MoonlightScreen, MoonlightStreamOptions,
};
use super::super::super::streaming_service::{
    friendly_net_error, host_offline_message, is_host_unreachable, FILES_GONE, GAME_NOT_READY,
    HOST_FILES_QUICK_TRIES, HOST_FILES_RETRY_MS, HOST_TRANSFER_ATTEMPTS, ROMS_NOT_READY,
};
use super::super::support::*;
use super::one_file_host;
use futures::FutureExt;

const A: &str = "remote:host-1:rom:snes:a";
const B: &str = "remote:host-1:rom:snes:b";
const C: &str = "remote:host-1:rom:snes:c";

fn io_error(kind: std::io::ErrorKind, text: &str) -> anyhow::Error {
    std::io::Error::new(kind, text.to_string()).into()
}

fn abc_host(names: &[&str], download_file: DownloadHook) -> Conn {
    Conn {
        library: library_of(offered_roms(names)),
        rom_files: one_byte_roms(),
        download_file,
        ..Default::default()
    }
}

/// A PC paired with this host, its ROM folder set.
async fn client(conn: Conn) -> Setup {
    let dir = temp_dir();
    setup(Options {
        secrets: Some(paired(&dir).await),
        settings: roms_in(&dir.join("roms")),
        io: looks_often(conn),
        ..Default::default()
    })
    .await
}

/// A connection to this host whose wait between two looks at the host's files is short.
fn looks_often(conn: Conn) -> PartialStreamingIo {
    PartialStreamingIo {
        sleep: Some(Arc::new(|ms| {
            later(if ms >= HOST_FILES_RETRY_MS { 5 } else { 0 }).boxed()
        })),
        ..to_host(conn)
    }
}

/// The games `progress` speaks of.
fn games_of(progress: &Seen) -> Vec<String> {
    let mut ids = sorted(progress.texts("gameId"));
    ids.dedup();
    ids
}

#[test]
fn words_socket_errors_for_people_and_keeps_other_messages() {
    let refused = io_error(
        std::io::ErrorKind::ConnectionRefused,
        "connect ECONNREFUSED 192.168.1.20:47900",
    );
    assert_eq!(
        friendly_net_error(&refused),
        "PlayOut is not accepting connections there"
    );
    let words = |text: &'static str| friendly_net_error(&anyhow::anyhow!(text));
    assert_eq!(
        words("getaddrinfo ENOTFOUND gamer.example.com"),
        "that computer name was not found"
    );
    assert_eq!(
        words("connect ETIMEDOUT 203.0.113.5:47900"),
        "no answer: is it on and on this network?"
    );
    assert_eq!(
        words("The host did not answer in time"),
        "no answer: is it on and on this network?"
    );
    assert_eq!(
        words("The host sent an unreadable answer"),
        "The host sent an unreadable answer"
    );
}

#[test]
fn stop_during_the_moonlight_pairing_step_closes_the_pair_window_and_ends_at_once() {
    run(async {
        let pair_window = fake_child();
        let moonlight = FakeMoonlight {
            pair: answers(with!([pair_window] move |()| Ok(pairing_of(pair_window.clone())))),
            is_paired: answers(|()| Ok(false)),
            ..Default::default()
        };
        let s = setup(Options {
            secrets: Some(paired(&temp_dir()).await),
            io: PartialStreamingIo {
                create_moonlight: moonlight.io(),
                ..to_host(Conn {
                    library: hades(),
                    // The host waits up to 90 s for Moonlight's request.
                    moonlight_pair: hook(|()| std::future::pending()),
                    ..Default::default()
                })
            },
            ..Default::default()
        })
        .await;
        let sessions = s.seen(PlayOutEventName::StreamingSession);
        s.refreshed().await;
        let service = s.service.clone();
        let started = tokio::spawn(async move { service.stream_game(HADES, None).await });
        until(|| sessions.has_state("pairing")).await;
        s.service.stop_stream().await;
        started.await.unwrap().unwrap();
        assert!(pair_window.has_exited());
        assert_eq!(sessions.last().unwrap()["state"], "ended");
        // A cancelled pairing is not a pairing failure.
        assert_lacks(s.host().await, "error");
    });
}

#[test]
fn downloads_one_game_at_a_time_a_second_one_waits_in_the_install_queue() {
    run(async {
        type Releases = Arc<Mutex<Vec<(String, CancellationToken)>>>;
        let release = Releases::default();
        let s = client(abc_host(
            &["a", "b", "c"],
            hook(with!([release] move |file: FileRequest| {
                let go = CancellationToken::new();
                release.lock().push((file.game_id.clone(), go.clone()));
                async move {
                    tokio::select! {
                        () = go.cancelled() => {}
                        stopped = file.aborted() => return stopped,
                    }
                    file.append(b"x").await;
                    Ok(())
                }
            })),
        ))
        .await;
        let released = |id: &str| {
            let release = release.lock();
            let found = release.iter().find(|(game_id, _)| game_id == id);
            found.map(|(_, go)| go.clone())
        };
        let progress = s.downloads();
        let queued = s.seen(PlayOutEventName::InstallsQueue);
        s.refreshed().await;
        s.download(A).await;
        s.download(B).await;
        s.download(C).await;
        until(|| released("rom:snes:a").is_some()).await;
        assert_has(
            s.install_queue.list(),
            json!([
                { "gameId": A, "state": "active", "kind": "host-rom", "source": "host" },
                { "gameId": B, "state": "waiting", "title": "B" },
                { "gameId": C, "state": "waiting" }
            ]),
        );
        assert_eq!(queued.last().unwrap().as_array().unwrap().len(), 3);
        // Only the active one reports progress; the waiting ones are shown by the queue.
        assert_eq!(games_of(&progress), [A]);
        assert!(released("rom:snes:b").is_none());

        // A waiting one leaves without a word; the next one starts once the first finished.
        s.service.cancel_remote_rom_download(B).await;
        released("rom:snes:a").unwrap().cancel();
        until(|| released("rom:snes:c").is_some()).await;
        assert!(!progress.any(|p| p["gameId"] == B));
        assert_eq!(s.queued(), [format!("{C}:active")]);

        // The active one is cancelled.
        s.service.cancel_remote_rom_download(C).await;
        until(|| progress.any(|p| p["gameId"] == C && p["state"] == "cancelled")).await;
        assert!(s.install_queue.list().is_empty());
    });
}

#[test]
fn reports_a_queued_download_whose_host_no_longer_offers_the_game_in_its_turn() {
    run(async {
        let dir = temp_dir();
        let s = setup(Options {
            secrets: Some(paired(&dir).await),
            settings: roms_in(&dir.join("roms")),
            ..Default::default()
        })
        .await;
        s.start().await;
        let store = Arc::new(FakeStore::default());
        s.install_queue
            .register(InstallQueueEntryKind::Store, store.clone());
        s.install_queue.add(store_item("steam:1")).await;
        // Queued straight into the queue (the host's offer is not checked here, as after a restart).
        const GONE: &str = "remote:host-1:rom:snes:gone";
        s.install_queue
            .add(host_rom_item(GONE, "Gone", "DESKTOP"))
            .await;
        let progress = s.downloads();
        store.end(0);
        until(|| !progress.is_empty()).await;
        let first = progress.at(0);
        assert_has(
            &first,
            json!({ "gameId": GONE, "hostId": "host-1", "state": "failed" }),
        );
        assert_match(
            first["message"].as_str().unwrap(),
            "does not offer this game",
        );
        assert!(s.install_queue.list().is_empty());
    });
}

#[test]
fn an_older_stopped_download_of_a_game_ending_late_neither_cancels_nor_clears_the_new_one_quitting_aborts_both(
) {
    run(async {
        let dir = temp_dir();
        let signals: Calls<CancellationToken> = Calls::default();
        let release_old = CancellationToken::new();
        let conn = abc_host(
            &["a"],
            hook(with!([signals, release_old] move |file: FileRequest| {
                signals.push(file.signal());
                let first = signals.len() == 1;
                let release_old = release_old.clone();
                async move {
                    // The first download hangs past its abort (a stuck socket); the later ones end when aborted.
                    if first {
                        release_old.cancelled().await;
                        return Err(aborted());
                    }
                    file.aborted().await
                }
            })),
        );
        let s = setup(Options {
            secrets: Some(paired(&dir).await),
            settings: roms_in(&dir.join("roms")),
            io: to_host(conn),
            settle_wait_ms: Some(10),
            older_download_wait_ms: Some(10),
            ..Default::default()
        })
        .await;
        let progress = s.downloads();
        s.refreshed().await;
        s.download(A).await;
        until(|| signals.len() == 1).await;
        s.service.cancel_remote_rom_download(A).await;
        assert!(signals.at(0).is_cancelled());
        // Added again while the old one is stuck: the new one starts once the bounded waits ran out.
        s.download(A).await;
        until(|| signals.len() == 2).await;
        let before = progress.len();
        release_old.cancel();
        later(30).await;
        // The old job ending says nothing for the game, and the new one is still the game's download.
        assert_eq!(progress.len(), before);
        assert_eq!(s.queued(), [format!("{A}:active")]);
        assert!(!signals.at(1).is_cancelled());

        // Quitting aborts every live job, the current one included.
        s.service.dispose().await;
        assert!(signals.at(1).is_cancelled());
    });
}

#[test]
fn a_download_whose_turn_comes_before_the_saved_host_lists_were_read_waits_for_them() {
    run(async {
        let dir = temp_dir();
        let first = setup(Options {
            secrets: Some(paired(&dir).await),
            data_dir: Some(dir.clone()),
            io: to_host(Conn {
                library: library_of(offered_roms(&["a"])),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await;
        first.start().await;
        let library = first.service.refresh_remote_library().await;
        assert_eq!(library.games.len(), 1);
        first.service.dispose().await;

        // The next run: the host does not answer yet, but its saved list is on disk.
        let again = setup(Options {
            secrets: Some(paired(&temp_dir()).await),
            settings: roms_in(&dir.join("roms")),
            data_dir: Some(dir),
            io: PartialStreamingIo {
                host_client: clients(Vec::new()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        let progress = again.downloads();
        // Its turn comes at once, before the service started.
        let queue = again.install_queue.clone();
        let adding =
            tokio::spawn(async move { queue.add(host_rom_item(A, "A", "Living Room")).await });
        later(20).await;
        again.start().await;
        let added = adding.await.unwrap();
        assert_eq!((added.position, added.error), (0, None));
        assert_has(
            progress.at(0),
            json!({ "gameId": A, "state": "downloading" }),
        );
    });
}

#[test]
fn keeps_the_downloads_of_a_host_that_went_offline_lets_others_go_on_and_goes_on_when_it_is_back() {
    run(async {
        let up = Arc::new(AtomicBool::new(true));
        let started = Calls::<String>::default();
        let s = client(Conn {
            info: answers(with!([up] move |()| {
                if !up.load(Ordering::SeqCst) {
                    anyhow::bail!("connect ETIMEDOUT 192.168.1.5:47900");
                }
                Ok(host_info())
            })),
            ..abc_host(
                &["a", "b"],
                hook(with!([started] move |file: FileRequest| {
                    started.push(file.game_id.clone());
                    async move { file.send(b"x").await }
                })),
            )
        })
        .await;
        s.refreshed().await;
        // A store install runs first; the host's two downloads wait behind it.
        let store = Arc::new(FakeStore::default());
        s.install_queue
            .register(InstallQueueEntryKind::Store, store.clone());
        s.install_queue.add(store_item("steam:1")).await;
        s.download(A).await;
        s.download(B).await;
        s.install_queue.add(store_item("steam:2")).await;
        let progress = s.downloads();
        let offline = host_offline_message("Living Room");

        // The host goes offline; its turn comes.
        up.store(false, Ordering::SeqCst);
        store.end(0);
        until(|| store.started() == 2).await;
        // Said once (after its 'downloading'), and both downloads are kept in their order; the store game went on.
        assert_eq!(progress.states(), ["downloading", "failed"]);
        assert_has(
            progress.at(1),
            json!({ "gameId": A, "state": "failed", "message": offline, "hostOffline": true }),
        );
        assert_eq!(
            s.queued(),
            [
                "steam:2:active".to_string(),
                format!("{A}:waiting"),
                format!("{B}:waiting")
            ]
        );
        assert!(started.is_empty());
        // The UI is told why the host's downloads wait (not the store game simply waiting its turn).
        let waiting_for: Vec<_> = s
            .install_queue
            .list()
            .into_iter()
            .map(|e| e.waiting_for)
            .collect();
        assert_eq!(
            waiting_for,
            [None, Some(offline.clone()), Some(offline.clone())]
        );
        // The store game ends: nothing is ready, the queue waits (no retry loop against the offline host).
        store.end(1);
        later(30).await;
        assert_eq!(s.install_queue.active_id(), None);
        assert_eq!(progress.len(), 2);
        // Another refresh that fails changes nothing.
        s.service.refresh_remote_library().await;
        later(30).await;
        assert_eq!(progress.len(), 2);
        assert_eq!(s.install_queue.list().len(), 2);

        // The host answers again: its downloads go on, in order, and the waiting reason is gone.
        up.store(true, Ordering::SeqCst);
        let lists = s.seen(PlayOutEventName::InstallsQueue);
        s.service.refresh_remote_library().await;
        let first = lists.at(0);
        let first = first.as_array().unwrap();
        assert_eq!(first.len(), 2);
        assert!(first.iter().all(|e| e.get("waitingFor").is_none()));
        until(|| s.install_queue.list().is_empty()).await;
        assert_eq!(started.list(), ["rom:snes:a", "rom:snes:b"]);
        // (Each then ends as the fake ROM scan leaves it; the offline line was said only once.)
        assert_eq!(progress.count(|p| p["message"] == offline.as_str()), 1);
    });
}

type Refusals = Arc<Mutex<std::collections::HashMap<String, (u16, &'static str)>>>;

/// A PC paired with a host that offers a, b and c and refuses the file lists of `refuses`; the lists asked for.
async fn client_of_a_refusing_host(
    refuses: &Refusals,
    up: &Arc<AtomicBool>,
) -> (Setup, Calls<String>) {
    let asked = Calls::<String>::default();
    let conn = Conn {
        info: answers(with!([up] move |()| {
            if !up.load(Ordering::SeqCst) {
                anyhow::bail!("connect ETIMEDOUT 192.168.1.5:47900");
            }
            Ok(host_info())
        })),
        rom_files: answers(with!([refuses, asked] move |id: String| {
            asked.push(id.clone());
            if let Some((status, code)) = refuses.lock().get(&id) {
                return Err(HostRequestError::new(*status, *code, None).into());
            }
            let name = id.rsplit(':').next().unwrap_or_default();
            Ok(file_list(&[(&format!("snes/{name}.sfc"), 1)]))
        })),
        ..abc_host(
            &["a", "b", "c"],
            hook(|file: FileRequest| async move { file.send(b"x").await }),
        )
    };
    let dir = temp_dir();
    let s = setup(Options {
        secrets: Some(paired(&dir).await),
        settings: roms_in(&dir.join("roms")),
        io: looks_often(conn),
        ..Default::default()
    })
    .await;
    s.refreshed().await;
    (s, asked)
}

fn refusing(ids: &[&str], status: u16, code: &'static str) -> Refusals {
    let refused = ids.iter().map(|id| (id.to_string(), (status, code)));
    Arc::new(Mutex::new(refused.collect()))
}

/// Nothing that the page would show as an error, or show at all: no message, no failure.
fn assert_silent(progress: &Seen, id: &str) {
    let mut of_it = progress.list();
    of_it.retain(|p| p["gameId"] == id);
    for p in &of_it {
        assert_ne!(p["state"], "failed", "{p}");
        assert!(p.get("message").is_none_or(Value::is_null), "{p}");
    }
}

#[test]
fn a_host_up_to_0_9_139_that_just_started_answers_404_for_its_files_the_download_waits_silently() {
    run(async {
        let refuses = refusing(&["rom:snes:a"], 404, "not-found");
        let up = Arc::new(AtomicBool::new(true));
        let (s, asked) = client_of_a_refusing_host(&refuses, &up).await;
        let progress = s.downloads();
        s.download(A).await;
        s.download(B).await;
        // The other game, which the host can send, does not wait for it.
        until(|| s.queued() == [format!("{A}:waiting")]).await;
        // However long it takes.
        let long = HOST_FILES_QUICK_TRIES as usize + 5;
        until(|| asked.count(|id| id == "rom:snes:a") > long).await;
        assert_eq!(s.queued(), [format!("{A}:waiting")]);
        assert_eq!(s.install_queue.list()[0].waiting_for, None);
        assert_silent(&progress, A);
        // Its "downloading" is over while it waits, and was not started again and again.
        let mut of_a = progress.list();
        of_a.retain(|p| p["gameId"] == A);
        assert_eq!(of_a.len(), 2);
        assert_eq!(of_a[1]["state"], "cancelled");

        refuses.lock().clear();
        progress.clear();
        until(|| s.install_queue.list().is_empty()).await;
        assert!(progress.any(|p| p["gameId"] == A && p["bytesDone"] == 1));
    });
}

#[test]
fn a_host_that_says_its_rom_folder_is_not_there_holds_all_its_downloads_silently() {
    run(async {
        let refuses = refusing(&["rom:snes:a", "rom:snes:b"], 503, ROMS_NOT_READY);
        let up = Arc::new(AtomicBool::new(true));
        let (s, asked) = client_of_a_refusing_host(&refuses, &up).await;
        let progress = s.downloads();
        s.download(A).await;
        s.download(B).await;
        until(|| asked.count(|id| id == "rom:snes:a") > 5).await;
        assert_eq!(s.queued(), [format!("{A}:waiting"), format!("{B}:waiting")]);
        // The second is not even tried: the host said it of all its games.
        asked.assert_lacks("rom:snes:b");
        assert_silent(&progress, A);
        refuses.lock().clear();
        until(|| s.install_queue.list().is_empty()).await;
        assert!(asked.has("rom:snes:b"));
    });
}

#[test]
fn one_game_on_a_drive_that_is_not_there_does_not_hold_the_host_s_other_downloads() {
    run(async {
        let refuses = refusing(&["rom:snes:a"], 503, GAME_NOT_READY);
        let up = Arc::new(AtomicBool::new(true));
        let (s, asked) = client_of_a_refusing_host(&refuses, &up).await;
        let progress = s.downloads();
        s.download(A).await;
        s.download(B).await;
        until(|| s.queued() == [format!("{A}:waiting")]).await;
        assert!(asked.has("rom:snes:b"));
        assert_silent(&progress, A);
    });
}

#[test]
fn a_game_whose_files_are_gone_from_the_host_does_not_wait_forever() {
    run(async {
        let refuses = refusing(&["rom:snes:a"], 404, FILES_GONE);
        let up = Arc::new(AtomicBool::new(true));
        let (s, asked) = client_of_a_refusing_host(&refuses, &up).await;
        let progress = s.downloads();
        s.download(A).await;
        until(|| s.install_queue.list().is_empty()).await;
        assert_eq!(asked.len(), 1);
        assert_has(
            progress.last().unwrap(),
            json!({ "gameId": A, "state": "failed" }),
        );
    });
}

#[test]
fn a_host_that_answers_but_is_too_slow_to_list_the_files_is_waited_for_silently() {
    run(async {
        let slow = Arc::new(AtomicBool::new(true));
        let asked = Arc::new(AtomicUsize::new(0));
        let s = client(Conn {
            rom_files: answers(with!([slow, asked] move |_| {
                asked.fetch_add(1, Ordering::SeqCst);
                if slow.load(Ordering::SeqCst) {
                    anyhow::bail!("The host did not answer in time");
                }
                Ok(file_list(&[("snes/a.sfc", 1)]))
            })),
            ..abc_host(
                &["a"],
                hook(|file: FileRequest| async move { file.send(b"x").await }),
            )
        })
        .await;
        s.refreshed().await;
        let progress = s.downloads();
        s.download(A).await;
        until(|| asked.load(Ordering::SeqCst) > HOST_TRANSFER_ATTEMPTS as usize).await;
        assert_silent(&progress, A);
        slow.store(false, Ordering::SeqCst);
        until(|| s.install_queue.list().is_empty()).await;
    });
}

#[test]
fn a_download_taken_out_while_it_waits_for_the_host_s_files_lets_the_others_go() {
    run(async {
        let refuses = refusing(&["rom:snes:a"], 503, ROMS_NOT_READY);
        let (s, asked) =
            client_of_a_refusing_host(&refuses, &Arc::new(AtomicBool::new(true))).await;
        s.download(A).await;
        s.download(B).await;
        until(|| asked.count(|id| id == "rom:snes:a") >= 2).await;
        s.install_queue.remove(A);
        until(|| s.install_queue.list().is_empty()).await;
        assert!(asked.has("rom:snes:b"));
        let looks = asked.count(|id| id == "rom:snes:a");
        later(60).await;
        assert_eq!(asked.count(|id| id == "rom:snes:a"), looks);
    });
}

#[test]
fn a_host_that_goes_offline_while_its_files_are_awaited_is_waited_for_as_offline() {
    run(async {
        let refuses = refusing(&["rom:snes:a"], 503, ROMS_NOT_READY);
        let up = Arc::new(AtomicBool::new(true));
        let (s, asked) = client_of_a_refusing_host(&refuses, &up).await;
        s.download(A).await;
        until(|| asked.len() >= 2).await;
        up.store(false, Ordering::SeqCst);
        let offline = Some(host_offline_message("Living Room"));
        until(|| s.install_queue.list()[0].waiting_for == offline).await;
        refuses.lock().clear();
        up.store(true, Ordering::SeqCst);
        s.service.refresh_remote_library().await;
        until(|| s.install_queue.list().is_empty()).await;
    });
}

#[test]
fn retries_a_download_whose_connection_broke_off_while_the_host_answered_then_fails_it_without_holding_the_host(
) {
    run(async {
        let tries = Calls::<String>::default();
        let fail_a = Arc::new(AtomicUsize::new(usize::MAX));
        let s = client(abc_host(
            &["a", "b"],
            hook(with!([tries, fail_a] move |file: FileRequest| {
                tries.push(file.game_id.clone());
                let tried = tries.count(|t| *t == file.game_id);
                let breaks =
                    file.game_id == "rom:snes:a" && tried <= fail_a.load(Ordering::SeqCst);
                async move {
                    if breaks {
                        return Err(io_error(
                            std::io::ErrorKind::ConnectionReset,
                            "read ECONNRESET",
                        ));
                    }
                    file.append(b"x").await;
                    Ok(())
                }
            })),
        ))
        .await;
        s.refreshed().await;
        let progress = s.downloads();
        s.download(A).await;
        s.download(B).await;
        // A keeps breaking off: tried HOST_TRANSFER_ATTEMPTS times in all, then an ordinary failure; B still goes.
        until(|| tries.has("rom:snes:b")).await;
        assert_eq!(
            tries.count(|t| t == "rom:snes:a"),
            HOST_TRANSFER_ATTEMPTS as usize
        );
        assert_eq!(HOST_TRANSFER_ATTEMPTS, 3);
        let mut failed = progress.list();
        failed.retain(|p| p["state"] == "failed" && p["gameId"] == A);
        assert_eq!(failed.len(), 1);
        assert_match(
            failed[0]["message"].as_str().unwrap(),
            "^Download failed: .*ECONNRESET",
        );
        let offline = host_offline_message("Living Room");
        assert!(!progress.any(|p| p["message"] == offline.as_str()));
        until(|| s.install_queue.list().is_empty()).await;

        // A connection that breaks off once is simply tried again and finishes.
        tries.clear();
        fail_a.store(1, Ordering::SeqCst);
        progress.clear();
        s.download(A).await;
        until(|| s.install_queue.list().is_empty()).await;
        assert_eq!(tries.list(), ["rom:snes:a", "rom:snes:a"]);
        assert!(!progress.any(|p| {
            let message = p["message"].as_str().unwrap_or_default();
            p["state"] == "failed" && message.contains("Download failed")
        }));
    });
}

#[test]
fn tells_an_unreachable_host_from_errors_of_the_game_itself() {
    use std::io::ErrorKind;
    let text = |text: &'static str| anyhow::anyhow!(text);
    assert!(is_host_unreachable(&text(
        "connect ECONNREFUSED 192.168.1.5:47900"
    )));
    assert!(is_host_unreachable(&io_error(
        ErrorKind::ConnectionReset,
        "x"
    )));
    assert!(is_host_unreachable(&text(
        "The host did not answer in time"
    )));
    assert!(!is_host_unreachable(
        &HostRequestError::new(404, "not-found", None).into()
    ));
    assert!(!is_host_unreachable(&io_error(
        ErrorKind::StorageFull,
        "no space"
    )));
    assert!(!is_host_unreachable(&io_error(ErrorKind::NotFound, "gone")));
    assert!(!is_host_unreachable(&text(
        "Living Room lists no files for this game"
    )));
}

#[test]
fn pausing_a_rom_download_keeps_its_partial_file_and_how_far_it_got_and_resuming_continues_from_there(
) {
    run(async {
        const ID: &str = "remote:host-1:rom:snes:mmx";
        const CONTENT: &[u8] = b"0123456789";
        let dir = temp_dir();
        let roms_root = dir.join("roms");
        let mut offer = offered_rom("rom:snes:mmx", "Mega Man X", "snes/mmx.sfc");
        offer["sizeBytes"] = json!(10);
        let froms: Calls<usize> = Calls::default();
        let got_four = Arc::new(AtomicBool::new(false));
        let s = setup(Options {
            secrets: Some(paired(&dir).await),
            settings: roms_in(&roms_root),
            io: to_host(Conn {
                download_file: hook(with!([froms, got_four] move |file: FileRequest| {
                    froms.push(file.from());
                    let first = froms.len() == 1;
                    let got_four = got_four.clone();
                    async move {
                        if first {
                            // The first run gets 4 bytes, then hangs until it is stopped.
                            file.append(&CONTENT[..4]).await;
                            got_four.store(true, Ordering::SeqCst);
                            return file.aborted().await;
                        }
                        file.send(CONTENT).await
                    }
                })),
                ..one_file_host(vec![offer], "snes/mmx.sfc", CONTENT)
            }),
            ..Default::default()
        })
        .await;
        s.scan.finds(
            &s.games,
            rom("rom:snes:local", "Mega Man X", "snes/mmx.sfc"),
        );
        let progress = s.downloads();
        s.refreshed().await;
        s.download(ID).await;
        until(|| got_four.load(Ordering::SeqCst)).await;

        s.install_queue.pause(Some(ID));
        until(|| progress.has_state("paused")).await;
        assert_has(
            progress.last().unwrap(),
            json!({
                "gameId": ID,
                "hostId": "host-1",
                "state": "paused",
                "bytesDone": 4,
                "bytesTotal": 10,
                "percent": 40
            }),
        );
        assert!(!progress.has_state("cancelled") && !progress.has_state("failed"));
        assert_has(
            s.install_queue.list(),
            json!([{ "gameId": ID, "state": "waiting", "paused": true }]),
        );
        // What it had stays on disk.
        assert_eq!(read(roms_root.join("snes/mmx.sfc.part")), "0123");

        s.install_queue.resume(Some(ID));
        until(|| progress.has_state("done")).await;
        assert_eq!(froms.list(), [0, 4]);
        assert_eq!(read(roms_root.join("snes/mmx.sfc")), "0123456789");
        assert_has(
            progress.last().unwrap(),
            json!({ "state": "done", "installedGameId": "rom:snes:local" }),
        );
        assert!(s.install_queue.list().is_empty());
    });
}

#[test]
fn removing_a_host_takes_its_queued_downloads_out_without_starting_them() {
    run(async {
        let started = Calls::<String>::default();
        let s = client(abc_host(
            &["a", "b", "c"],
            hook(with!([started] move |file: FileRequest| {
                started.push(file.game_id.clone());
                async move { file.aborted().await }
            })),
        ))
        .await;
        let progress = s.downloads();
        s.refreshed().await;
        for id in [A, B, C] {
            s.download(id).await;
        }
        until(|| started.len() == 1).await;
        s.service.remove_host("host-1").await.unwrap();
        until(|| progress.has_state("cancelled")).await;
        later(30).await;
        assert!(s.install_queue.list().is_empty());
        assert_eq!(started.list(), ["rom:snes:a"]);
        // Only the running one speaks (its cancel); the waiting ones never said 'downloading'.
        assert_eq!(games_of(&progress), [A]);
        assert_eq!(progress.last().unwrap()["state"], "cancelled");
    });
}

#[test]
fn stops_a_host_that_sends_more_than_the_listed_size_and_needs_a_rom_folder() {
    run(async {
        let dir = temp_dir();
        let s = setup(Options {
            secrets: Some(paired(&dir).await),
            io: to_host(Conn {
                rom_files: files_of(&[("snes/a.sfc", 4)]),
                ..abc_host(
                    &["a"],
                    hook(|file: FileRequest| async move {
                        for _ in 0..10 {
                            if file.signal().is_cancelled() {
                                return Err(aborted());
                            }
                            file.append(b"xx").await;
                        }
                        Ok(())
                    }),
                )
            }),
            ..Default::default()
        })
        .await;
        let progress = s.downloads();
        s.refreshed().await;
        assert_fails(s.service.download_remote_rom(A).await, "Emulation folder");
        let roms_root = text(&dir.join("roms"));
        s.settings.set(|st| st.library.roms_root = Some(roms_root));
        s.download(A).await;
        until(|| progress.has_state("failed")).await;
        let failed = progress.list();
        let failed = failed.iter().find(|p| p["state"] == "failed").unwrap();
        assert_match(failed["message"].as_str().unwrap(), "more data");
    });
}

// --- streaming ---------------------------------------------------------------------------------------------------------

const HADES: &str = "remote:host-1:steam:7";

/// The host offers one Steam game.
fn hades() -> Hook<(), anyhow::Result<Vec<Value>>> {
    library_of(vec![offered(
        json!({ "id": "steam:7", "source": "steam", "title": "Hades" }),
    )])
}

/// A PC whose Moonlight is paired with the host already.
async fn streaming_client(
    conn: Conn,
    moonlight: FakeMoonlight,
    streaming_after_ms: u64,
) -> (Setup, Seen) {
    let s = setup(Options {
        secrets: Some(paired(&temp_dir()).await),
        io: PartialStreamingIo {
            create_moonlight: moonlight.io(),
            streaming_after_ms: Some(streaming_after_ms),
            ..to_host(conn)
        },
        ..Default::default()
    })
    .await;
    let sessions = s.seen(PlayOutEventName::StreamingSession);
    s.refreshed().await;
    (s, sessions)
}

/// Moonlight says this on its stderr.
fn says(child: &MoonlightChild, text: &str) {
    child.read_stderr(std::io::Cursor::new(text.as_bytes().to_vec()));
}

#[test]
fn streams_preparing_connecting_streaming_ended_playout_steps_aside_meanwhile() {
    run(async {
        let prepared = Calls::<String>::default();
        let child = fake_child();
        let streams: Calls<(String, String, MoonlightStreamOptions)> = Calls::default();
        let moonlight = FakeMoonlight {
            stream: answers(with!([streams, child] move |args| {
                streams.push(args);
                Ok(child.clone())
            })),
            ..FakeMoonlight::streaming(&child)
        };
        let conn = Conn {
            library: hades(),
            prepare_stream: answers(with!([prepared] move |id: String| {
                prepared.push(id);
                Ok(prepared_stream())
            })),
            ..Default::default()
        };
        let (s, sessions) = streaming_client(conn, moonlight, 30).await;
        s.service.stream_game(HADES, None).await.unwrap();
        assert_eq!(prepared.list(), ["steam:7"]);
        assert_eq!(streams.len(), 1);
        let (host, app, options) = streams.at(0);
        assert_eq!((host.as_str(), app.as_str()), ("192.168.1.5", "PlayOut"));
        assert_eq!(
            options.screen,
            Some(MoonlightScreen {
                width: 2560.0,
                height: 1440.0
            })
        );
        assert_eq!(options.display_mode, MoonlightDisplayMode::Fullscreen);
        assert!(s.window.minimized.load(Ordering::SeqCst) > 0);
        until(|| sessions.has_state("streaming")).await;
        finish(&child, 0);
        until(|| sessions.has_state("ended")).await;
        assert_eq!(
            sessions.states(),
            ["preparing", "connecting", "streaming", "ended"]
        );
        assert!(s.window.restored.load(Ordering::SeqCst) > 0);
    });
}

#[test]
fn reports_moonlight_closing_early_as_an_error_and_a_busy_host_as_a_rejection() {
    run(async {
        let child = fake_child();
        let busy = Arc::new(AtomicBool::new(false));
        let conn = Conn {
            library: hades(),
            prepare_stream: answers(with!([busy] move |_| {
                if !busy.load(Ordering::SeqCst) {
                    return Ok(prepared_stream());
                }
                let message = "Living Room is already running another game";
                Err(HostRequestError::new(409, "busy", Some(message)).into())
            })),
            ..Default::default()
        };
        let (s, sessions) = streaming_client(conn, FakeMoonlight::streaming(&child), 5_000).await;
        s.service.stream_game(HADES, None).await.unwrap();
        says(
            &child,
            "info: starting\nError: connection to host refused\n",
        );
        finish(&child, 1);
        until(|| sessions.has_state("error")).await;
        let last = sessions.last().unwrap();
        assert!(last["message"]
            .as_str()
            .unwrap()
            .contains("connection to host refused"));

        busy.store(true, Ordering::SeqCst);
        assert_fails(
            s.service.stream_game(HADES, None).await,
            "already running another game",
        );
    });
}

// The host's launch failure.

async fn streaming(
    stream_status: Hook<(), anyhow::Result<StreamStatus>>,
    streaming_after_ms: u64,
) -> (Seen, MoonlightChild) {
    let child = fake_child();
    let conn = Conn {
        library: library_of(vec![offered(
            json!({ "id": "rom:nes/Zelda", "source": "rom", "title": "Zelda" }),
        )]),
        stream_status,
        ..Default::default()
    };
    let moonlight = FakeMoonlight::streaming(&child);
    let (s, sessions) = streaming_client(conn, moonlight, streaming_after_ms).await;
    s.service
        .stream_game("remote:host-1:rom:nes/Zelda", None)
        .await
        .unwrap();
    (sessions, child)
}

fn failure(game_id: &'static str, message: &'static str) -> Hook<(), anyhow::Result<StreamStatus>> {
    answers(move |()| {
        Ok(StreamStatus {
            last_error: Some(StreamLastError {
                game_id: game_id.to_string(),
                message: message.to_string(),
            }),
        })
    })
}

fn mesen_failure() -> Hook<(), anyhow::Result<StreamStatus>> {
    failure(
        "rom:nes/Zelda",
        "Mesen (MESEN) is not installed or could not be found",
    )
}

#[test]
fn turns_a_stream_that_closes_after_it_seemed_to_start_into_an_error_with_the_reason() {
    run(async {
        let (sessions, child) = streaming(mesen_failure(), 30).await;
        until(|| sessions.has_state("streaming")).await;
        finish(&child, 0);
        until(|| sessions.has_state("error")).await;
        assert_eq!(
            sessions.states(),
            ["preparing", "connecting", "streaming", "error"]
        );
        assert_eq!(
            sessions.last().unwrap()["message"],
            "The host could not start the game: Mesen (MESEN) is not installed or could not be found"
        );
    });
}

#[test]
fn prefers_the_host_s_reason_over_moonlight_s_when_moonlight_closes_at_once() {
    run(async {
        let (sessions, child) = streaming(mesen_failure(), 5_000).await;
        says(&child, "Error: the host closed the connection\n");
        finish(&child, 1);
        until(|| sessions.has_state("error")).await;
        assert_match(
            sessions.last().unwrap()["message"].as_str().unwrap(),
            "^The host could not start the game: Mesen",
        );
    });
}

#[test]
fn ends_normally_when_the_failure_is_for_another_game_or_the_host_does_not_answer() {
    run(async {
        let down = answers(|()| Err(anyhow::anyhow!("ECONNREFUSED")));
        for stream_status in [failure("steam:9", "nope"), down] {
            let (sessions, child) = streaming(stream_status, 30).await;
            until(|| sessions.has_state("streaming")).await;
            finish(&child, 0);
            until(|| sessions.has_state("ended")).await;
            assert!(!sessions.has_state("error"));
        }
    });
}
