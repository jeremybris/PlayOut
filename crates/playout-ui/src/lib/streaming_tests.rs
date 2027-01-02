//! The port of streaming.test.ts.

use indexmap::IndexMap;
use playout_shared::types::{
    Game, InstallQueueEntry, InstallState, RemoteGameInfo, RemoteLibrary, RomDownloadProgress,
    RomDownloadProgressState, StreamSession, StreamSessionState, StreamingToolStatus,
    StreamingToolStatusState,
};
use serde_json::{json, Value};

use super::copies::CopyOptions;
use super::install_size::InstallSizeText;
use super::library::{visible_games, GameVisibility};
use super::streaming::{
    busy_recomp_source, collapse_with_remote, collapsed_with_remote, download_running, find_game,
    host_chip_label, host_games_shown, host_offline_wait, is_remote_game, local_copy_of_host_game,
    local_on_host, remote_games_shown, remote_primary_action, remote_size_text,
    rom_download_progress_view, stream_active, stream_busy, stream_busy_label, stream_hosts,
    with_remote_games, HasRemoteId, ProgressView, RemotePrimaryAction,
};

/// `value` with `patch`'s keys over it.
fn with(mut value: Value, patch: Value) -> Value {
    let fields = value.as_object_mut().expect("an object");
    if let Value::Object(patch) = patch {
        fields.extend(patch);
    }
    value
}

