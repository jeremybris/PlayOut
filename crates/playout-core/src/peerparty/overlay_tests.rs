//! Port of `src/main/peerparty/overlay.test.ts`.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use indexmap::IndexMap;
use playout_shared::peerparty::{
    PeerPartyInviteResult, PeerPartyInviteResultResult, PeerPartyMode, PeerPartyOverlayStatus,
    PeerPartyOverlayStatusLan, PeerPartyOverlayTarget, PeerPartySession, PeerPartySessionMode,
};
use regex::Regex;

use super::overlay::{
    create_peer_party_overlay, game_tag, invite_result, overlay_status, parse_board_file,
    parse_board_name, parse_heard_file, read_board, BoardEntry, BoardIo, BoardName, BoardNameKind,
    BoardReading, OverlayStatusOptions, PeerPartyOverlay, PeerPartyOverlayDeps,
    PeerPartyOverlayHelper, INVITE_MESSAGES, LAN_STARTING_MS, NODE_BOARD_IO,
};
use crate::logger::Logger;
use crate::overlay::ingame::helper::PeerPartyInviteAnswer;
use crate::util::fs::io_error_from_code;

const GAME: &str = "steam:1145360";
const OTHER_GAME: &str = "steam:892970";
const ME: &str = "0123456789abcdef0123456789abcdef";
const TWIN: &str = "fedcba9876543210fedcba9876543210";
const FAR: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const FAR2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const DIR: &str = "C:\\PlayOut\\PeerParty\\peerparty-data\\peers";

/// A `.peer` file as PeerParty writes it (core/src/mesh.rs `Board::open`).
fn peer_file(game: &str) -> String {
    format!("{game}\n47590\n51234\n")
}

fn peer_name(id: &str, game: &str) -> String {
    format!("{id}.{}.peer", game_tag(game))
}

fn heard_name(id: &str, game: &str) -> String {
    format!("{id}.{}.heard", game_tag(game))
}

/// A board folder in memory: files by name, and the ones a running copy holds.
struct FakeIo {
    files: IndexMap<String, String>,
    held: Vec<String>,
}

fn fake_io(files: &[(String, String)], held: &[String]) -> FakeIo {
    FakeIo {
        files: files.iter().cloned().collect(),
        held: held.to_vec(),
    }
}

/// The file's name inside the board folder.
fn name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[async_trait]
impl BoardIo for FakeIo {
    async fn readdir(&self, dir: &Path) -> io::Result<Vec<String>> {
        if dir != Path::new(DIR) {
            return Err(io_error_from_code("ENOENT"));
        }
        Ok(self.files.keys().cloned().collect())
    }

    async fn read_file(&self, path: &Path) -> io::Result<String> {
        self.files
            .get(&name_of(path))
            .cloned()
            .ok_or_else(|| io_error_from_code("ENOENT"))
    }

    async fn held(&self, path: &Path) -> bool {
        self.held.contains(&name_of(path))
    }
}

// describe('PeerParty board files')

#[test]
fn reads_board_file_names_and_game_tags_as_peerparty_makes_them() {
    // core/src/id.rs game_tag: the first 6 bytes of the key's SHA-256.
    assert!(Regex::new(r"^[0-9a-f]{12}$")
        .expect("pattern")
        .is_match(&game_tag("steam:1145360")));
    assert_eq!(game_tag("a"), "ca978112ca1b");
    assert_eq!(
        parse_board_name(&format!("{ME}.ca978112ca1b.peer")),
        Some(BoardName {
            id: ME.to_string(),
            tag: "ca978112ca1b".to_string(),
            kind: BoardNameKind::Peer,
        })
    );
    assert_eq!(
        parse_board_name(&format!("{}.CA978112CA1B.heard", ME.to_uppercase())),
        Some(BoardName {
            id: ME.to_string(),
            tag: "ca978112ca1b".to_string(),
            kind: BoardNameKind::Heard,
        })
    );
    for name in [
        "readme.txt".to_string(),
        format!("{ME}.peer"),
        format!("{ME}.ca97.peer"),
        format!("{ME}.ca978112ca1b.peer.tmp"),
    ] {
        assert_eq!(parse_board_name(&name), None, "{name}");
    }
}