fn game(id: &str, patch: Value) -> Game {
    let title = patch["title"].as_str().unwrap_or(id).to_string();
    let value = json!({
        "id": id,
        "source": "steam",
        "externalId": id,
        "platformId": "steam",
        "title": title,
        "sortTitle": title.to_lowercase(),
        "installed": true,
        "launch": { "kind": "uri", "uri": "" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    serde_json::from_value(with(value, patch)).expect("a game")
}

fn plain(id: &str) -> Game {
    game(id, json!({}))
}

fn info_json(patch: Value) -> Value {
    let info = json!({
        "hostId": "h1",
        "hostName": "Living Room PC",
        "hostGameId": "steam:1",
        "streamable": true,
        "downloadable": false
    });
    with(info, patch)
}

fn info(patch: Value) -> RemoteGameInfo {
    serde_json::from_value(info_json(patch)).expect("a remote game's info")
}

fn remote_game(host_game_id: &str, patch: Value, i: Value) -> Game {
    let info = info_json(with(json!({ "hostGameId": host_game_id }), i));
    let host_only = json!({ "installed": false, "owned": false, "remote": info });
    game(&format!("remote:h1:{host_game_id}"), with(host_only, patch))
}

fn hosted(host_game_id: &str) -> Game {
    remote_game(host_game_id, json!({}), json!({}))
}

type AlsoOnHost = IndexMap<String, Vec<RemoteGameInfo>>;

fn also<const N: usize>(entries: [(&str, Vec<RemoteGameInfo>); N]) -> AlsoOnHost {
    entries
        .into_iter()
        .map(|(id, infos)| (id.to_string(), infos))
        .collect()
}

fn library(games: Vec<Game>, also_on_host: AlsoOnHost) -> RemoteLibrary {
    RemoteLibrary {
        games,
        also_on_host,
        recomp_sources: None,
        updated_at: "2026-11-07T00:00:00.000Z".to_string(),
    }
}

fn ids(games: &[Game]) -> Vec<&str> {
    games.iter().map(|g| g.id.as_str()).collect()
}

fn collapse(games: &[Game]) -> Vec<super::copies::CopyGroup> {
    collapse_with_remote(games, CopyOptions::default())
}

// --- remote_games_shown ------------------------------------------------------------------------------------------

#[test]
fn is_empty_while_the_setting_is_off_or_nothing_is_loaded() {
    let lib = library(vec![hosted("steam:1")], also([]));
    assert_eq!(remote_games_shown(Some(&lib), false), []);
    assert_eq!(remote_games_shown(None, true), []);
}

#[test]
fn keeps_host_games_that_are_not_hidden() {
    let a = hosted("steam:1");
    let b = remote_game("steam:2", json!({ "hidden": true }), json!({}));
    let lib = library(vec![a.clone(), b], also([]));
    assert_eq!(remote_games_shown(Some(&lib), true), [a]);
}

// --- with_remote_games -------------------------------------------------------------------------------------------

#[test]
fn appends_host_games_after_the_local_ones_local_ids_winning() {
    let local = [plain("steam:1")];
    let dup = Game {
        id: "steam:1".to_string(),
        ..hosted("x")
    };
    let other = hosted("steam:2");
    let pool = with_remote_games(&local, &[dup, other]);
    assert_eq!(ids(&pool), ["steam:1", "remote:h1:steam:2"]);
    assert_eq!(pool[0], local[0]);
}

#[test]
fn returns_the_local_list_itself_when_there_are_no_host_games_memo_friendly() {
    // The original checked for the same array; what a memo compares here is the contents.
    let local = [plain("a")];
    assert_eq!(with_remote_games(&local, &[]), local);
}

// --- collapse_with_remote ----------------------------------------------------------------------------------------

#[test]
fn never_groups_a_host_game_with_a_local_copy_of_the_same_title() {
    let local = game(
        "gog:1",
        json!({ "source": "gog", "platformId": "gog", "title": "Hades" }),
    );
    let host = remote_game("steam:1", json!({ "title": "Hades" }), json!({}));
    let groups = collapse(&[host.clone(), local]);
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].game.id, "gog:1");
    assert_eq!(groups[1].copies, [host]);
}

fn recomp(count: i64) -> Value {
    json!({
        "titleKey": "xbox360:ssx",
        "count": count,
        "installed": ["r1"],
        "preferred": "r1",
        "updatedAt": ""
    })
}

#[test]
fn folds_a_hosts_copy_into_the_card_of_a_game_this_pc_plays_from_its_recompilation_same_console_and_year(
) {
    let xbox360 = |metadata: Value| {
        game(
            "rom:xbox360:ssx",
            json!({
                "source": "rom",
                "platformId": "xbox360",
                "title": "SSX",
                "metadata": metadata
            }),
        )
    };
    let on_host = |system: &str, date: &str| {
        remote_game(
            &format!("rom:{system}:ssx"),
            json!({
                "source": "rom",
                "platformId": system,
                "title": "SSX",
                "metadata": { "releaseDate": date }
            }),
            json!({}),
        )
    };
    let x360 = xbox360(json!({ "releaseDate": "2012-02-28", "recomp": recomp(2) }));
    let ps3 = on_host("ps3", "2012-02-28");
    let ps2 = on_host("ps2", "2000-10-26");
    let same = on_host("xbox360", "2012-02-28");
    let old = on_host("xbox360", "2000-10-26");
    let groups = collapse(&[x360, same.clone(), ps3.clone(), ps2.clone(), old.clone()]);
    // The Xbox 360 game shows once, as this PC's recompilation copy. The PS3 version is not what that recompilation is
    // of, and the 2000 SSX is another game.
    let shown: Vec<(&str, usize)> = groups
        .iter()
        .map(|g| (g.game.id.as_str(), g.copies.len()))
        .collect();
    assert_eq!(
        shown,
        [
            ("rom:xbox360:ssx", 2),
            (ps3.id.as_str(), 1),
            (ps2.id.as_str(), 1),
            (old.id.as_str(), 1)
        ]
    );
    // Without an installed recompilation, host games keep their own cards (as before).
    let without = xbox360(json!({ "releaseDate": "2012-02-28" }));
    assert_eq!(collapse(&[without, same]).len(), 2);
}

#[test]
fn dates_a_card_a_hosts_copy_joined_by_the_most_recent_play_of_either_copy() {
    let played = |last_played: Option<&str>| match last_played {
        Some(at) => json!({ "lastPlayed": at }),
        None => json!({}),
    };
    let mine = |last_played: Option<&str>| {
        game(
            "rom:xbox360:ssx",
            with(
                json!({
                    "source": "rom",
                    "platformId": "xbox360",
                    "title": "SSX",
                    "metadata": { "releaseDate": "2012-02-28", "recomp": recomp(1) }
                }),
                played(last_played),
            ),
        )
    };
    let theirs = |last_played: Option<&str>| {
        remote_game(
            "rom:xbox360:ssx",
            with(
                json!({
                    "source": "rom",
                    "platformId": "xbox360",
                    "title": "SSX",
                    "metadata": { "releaseDate": "2012-02-28" }
                }),
                played(last_played),
            ),
            json!({}),
        )
    };
    let card = |a: &Game, b: Game| collapse(&[a.clone(), b]).remove(0).game;
    // Played later on the host: the card says so, and this PC's record is not touched.
    let here = mine(Some("2026-03-01T00:00:00.000Z"));
    let shown = card(&here, theirs(Some("2026-04-01T00:00:00.000Z")));
    assert_eq!(shown.id, "rom:xbox360:ssx");
    assert_eq!(
        shown.last_played.as_deref(),
        Some("2026-04-01T00:00:00.000Z")
    );
    assert_eq!(
        here.last_played.as_deref(),
        Some("2026-03-01T00:00:00.000Z")
    );
    assert_eq!(
        card(&mine(None), theirs(Some("2026-04-01T00:00:00.000Z")))
            .last_played
            .as_deref(),
        Some("2026-04-01T00:00:00.000Z")
    );
    // Played later here, or never on the host: this PC's own date (nothing to merge).
    assert_eq!(card(&here, theirs(Some("2026-02-01T00:00:00.000Z"))), here);
    assert_eq!(card(&here, theirs(None)), here);
}

#[test]
fn still_groups_local_copies() {
    let steam = game("steam:1", json!({ "title": "Hades" }));
    let gog = game(
        "gog:1",
        json!({ "source": "gog", "platformId": "gog", "title": "Hades" }),
    );
    let collapsed = collapsed_with_remote(&[steam, gog, hosted("steam:9")], CopyOptions::default());
    assert_eq!(collapsed.games.len(), 2);
    let copies: Vec<usize> = collapsed.copies.values().copied().collect();
    assert_eq!(copies, [2]);
}

// --- find_game ---------------------------------------------------------------------------------------------------

#[test]
fn looks_in_the_local_games_first_then_the_host_only_ones() {
    let local = plain("steam:1");
    let host = hosted("steam:2");
    let by_id = IndexMap::from([(local.id.clone(), local.clone())]);
    let lib = library(vec![host.clone()], also([]));
    assert_eq!(find_game("steam:1", &by_id, Some(&lib)), Some(local));
    assert_eq!(find_game(&host.id, &by_id, Some(&lib)), Some(host));
    assert_eq!(find_game("nope", &by_id, None), None);
}

/// Added with the port: isRemoteGame had no test.
#[test]
fn tells_a_host_only_game_from_this_pcs() {
    assert!(is_remote_game(&hosted("steam:1")));
    assert!(!is_remote_game(&plain("steam:1")));
}

// --- remote_primary_action ---------------------------------------------------------------------------------------

#[test]
fn streams_pc_games_and_downloads_roms() {
    assert_eq!(
        remote_primary_action(&hosted("steam:1")),
        Some(RemotePrimaryAction::Stream)
    );
    let rom = remote_game(
        "rom:snes:x",
        json!({ "source": "rom", "platformId": "snes" }),
        json!({ "downloadable": true }),
    );
    assert_eq!(
        remote_primary_action(&rom),
        Some(RemotePrimaryAction::Download)
    );
}

#[test]
fn streams_a_rom_the_host_does_not_offer_for_download_null_for_local_games() {
    let rom = remote_game("rom:snes:x", json!({ "source": "rom" }), json!({}));
    assert_eq!(
        remote_primary_action(&rom),
        Some(RemotePrimaryAction::Stream)
    );
    let neither = remote_game(
        "steam:1",
        json!({}),
        json!({ "streamable": false, "downloadable": false }),
    );
    assert_eq!(remote_primary_action(&neither), None);
    assert_eq!(remote_primary_action(&plain("steam:1")), None);
}

// --- stream_hosts ------------------------------------------------------------------------------------------------

#[test]
fn is_a_host_games_own_host() {
    let host = hosted("steam:1");
    let own = host.remote.clone().expect("a host");
    assert_eq!(stream_hosts(&host, Some(&also([]))), [own]);
}

#[test]
fn lists_every_host_of_a_host_game_found_on_several_hosts() {
    let host = hosted("steam:1");
    let a = info(json!({ "hostId": "h1" }));
    let b = info(json!({ "hostId": "h2" }));
    let c = info(json!({ "hostId": "h3", "streamable": false }));
    let on = also([(&host.id, vec![a.clone(), b.clone(), c])]);
    assert_eq!(stream_hosts(&host, Some(&on)), [a, b]);
}

#[test]
fn lists_every_streamable_host_for_a_local_game() {
    let a = info(json!({ "hostId": "a" }));
    let b = info(json!({ "hostId": "b", "streamable": false }));
    let on = also([("steam:1", vec![a.clone(), b])]);
    assert_eq!(stream_hosts(&plain("steam:1"), Some(&on)), [a]);
    assert_eq!(stream_hosts(&plain("steam:2"), Some(&on)), []);
    assert_eq!(stream_hosts(&plain("steam:2"), None), []);
}

// --- stream session states ---------------------------------------------------------------------------------------

fn session(state: StreamSessionState, host_name: &str) -> StreamSession {
    StreamSession {
        game_id: "steam:1".to_string(),
        host_id: "h1".to_string(),
        host_name: host_name.to_string(),
        state,
        message: None,
    }
}

#[test]
fn is_busy_while_preparing_pairing_or_connecting() {
    let busy = |state| stream_busy(Some(&session(state, "X")));
    let active = |state| stream_active(Some(&session(state, "X")));
    assert!(busy(StreamSessionState::Preparing));
    assert!(busy(StreamSessionState::Pairing));
    assert!(busy(StreamSessionState::Connecting));
    assert!(!busy(StreamSessionState::Streaming));
    assert!(!stream_busy(None));
    assert!(active(StreamSessionState::Streaming));
    assert!(!active(StreamSessionState::Ended));
}

#[test]
fn labels_the_busy_states() {
    let label = |state, host: &str| stream_busy_label(&session(state, host), None);
    assert_eq!(label(StreamSessionState::Pairing, "X"), "Pairing…");
    assert_eq!(
        label(StreamSessionState::Preparing, "Den"),
        "Starting on Den…"
    );
    assert_eq!(label(StreamSessionState::Connecting, "Den"), "Connecting…");
    // The first stream downloads Moonlight while it prepares.
    let with_moonlight = |state, percent| {
        let moonlight = StreamingToolStatus {
            state,
            version: None,
            percent,
            error: None,
        };
        stream_busy_label(
            &session(StreamSessionState::Preparing, "Den"),
            Some(&moonlight),
        )
    };
    assert_eq!(
        with_moonlight(StreamingToolStatusState::Downloading, Some(41.6)),
        "Downloading Moonlight… 42%"
    );
    assert_eq!(
        with_moonlight(StreamingToolStatusState::Downloading, None),
        "Downloading Moonlight…"
    );
    assert_eq!(
        with_moonlight(StreamingToolStatusState::Installed, None),
        "Starting on Den…"
    );
}

// --- host_offline_wait -------------------------------------------------------------------------------------------

fn download(state: RomDownloadProgressState) -> RomDownloadProgress {
    RomDownloadProgress {
        game_id: "remote:h1:rom:snes:x".to_string(),
        host_id: "h1".to_string(),
        state,
        bytes_done: 50,
        bytes_total: 200,
        percent: 25.0,
        message: None,
        host_offline: None,
        installed_game_id: None,
    }
}

#[test]
fn reads_mains_host_offline_message_off_a_failed_download_only() {
    let failed = |message: Option<&str>, host_offline| RomDownloadProgress {
        message: message.map(str::to_string),
        host_offline,
        ..download(RomDownloadProgressState::Failed)
    };
    let wait = |progress: RomDownloadProgress| host_offline_wait(Some(&progress));
    let waiting = "Waiting for Living Room PC to come back online";
    assert_eq!(
        wait(failed(Some(waiting), Some(true))).as_deref(),
        Some(waiting)
    );
    // The flag decides, not the words (they are translated).
    let spanish = "Esperando a que Living Room PC vuelva a estar en línea";
    assert_eq!(
        wait(failed(Some(spanish), Some(true))).as_deref(),
        Some(spanish)
    );
    assert_eq!(wait(failed(Some(waiting), None)), None);
    assert_eq!(
        wait(RomDownloadProgress {
            state: RomDownloadProgressState::Downloading,
            ..failed(Some(waiting), Some(true))
        }),
        None
    );
    assert_eq!(wait(failed(Some("The host lists no files"), None)), None);
    assert_eq!(wait(failed(None, None)), None);
    assert_eq!(host_offline_wait(None), None);
}

// --- rom_download_progress_view ----------------------------------------------------------------------------------

#[test]
fn maps_a_running_download_with_known_size() {
    let base = download(RomDownloadProgressState::Downloading);
    assert_eq!(
        rom_download_progress_view(&base),
        ProgressView {
            state: InstallState::Downloading,
            percent: Some(25.0),
            bytes_done: Some(50),
            bytes_total: Some(200),
            message: Some("Downloading…".to_string()),
            stalled: None,
        }
    );
    assert!(download_running(Some(&base)));
}

#[test]
fn is_indeterminate_while_the_size_is_unknown_and_maps_the_end_states() {
    let view = rom_download_progress_view(&RomDownloadProgress {
        bytes_total: 0,
        percent: 0.0,
        ..download(RomDownloadProgressState::Downloading)
    });
    assert_eq!(view.percent, None);
    let state = |state| rom_download_progress_view(&download(state)).state;
    assert_eq!(state(RomDownloadProgressState::Done), InstallState::Done);
    assert_eq!(
        state(RomDownloadProgressState::Cancelled),
        InstallState::Failed
    );
    assert!(!download_running(Some(&download(
        RomDownloadProgressState::Failed
    ))));
    assert!(!download_running(None));
}

#[test]
fn reads_a_paused_download_as_waiting_paused_keeping_what_it_reached_and_not_running() {
    let paused = download(RomDownloadProgressState::Paused);
    assert_eq!(
        rom_download_progress_view(&paused),
        ProgressView {
            state: InstallState::Queued,
            percent: Some(25.0),
            bytes_done: Some(50),
            bytes_total: Some(200),
            message: Some("Paused".to_string()),
            stalled: None,
        }
    );
    assert!(!download_running(Some(&paused)));
}

// --- host_chip_label ---------------------------------------------------------------------------------------------

#[test]
fn names_the_host() {
    assert_eq!(host_chip_label(&info(json!({}))), "On Living Room PC");
}

// --- remote_size_text --------------------------------------------------------------------------------------------

#[test]
fn is_a_downloadable_roms_set_size() {
    let rom = remote_game(
        "rom:snes:x",
        json!({ "source": "rom" }),
        json!({ "downloadable": true, "sizeBytes": 4 * 1024 * 1024 }),
    );
    assert_eq!(
        remote_size_text(&rom),
        Some(InstallSizeText {
            label: "Download size".to_string(),
            value: "4 MB".to_string(),
            estimate: false,
        })
    );
}

#[test]
fn is_null_for_streamed_and_local_games() {
    let streamed = remote_game("steam:1", json!({}), json!({ "sizeBytes": 100 }));
    assert_eq!(remote_size_text(&streamed), None);
    assert_eq!(remote_size_text(&plain("steam:1")), None);
}

// --- local_on_host / host_games_shown ----------------------------------------------------------------------------

#[test]
fn keeps_this_pcs_uninstalled_copy_of_a_game_a_host_streams_so_it_never_vanishes() {
    let owned = game("steam:1", json!({ "installed": false }));
    let hidden = game("steam:2", json!({ "installed": false, "hidden": true }));
    let not_streamable = game("steam:3", json!({ "installed": false }));
    let installed = plain("steam:4");
    let lib = library(
        vec![hosted("steam:9")],
        also([
            ("steam:1", vec![info(json!({}))]),
            ("steam:2", vec![info(json!({ "hostGameId": "steam:2" }))]),
            (
                "steam:3",
                vec![info(
                    json!({ "hostGameId": "steam:3", "streamable": false }),
                )],
            ),
            ("steam:4", vec![info(json!({ "hostGameId": "steam:4" }))]),
        ]),
    );
    let games = [owned.clone(), hidden, not_streamable, installed.clone()];
    assert_eq!(local_on_host(&games, Some(&lib), true), [owned.clone()]);
    assert_eq!(local_on_host(&games, Some(&lib), false), []);
    let shown = host_games_shown(&games, Some(&lib), true);
    assert_eq!(ids(&shown), ["steam:1", "remote:h1:steam:9"]);
    // With showUninstalled off visible_games keeps only steam:4; the streamable copy still shows, once.
    let each_once = ["steam:4", "steam:1", "remote:h1:steam:9"];
    assert_eq!(
        ids(&with_remote_games(&[installed.clone()], &shown)),
        each_once
    );
    assert_eq!(
        ids(&with_remote_games(&[installed, owned], &shown)),
        each_once
    );
}

#[test]
fn does_not_bring_back_an_old_record_its_recompilation_stands_in_for_beside_the_copy_on_this_pc() {
    // The user's library: SSX (2012) scanned twice on Xbox 360. The old record's game folder is gone and its
    // recompilation plays in its place; the disc image found later is the copy on this PC. The host has the game too.
    let rom = |id: &str, installed: bool| {
        game(
            id,
            json!({
                "source": "rom",
                "platformId": "xbox360",
                "title": "SSX",
                "installed": installed,
                "metadata": {
                    "releaseDate": "2012-02-28",
                    "recomp": {
                        "titleKey": "xbox360:ssx",
                        "count": 3,
                        "installed": ["github:amarillonl/ssx-recomp"],
                        "preferred": "github:amarillonl/ssx-recomp",
                        "updatedAt": "2026-11-19T22:07:50.443Z"
                    }
                }
            }),
        )
    };
    let old = rom("rom:xbox360:old", false);
    let image = rom("rom:xbox360:image", true);
    let on_host = || vec![info(json!({ "hostGameId": "rom:xbox360:image" }))];
    let lib = library(
        vec![],
        also([
            ("rom:xbox360:old", on_host()),
            ("rom:xbox360:image", on_host()),
        ]),
    );
    let games = [old.clone(), image];
    // visible_games leaves the old record out; the host having the game must not add it again.
    let visible = visible_games(&games, None::<GameVisibility>);
    assert_eq!(ids(&visible), ["rom:xbox360:image"]);
    assert_eq!(local_on_host(&games, Some(&lib), true), []);
    let pool = with_remote_games(&visible, &host_games_shown(&games, Some(&lib), true));
    assert_eq!(ids(&pool), ["rom:xbox360:image"]);
    let cards: Vec<Game> = collapse(&pool).into_iter().map(|g| g.game).collect();
    assert_eq!(ids(&cards), ["rom:xbox360:image"]);
    // Without the copy on this PC the old record is the game: it stays, playable through its recompilation.
    assert_eq!(
        local_on_host(std::slice::from_ref(&old), Some(&lib), true),
        [old.clone()]
    );
}

// --- local_copy_of_host_game -------------------------------------------------------------------------------------

fn from_host(host_id: &str, host_game_id: &str) -> RemoteGameInfo {
    RemoteGameInfo {
        host_id: host_id.to_string(),
        host_game_id: host_game_id.to_string(),
        ..Default::default()
    }
}

#[test]
fn finds_the_game_this_pc_got_from_a_host_by_the_host_game_it_came_from() {
    let on = also([
        ("rom:ps2:abc", vec![from_host("h1", "rom:ps2:ssx3")]),
        (
            "steam:620",
            vec![from_host("h1", "steam:620"), from_host("h2", "steam:620")],
        ),
    ]);
    let copy = |id: &str| local_copy_of_host_game(id, Some(&on), None);
    assert_eq!(
        copy("remote:h1:rom:ps2:ssx3").as_deref(),
        Some("rom:ps2:abc")
    );
    assert_eq!(copy("remote:h2:steam:620").as_deref(), Some("steam:620"));
    // Another host's copy of that game, another game, or not a host game: none.
    assert_eq!(copy("remote:h2:rom:ps2:ssx3"), None);
    assert_eq!(copy("remote:h1:rom:ps2:other"), None);
    assert_eq!(copy("rom:ps2:abc"), None);
    assert_eq!(
        local_copy_of_host_game("remote:h1:rom:ps2:ssx3", None, None),
        None
    );
}

#[test]
fn takes_only_a_game_in_the_library_when_asked_to() {
    let on = also([
        ("rom:ps2:gone", vec![from_host("h1", "g")]),
        ("rom:ps2:here", vec![from_host("h1", "g")]),
    ]);
    let here = |id: &str| id == "rom:ps2:here";
    assert_eq!(
        local_copy_of_host_game("remote:h1:g", Some(&on), Some(&here)).as_deref(),
        Some("rom:ps2:here")
    );
}

// --- busy_recomp_source ------------------------------------------------------------------------------------------

/// Added with the port: busyRecompSource had no test here.
#[test]
fn finds_the_first_source_with_a_download_or_a_queue_place() {
    struct Source(&'static str);
    impl HasRemoteId for Source {
        fn remote_id(&self) -> &str {
            self.0
        }
    }
    let sources = [Source("remote:h1:a"), Source("remote:h1:b")];
    let queued: InstallQueueEntry = serde_json::from_value(json!({
        "gameId": "remote:h1:b",
        "title": "B",
        "kind": "host-rom",
        "source": "host",
        "from": "Den",
        "state": "waiting",
        "addedAt": "2026-01-01T00:00:00.000Z"
    }))
    .expect("a queue entry");
    let none: IndexMap<String, RomDownloadProgress> = IndexMap::new();
    let busy = |downloads: &IndexMap<String, RomDownloadProgress>, entries: &[_]| {
        busy_recomp_source(&sources, downloads, entries).map(|source| source.0)
    };
    assert_eq!(busy(&none, &[]), None);
    assert_eq!(busy(&none, &[queued.clone()]), Some("remote:h1:b"));
    let a = download(RomDownloadProgressState::Downloading);
    let downloads = IndexMap::from([("remote:h1:a".to_string(), a)]);
    assert_eq!(busy(&downloads, &[queued]), Some("remote:h1:a"));
}