#[test]
fn reads_a_peer_file_and_refuses_anything_else() {
    let entry = BoardEntry {
        game: GAME.to_string(),
        discovery_port: 47590,
        tcp_port: 51234,
    };
    assert_eq!(parse_board_file(&peer_file(GAME)), Some(entry.clone()));
    assert_eq!(
        parse_board_file(&format!("{GAME}\r\n47590\r\n51234")),
        Some(entry)
    );
    assert_eq!(parse_board_file(""), None);
    assert_eq!(parse_board_file(&format!("{GAME}\n47590\n")), None);
    assert_eq!(parse_board_file(&format!("{GAME}\n47590\n99999\n")), None);
    assert_eq!(parse_board_file(&format!("{GAME}\nport\n51234\n")), None);
    assert_eq!(
        parse_board_file(&format!("{GAME}\n47590\n51234\nmore\n")),
        None
    );
}

#[test]
fn takes_only_the_ids_of_a_heard_file_never_the_addresses() {
    let text =
        format!("{FAR} 192.168.1.20 50001\n{FAR2} 192.168.1.21 50002\n{FAR} 192.168.1.20 50001\n");
    assert_eq!(
        parse_heard_file(&text),
        Some(vec![FAR.to_string(), FAR2.to_string()])
    );
    assert_eq!(parse_heard_file(""), Some(vec![]));
    assert_eq!(parse_heard_file(&format!("{FAR} 192.168.1.20\n")), None);
    assert_eq!(parse_heard_file("not-an-id 192.168.1.20 50001\n"), None);
    assert_eq!(
        parse_heard_file(&format!("{FAR} 192.168.1.20 50001 extra\n")),
        None
    );
}

// describe('readBoard')

#[tokio::test]
async fn counts_this_pc_and_the_players_heard_from_other_pcs_for_live_copies_only() {
    let io = fake_io(
        &[
            (peer_name(ME, GAME), peer_file(GAME)),
            (
                heard_name(ME, GAME),
                format!("{FAR} 192.168.1.20 50001\n{FAR2} 192.168.1.21 50002\n"),
            ),
            // A second copy of the game on this PC (another player), which heard one of the same.
            (peer_name(TWIN, GAME), peer_file(GAME)),
            (
                heard_name(TWIN, GAME),
                format!("{FAR} 192.168.1.20 50001\n"),
            ),
            // A copy that is gone: its file is no longer held, and its list is not read.
            (peer_name(&FAR2.replace('b', "c"), GAME), peer_file(GAME)),
            ("notes.txt".to_string(), "not a board file".to_string()),
        ],
        &[peer_name(ME, GAME), peer_name(TWIN, GAME)],
    );
    assert_eq!(
        read_board(DIR, &io).await,
        BoardReading {
            live: true,
            players: Some(4)
        }
    );
}

#[tokio::test]
async fn is_not_live_when_no_board_file_is_held_or_the_folder_is_missing() {
    let io = fake_io(&[(peer_name(ME, GAME), peer_file(GAME))], &[]);
    let off = BoardReading {
        live: false,
        players: None,
    };
    assert_eq!(read_board(DIR, &io).await, off);
    assert_eq!(read_board("C:\\elsewhere", &io).await, off);
}

#[tokio::test]
async fn counts_the_game_with_the_most_copies_when_two_games_are_on_the_board() {
    let io = fake_io(
        &[
            (peer_name(ME, OTHER_GAME), peer_file(OTHER_GAME)),
            (peer_name(ME, GAME), peer_file(GAME)),
            (peer_name(TWIN, GAME), peer_file(GAME)),
        ],
        &[
            peer_name(ME, OTHER_GAME),
            peer_name(ME, GAME),
            peer_name(TWIN, GAME),
        ],
    );
    assert_eq!(
        read_board(DIR, &io).await,
        BoardReading {
            live: true,
            players: Some(2)
        }
    );
}

#[tokio::test]
async fn gives_no_count_when_the_files_do_not_read_as_expected() {
    // A held file whose tag is not its game's (a new format): no count, but LAN play still shows from the rest.
    let wrong_tag = fake_io(
        &[
            (peer_name(ME, GAME), peer_file(GAME)),
            (peer_name(TWIN, GAME), peer_file(OTHER_GAME)),
        ],
        &[peer_name(ME, GAME), peer_name(TWIN, GAME)],
    );
    let no_count = BoardReading {
        live: true,
        players: None,
    };
    assert_eq!(read_board(DIR, &wrong_tag).await, no_count);
    let bad_heard = fake_io(
        &[
            (peer_name(ME, GAME), peer_file(GAME)),
            (heard_name(ME, GAME), "something else\n".to_string()),
        ],
        &[peer_name(ME, GAME)],
    );
    assert_eq!(read_board(DIR, &bad_heard).await, no_count);
    let only_bad = fake_io(
        &[(peer_name(ME, GAME), "garbage".to_string())],
        &[peer_name(ME, GAME)],
    );
    assert_eq!(
        read_board(DIR, &only_bad).await,
        BoardReading {
            live: false,
            players: None
        }
    );
}

#[tokio::test]
async fn reads_a_free_file_as_not_held_without_changing_it_node_io() {
    let dir = tempfile::Builder::new()
        .prefix("playout-pp-board-")
        .tempdir()
        .expect("a temp folder");
    let file = dir.path().join(peer_name(ME, GAME));
    std::fs::write(&file, peer_file(GAME)).expect("write");
    assert!(!NODE_BOARD_IO.held(&file).await);
    assert_eq!(
        NODE_BOARD_IO.read_file(&file).await.expect("the file"),
        peer_file(GAME)
    );
    assert!(!NODE_BOARD_IO.held(&dir.path().join("missing.peer")).await);
}

/// 1 000 000 ms after the epoch, as `new Date(1_000_000).toISOString()` writes it.
const STARTED_AT: &str = "1970-01-01T00:16:40.000Z";

fn session(over: impl FnOnce(&mut PeerPartySession)) -> PeerPartySession {
    let mut session = PeerPartySession {
        game_id: "g1".to_string(),
        title: "Spelunky 2".to_string(),
        started_at: STARTED_AT.to_string(),
        exe: "D:\\Games\\Spelunky 2\\Spel2.exe".to_string(),
        pid: None,
        mode: None,
        players: None,
    };
    over(&mut session);
    session
}

fn target(game_id: Option<&str>, program: Option<&str>) -> PeerPartyOverlayTarget {
    PeerPartyOverlayTarget {
        game_id: game_id.map(str::to_string),
        program: program.map(str::to_string),
    }
}

fn status(
    session: Option<PeerPartySession>,
    target: PeerPartyOverlayTarget,
    board: Option<BoardReading>,
    now: i64,
) -> PeerPartyOverlayStatus {
    overlay_status(OverlayStatusOptions {
        session,
        target,
        board,
        now,
    })
}

fn inactive() -> PeerPartyOverlayStatus {
    PeerPartyOverlayStatus {
        active: false,
        game_title: None,
        lan: PeerPartyOverlayStatusLan::Off,
        players: None,
        mode: None,
        split_players: None,
    }
}

// describe('overlayStatus')

const AT: i64 = 1_000_000;

#[test]
fn is_inactive_without_a_session_or_over_another_game() {
    assert_eq!(status(None, target(None, None), None, AT), inactive());
    assert_eq!(
        status(Some(session(|_| {})), target(Some("g2"), None), None, AT),
        inactive()
    );
    assert!(
        !status(
            Some(session(|_| {})),
            target(None, Some("Other.exe")),
            None,
            AT
        )
        .active
    );
}

#[test]
fn follows_the_game_the_overlay_is_over_its_program_or_any_game_when_it_is_over_none() {
    for t in [
        target(Some("g1"), None),
        target(None, Some("spel2.EXE")),
        target(None, None),
    ] {
        assert!(status(Some(session(|_| {})), t, None, AT).active);
    }
}

#[test]
fn says_on_with_the_count_starting_then_off() {
    let live = BoardReading {
        live: true,
        players: Some(3),
    };
    assert_eq!(
        status(Some(session(|_| {})), target(None, None), Some(live), AT),
        PeerPartyOverlayStatus {
            active: true,
            game_title: Some("Spelunky 2".to_string()),
            lan: PeerPartyOverlayStatusLan::On,
            players: Some(3),
            mode: None,
            split_players: None,
        }
    );
    assert_eq!(
        status(
            Some(session(|_| {})),
            target(None, None),
            Some(BoardReading {
                live: true,
                players: None
            }),
            AT
        ),
        PeerPartyOverlayStatus {
            active: true,
            game_title: Some("Spelunky 2".to_string()),
            lan: PeerPartyOverlayStatusLan::On,
            players: None,
            mode: None,
            split_players: None,
        }
    );
    let off = BoardReading {
        live: false,
        players: None,
    };
    assert_eq!(
        status(
            Some(session(|_| {})),
            target(None, None),
            Some(off),
            AT + 1000
        )
        .lan,
        PeerPartyOverlayStatusLan::Starting
    );
    assert_eq!(
        status(
            Some(session(|_| {})),
            target(None, None),
            Some(off),
            AT + LAN_STARTING_MS
        )
        .lan,
        PeerPartyOverlayStatusLan::Off
    );
}

// describe('overlayStatus in split-screen')

#[test]
fn says_how_many_players_share_this_pc_with_no_lan_state_from_the_board() {
    let split = session(|s| {
        s.mode = Some(PeerPartySessionMode::Split);
        s.players = Some(3);
    });
    let live = BoardReading {
        live: true,
        players: Some(5),
    };
    assert_eq!(
        status(
            Some(split.clone()),
            target(None, None),
            Some(live),
            1_000_000
        ),
        PeerPartyOverlayStatus {
            active: true,
            game_title: Some("Spelunky 2".to_string()),
            lan: PeerPartyOverlayStatusLan::Off,
            players: None,
            mode: Some(PeerPartyMode::Split),
            split_players: Some(3),
        }
    );
    assert!(!status(Some(split), target(Some("g2"), None), None, 1).active);
}

// describe('the LAN invite')

fn result(result: PeerPartyInviteResultResult, message: Option<String>) -> PeerPartyInviteResult {
    PeerPartyInviteResult { result, message }
}

#[test]
fn maps_the_helper_answer_to_what_the_tab_says() {
    assert_eq!(
        invite_result(Some(&PeerPartyInviteAnswer::Ok { taken: true }), true),
        result(PeerPartyInviteResultResult::Sent, None)
    );
    assert_eq!(
        invite_result(Some(&PeerPartyInviteAnswer::Ok { taken: false }), true),
        result(PeerPartyInviteResultResult::None, None)
    );
    assert_eq!(
        invite_result(
            Some(&PeerPartyInviteAnswer::Failed {
                error: "Access is denied".to_string()
            }),
            true
        ),
        result(
            PeerPartyInviteResultResult::Error,
            Some("Access is denied".to_string())
        )
    );
    assert_eq!(
        invite_result(None, true),
        result(
            PeerPartyInviteResultResult::Error,
            Some(INVITE_MESSAGES.no_answer())
        )
    );
    assert_eq!(
        invite_result(None, false),
        result(
            PeerPartyInviteResultResult::Error,
            Some(INVITE_MESSAGES.missing())
        )
    );
}

/// The helper as the tests fake it: whether it is there, its answer, and how often each was asked.
struct FakeHelper {
    present: bool,
    answer: Option<PeerPartyInviteAnswer>,
    available_calls: AtomicUsize,
    invite_calls: AtomicUsize,
}

#[async_trait]
impl PeerPartyOverlayHelper for FakeHelper {
    async fn available(&self) -> anyhow::Result<bool> {
        self.available_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.present)
    }

    async fn peer_party_invite(&self) -> anyhow::Result<Option<PeerPartyInviteAnswer>> {
        self.invite_calls.fetch_add(1, Ordering::SeqCst);
        // The answer comes later, as a real helper's does: two presses can meet.
        tokio::task::yield_now().await;
        Ok(self.answer.clone())
    }
}

struct Fixture {
    o: PeerPartyOverlay,
    helper: Arc<FakeHelper>,
    while_game_runs: Arc<AtomicUsize>,
}

/// `current`: None for the default session, `Some(None)` for no session.
fn overlay(
    answer: Option<PeerPartyInviteAnswer>,
    present: Option<bool>,
    current: Option<Option<PeerPartySession>>,
) -> Fixture {
    let helper = Arc::new(FakeHelper {
        present: present.unwrap_or(true),
        answer,
        available_calls: AtomicUsize::new(0),
        invite_calls: AtomicUsize::new(0),
    });
    let while_game_runs = Arc::new(AtomicUsize::new(0));
    let calls = while_game_runs.clone();
    let current = current.unwrap_or_else(|| Some(session(|_| {})));
    let o = create_peer_party_overlay(PeerPartyOverlayDeps {
        log: Logger::silent(),
        session: Arc::new(move || current.clone()),
        overlay_state: Arc::new(|| target(Some("g1"), None)),
        data_dir: "C:\\PlayOut\\PeerParty\\peerparty-data".into(),
        helper: helper.clone(),
        while_game_runs: Arc::new(move |work| {
            calls.fetch_add(1, Ordering::SeqCst);
            async move { Ok(work.await) }.boxed()
        }),
        io: Some(Arc::new(fake_io(&[], &[]))),
        now: Some(Arc::new(|| 1_000_000)),
    });
    Fixture {
        o,
        helper,
        while_game_runs,
    }
}

fn taken(taken: bool) -> Option<PeerPartyInviteAnswer> {
    Some(PeerPartyInviteAnswer::Ok { taken })
}

#[tokio::test]
async fn asks_through_the_helper_with_the_paused_game_running_and_says_whether_a_game_took_it() {
    let sent = overlay(taken(true), None, None);
    assert_eq!(
        sent.o.invite().await,
        result(PeerPartyInviteResultResult::Sent, None)
    );
    assert_eq!(sent.while_game_runs.load(Ordering::SeqCst), 1);
    assert_eq!(sent.helper.invite_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        overlay(taken(false), None, None).o.invite().await,
        result(PeerPartyInviteResultResult::None, None)
    );
    assert_eq!(
        overlay(
            Some(PeerPartyInviteAnswer::Failed {
                error: "boom".to_string()
            }),
            None,
            None
        )
        .o
        .invite()
        .await,
        result(PeerPartyInviteResultResult::Error, Some("boom".to_string()))
    );
}

#[tokio::test]
async fn says_the_helper_is_missing_without_asking_it() {
    let missing = overlay(None, Some(false), None);
    assert_eq!(
        missing.o.invite().await,
        result(
            PeerPartyInviteResultResult::Error,
            Some(INVITE_MESSAGES.missing())
        )
    );
    assert_eq!(missing.helper.invite_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn sends_nothing_without_a_peerparty_session_under_the_overlay() {
    let none = overlay(taken(true), None, Some(None));
    assert_eq!(
        none.o.invite().await,
        result(
            PeerPartyInviteResultResult::None,
            Some(INVITE_MESSAGES.no_session())
        )
    );
    assert_eq!(none.helper.invite_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn invites_no_one_from_a_split_screen_session_every_player_is_on_this_pc() {
    let split = overlay(
        taken(true),
        None,
        Some(Some(session(|s| {
            s.mode = Some(PeerPartySessionMode::Split);
            s.players = Some(2);
        }))),
    );
    assert_eq!(
        split.o.invite().await.result,
        PeerPartyInviteResultResult::None
    );
    assert_eq!(split.helper.invite_calls.load(Ordering::SeqCst), 0);
    let status = split.o.status().await;
    assert!(status.active);
    assert_eq!(status.mode, Some(PeerPartyMode::Split));
    assert_eq!(status.split_players, Some(2));
}

#[tokio::test]
async fn shows_nothing_for_an_offline_mode_session_no_tab_no_board_no_invite() {
    let offline_session = || session(|s| s.mode = Some(PeerPartySessionMode::Offline));
    let offline = overlay(taken(true), None, Some(Some(offline_session())));
    assert_eq!(offline.o.status().await, inactive());
    assert_eq!(
        offline.o.invite().await.result,
        PeerPartyInviteResultResult::None
    );
    assert_eq!(offline.helper.invite_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        status(
            Some(offline_session()),
            target(None, None),
            Some(BoardReading {
                live: true,
                players: Some(3)
            }),
            1_000_000
        ),
        inactive()
    );
}

#[tokio::test]
async fn shares_one_invite_between_two_presses() {
    let both = overlay(taken(true), None, None);
    let (a, b) = tokio::join!(both.o.invite(), both.o.invite());
    assert_eq!(a, result(PeerPartyInviteResultResult::Sent, None));
    assert_eq!(b, a);
    assert_eq!(both.helper.invite_calls.load(Ordering::SeqCst), 1);
    // The invite is over: the next press asks again.
    both.o.invite().await;
    assert_eq!(both.helper.invite_calls.load(Ordering::SeqCst), 2);
}

/// Rust only: a TS promise runs without anyone waiting for it, a Rust future does not unless it is a task.
#[tokio::test]
async fn an_invite_nobody_waits_for_any_more_still_ends() {
    let left = overlay(taken(true), None, None);
    // Asked, then dropped before the answer.
    assert!(left.o.invite().now_or_never().is_none());
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(left.helper.invite_calls.load(Ordering::SeqCst), 1);
    // It is over: the next press is a new invite.
    assert_eq!(
        left.o.invite().await,
        result(PeerPartyInviteResultResult::Sent, None)
    );
    assert_eq!(left.helper.invite_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn reads_the_board_only_for_an_active_session() {
    let active = overlay(None, None, None);
    assert_eq!(
        active.o.status().await,
        PeerPartyOverlayStatus {
            active: true,
            game_title: Some("Spelunky 2".to_string()),
            lan: PeerPartyOverlayStatusLan::Starting,
            players: None,
            mode: None,
            split_players: None,
        }
    );
    let idle = overlay(None, None, Some(None));
    assert_eq!(idle.o.status().await, inactive());
}
