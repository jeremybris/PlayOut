//! The overlay's PeerParty tab (docs/home-overlay.md, "PeerParty"), shown in place of Friends while a game runs
//! through PeerParty. PeerParty has no public list of players: its overlay pipe is private, so names and invites to
//! one player are out of reach. What another program can see, read-only:
//!
//! - The peer board (PeerParty's core/src/mesh.rs, `Board`): each running copy of PeerParty's LAN engine keeps
//!   `<data>\peers\<peer id>.<game tag>.peer` (three lines: the game key, the discovery port, the TCP port), open
//!   without write or delete sharing for as long as it runs. `<id>.<tag>.heard` lists the peers that copy heard from
//!   other PCs ("id ip port" lines, kept 5 s). The ids count the players; the addresses are never read out or shown.
//! - The invite: the named events `Local\peerparty.invite.last` / `.ack`, set by PlayOutIngame64.exe
//!   (`peerparty-invite`), as PeerParty's own Invite button does (launcher/src/backend/windows/invite.rs).
//!
//! The board's format is PeerParty's own, not a promise: whatever does not read as expected shows no count.
//!
//! Port of `src/main/peerparty/overlay.ts`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::peerparty::{
    peer_party_for_overlay, PeerPartyInviteResult, PeerPartyInviteResultResult, PeerPartyMode,
    PeerPartyOverlayStatus, PeerPartyOverlayStatusLan, PeerPartyOverlayTarget, PeerPartySession,
    PeerPartySessionMode,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use crate::achievements::scan_scheduler::date_parse_ms;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::overlay::ingame::helper::{IngameHelper, PeerPartyInviteAnswer};
use crate::util::fs::error_code;

/// PeerParty's board folder inside its data folder.
pub const PEERS_DIR: &str = "peers";
/// How long after the start "Starting…" shows before a missing board reads as LAN play being off.
pub const LAN_STARTING_MS: i64 = 90_000;
/// Board files read at most (PeerParty keeps 256 heard peers per copy; a folder this full is not its own).
const MAX_ENTRIES: usize = 512;
/// Board files are a few lines long; more than this is not one.
const MAX_FILE_BYTES: usize = 16 * 1024;

/// A PeerParty id: 16 bytes as hex (core/src/id.rs `PeerId::hex`).
static ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{32}$").expect("valid peer id pattern"));
/// `<id>.<game tag>.peer` / `.heard`; the tag is the first 6 bytes of the game key's SHA-256, as hex.
static BOARD_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([0-9a-fA-F]{32})\.([0-9a-fA-F]{12})\.(peer|heard)$")
        .expect("valid board name pattern")
});
static LINE_BREAK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\r?\n").expect("valid line break pattern"));
static PORT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{1,5}$").expect("valid port pattern"));

/// `BoardName.kind`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BoardNameKind {
    #[serde(rename = "peer")]
    Peer,
    #[serde(rename = "heard")]
    Heard,
}

impl BoardNameKind {
    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            BoardNameKind::Peer => "peer",
            BoardNameKind::Heard => "heard",
        }
    }
}

impl std::str::FromStr for BoardNameKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "peer" => Ok(BoardNameKind::Peer),
            "heard" => Ok(BoardNameKind::Heard),
            other => Err(anyhow::anyhow!("not a board file kind: {other}")),
        }
    }
}

impl std::fmt::Display for BoardNameKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BoardName {
    pub id: String,
    pub tag: String,
    pub kind: BoardNameKind,
}

/// A board file's name, or None for anything else in the folder.
pub fn parse_board_name(name: &str) -> Option<BoardName> {
    let m = BOARD_NAME.captures(name)?;
    Some(BoardName {
        id: m.get(1)?.as_str().to_lowercase(),
        tag: m.get(2)?.as_str().to_lowercase(),
        kind: m.get(3)?.as_str().parse().ok()?,
    })
}

/// PeerParty's game tag of a game key (core/src/id.rs `game_tag`).
pub fn game_tag(game_key: &str) -> String {
    let digest = Sha256::digest(game_key.as_bytes());
    hex::encode(digest)[..12].to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BoardEntry {
    pub game: String,
    pub discovery_port: u16,
    pub tcp_port: u16,
}

/// JS `String.prototype.trim`: Unicode white space, the line terminators and the byte order mark.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

fn port(text: Option<&str>) -> Option<u16> {
    let text = js_trim(text?);
    if !PORT.is_match(text) {
        return None;
    }
    let n: u32 = text.parse().ok()?;
    if (1..=65535).contains(&n) {
        u16::try_from(n).ok()
    } else {
        None
    }
}

/// A `.peer` file: the game key, the discovery port and the TCP port, one per line; None when it is not that.
pub fn parse_board_file(text: &str) -> Option<BoardEntry> {
    let lines: Vec<&str> = LINE_BREAK.split(text).collect();
    let game = lines.first().copied().filter(|game| !game.is_empty())?;
    let discovery_port = port(lines.get(1).copied())?;
    let tcp_port = port(lines.get(2).copied())?;
    if lines.iter().skip(3).any(|l| !js_trim(l).is_empty()) {
        return None;
    }
    Some(BoardEntry {
        game: game.to_string(),
        discovery_port,
        tcp_port,
    })
}

/// The peer ids of a `.heard` file ("id ip port" per line), or None when its lines do not read that way. Only the ids
/// are kept: the addresses are not PlayOut's to show.
pub fn parse_heard_file(text: &str) -> Option<Vec<String>> {
    let mut ids: IndexSet<String> = IndexSet::new();
    for line in LINE_BREAK.split(text).take(256) {
        let line = js_trim(line);
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split(' ');
        let id = parts.next().filter(|s| !s.is_empty())?;
        let _ip = parts.next().filter(|s| !s.is_empty())?;
        let p = parts.next();
        if parts.next().is_some() {
            return None;
        }
        port(p)?;
        let id = id.to_lowercase();
        if !ID.is_match(&id) {
            return None;
        }
        ids.insert(id);
    }
    Some(ids.into_iter().collect())
}

/// The file access the board reading needs (a fake in tests).
#[async_trait]
pub trait BoardIo: Send + Sync {
    async fn readdir(&self, dir: &Path) -> io::Result<Vec<String>>;
    /// The file's text; fails with code ENOENT (`ErrorKind::NotFound`) when it is gone.
    async fn read_file(&self, path: &Path) -> io::Result<String>;
    /// Whether a running PeerParty still holds the file (it is open without write sharing).
    async fn held(&self, path: &Path) -> bool;
}

/// The real files (TS `nodeBoardIo`).
#[derive(Debug, Clone, Copy, Default)]
pub struct NodeBoardIo;

/// The real files (TS `nodeBoardIo`).
pub static NODE_BOARD_IO: NodeBoardIo = NodeBoardIo;

/// The real files, as the `Arc` the overlay keeps (TS `nodeBoardIo`).
pub fn node_board_io() -> Arc<dyn BoardIo> {
    Arc::new(NodeBoardIo)
}

#[async_trait]
impl BoardIo for NodeBoardIo {
    async fn readdir(&self, dir: &Path) -> io::Result<Vec<String>> {
        let mut entries = tokio::fs::read_dir(dir).await?;
        let mut names = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        Ok(names)
    }

    async fn read_file(&self, path: &Path) -> io::Result<String> {
        let handle = tokio::fs::File::open(path).await?;
        let mut buffer: Vec<u8> = Vec::with_capacity(1024);
        handle
            .take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut buffer)
            .await?;
        if buffer.len() > MAX_FILE_BYTES {
            return Err(io::Error::other("not a board file"));
        }
        Ok(String::from_utf8_lossy(&buffer).into_owned())
    }

    /// PeerParty opens its board file sharing reading only (core/src/sys/windows.rs `open_board`, share mode 1), so
    /// an open for writing fails with a sharing violation (EBUSY) while that copy runs. Nothing is written, truncated
    /// or deleted: the handle is closed at once.
    async fn held(&self, path: &Path) -> bool {
        match tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .await
        {
            Ok(handle) => {
                drop(handle);
                false
            }
            Err(err) => error_code(&err) == "EBUSY",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BoardReading {
    /// A running copy of PeerParty's LAN engine is on the board (one game: the one with the most copies).
    pub live: bool,
    /// Players of that game on the network, this PC's included; None when the files did not read as expected.
    #[serde(default)]
    pub players: Option<i64>,
}

/// One live copy on the board: its peer id and its game's tag.
struct LiveCopy {
    id: String,
    tag: String,
}

/// Read PeerParty's board folder: the live copies (a `.peer` file still held, naming a game key whose tag is the one
/// in its name) grouped by game, the game with the most copies here, and its players: the distinct ids of its copies
/// on this PC and of the peers they heard from other PCs.
pub async fn read_board(peers_dir: impl AsRef<Path>, io: &dyn BoardIo) -> BoardReading {
    let peers_dir = peers_dir.as_ref();
    let names = match io.readdir(peers_dir).await {
        Ok(names) => names,
        Err(_) => {
            return BoardReading {
                live: false,
                players: None,
            }
        }
    };
    let mut by_game: IndexMap<String, Vec<LiveCopy>> = IndexMap::new();
    // A held `.peer` file that did not read as one: its game may be this one, so no count is given.
    let mut unreadable = false;
    for name in names.iter().take(MAX_ENTRIES) {
        let Some(parsed) = parse_board_name(name) else {
            continue;
        };
        if parsed.kind != BoardNameKind::Peer {
            continue;
        }
        let path = peers_dir.join(name);
        if !io.held(&path).await {
            continue;
        }
        let text = match io.read_file(&path).await {
            Ok(text) => text,
            Err(err) => {
                if error_code(&err) != "ENOENT" {
                    unreadable = true;
                }
                continue;
            }
        };
        let entry = match parse_board_file(&text) {
            Some(entry) if game_tag(&entry.game) == parsed.tag => entry,
            _ => {
                unreadable = true;
                continue;
            }
        };
        by_game.entry(entry.game).or_default().push(LiveCopy {
            id: parsed.id,
            tag: parsed.tag,
        });
    }
    // The game with the most copies here; the first one listed on a tie.
    let mut copies: Option<&Vec<LiveCopy>> = None;
    for list in by_game.values() {
        if copies.is_none_or(|best| list.len() > best.len()) {
            copies = Some(list);
        }
    }
    let Some(copies) = copies else {
        return BoardReading {
            live: false,
            players: None,
        };
    };

    let mut ids: IndexSet<String> = copies.iter().map(|c| c.id.clone()).collect();
    for copy in copies {
        let heard_path = peers_dir.join(format!("{}.{}.heard", copy.id, copy.tag));
        let text = match io.read_file(&heard_path).await {
            Ok(text) => text,
            // No file: that copy heard nobody from another PC (PeerParty deletes it when the list empties).
            Err(err) if error_code(&err) == "ENOENT" => continue,
            Err(_) => {
                return BoardReading {
                    live: true,
                    players: None,
                }
            }
        };
        let Some(heard) = parse_heard_file(&text) else {
            return BoardReading {
                live: true,
                players: None,
            };
        };
        ids.extend(heard);
    }
    BoardReading {
        live: true,
        players: if unreadable {
            None
        } else {
            Some(ids.len() as i64)
        },
    }
}

/// What [`overlay_status`] is given (the TS function's inline `input` object).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OverlayStatusOptions {
    pub session: Option<PeerPartySession>,
    /// The overlay's target: the `gameId` and `program` of its state.
    pub target: PeerPartyOverlayTarget,
    pub board: Option<BoardReading>,
    pub now: i64,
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

/// The status the tab shows, from the session, the overlay's target and the board.
pub fn overlay_status(input: OverlayStatusOptions) -> PeerPartyOverlayStatus {
    let Some(session) = input.session.as_ref() else {
        return inactive();
    };
    if !peer_party_for_overlay(Some(session), &input.target) {
        return inactive();
    }
    // Split-screen: every copy is on this PC; the tab says how many and which keys PeerParty takes, no LAN board.
    if session.mode == Some(PeerPartySessionMode::Split) {
        return PeerPartyOverlayStatus {
            active: true,
            game_title: Some(session.title.clone()),
            lan: PeerPartyOverlayStatusLan::Off,
            players: None,
            mode: Some(PeerPartyMode::Split),
            split_players: session.players,
        };
    }
    let young = date_parse_ms(&session.started_at)
        .is_some_and(|started_at| input.now - started_at < LAN_STARTING_MS);
    let live = input.board.is_some_and(|board| board.live);
    let players = input.board.and_then(|board| board.players);
    PeerPartyOverlayStatus {
        active: true,
        game_title: Some(session.title.clone()),
        lan: if live {
            PeerPartyOverlayStatusLan::On
        } else if young {
            PeerPartyOverlayStatusLan::Starting
        } else {
            PeerPartyOverlayStatusLan::Off
        },
        players: if live {
            players.filter(|n| *n > 0)
        } else {
            None
        },
        mode: None,
        split_players: None,
    }
}

/// The invite's messages, each read in PlayOut's language when it is asked for (TS getters).
#[derive(Debug, Clone, Copy, Default)]
pub struct InviteMessages;

impl InviteMessages {
    pub fn missing(&self) -> String {
        t_main("mainPeerParty.invite.missing", None)
    }

    pub fn no_answer(&self) -> String {
        t_main("mainPeerParty.invite.noAnswer", None)
    }

    pub fn no_session(&self) -> String {
        t_main("mainPeerParty.invite.noSession", None)
    }
}

pub const INVITE_MESSAGES: InviteMessages = InviteMessages;

/// What the tab says for the helper's answer.
pub fn invite_result(
    answer: Option<&PeerPartyInviteAnswer>,
    helper_present: bool,
) -> PeerPartyInviteResult {
    match answer {
        None => PeerPartyInviteResult {
            result: PeerPartyInviteResultResult::Error,
            message: Some(if helper_present {
                INVITE_MESSAGES.no_answer()
            } else {
                INVITE_MESSAGES.missing()
            }),
        },
        Some(PeerPartyInviteAnswer::Failed { error }) => PeerPartyInviteResult {
            result: PeerPartyInviteResultResult::Error,
            message: Some(error.clone()),
        },
        Some(PeerPartyInviteAnswer::Ok { taken }) => PeerPartyInviteResult {
            result: if *taken {
                PeerPartyInviteResultResult::Sent
            } else {
                PeerPartyInviteResultResult::None
            },
            message: None,
        },
    }
}

/// PlayOutIngame64.exe as the overlay's PeerParty tab uses it: is it there, and its `peerparty-invite`
/// (`PeerPartyOverlayDeps.helper`). An `Arc<dyn IngameHelper>` is one: pass `Arc::new(helper.clone())`.
#[async_trait]
pub trait PeerPartyOverlayHelper: Send + Sync {
    async fn available(&self) -> anyhow::Result<bool>;
    async fn peer_party_invite(&self) -> anyhow::Result<Option<PeerPartyInviteAnswer>>;
}

#[async_trait]
impl PeerPartyOverlayHelper for Arc<dyn IngameHelper> {
    async fn available(&self) -> anyhow::Result<bool> {
        Ok(IngameHelper::available(self.as_ref()).await)
    }

    async fn peer_party_invite(&self) -> anyhow::Result<Option<PeerPartyInviteAnswer>> {
        Ok(IngameHelper::peer_party_invite(self.as_ref()).await)
    }
}

/// The invite as [`PeerPartyOverlayDeps::while_game_runs`] gets it: not started until it is awaited.
pub type InviteWork = BoxFuture<'static, Option<PeerPartyInviteAnswer>>;

/// Runs the invite with the game the overlay paused running for that moment (its thread answers the invite).
///
/// PORT-NOTE: the TS `whileGameRuns<T>(work: () => Promise<T>)` was generic; its one use here is the invite, so the
/// seam is typed for that (a generic method would not be object-safe). The future given is the TS thunk: nothing of
/// it runs before it is awaited.
pub type WhileGameRuns = Arc<
    dyn Fn(InviteWork) -> BoxFuture<'static, anyhow::Result<Option<PeerPartyInviteAnswer>>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct PeerPartyOverlayDeps {
    pub log: Logger,
    pub session: Arc<dyn Fn() -> Option<PeerPartySession> + Send + Sync>,
    /// The overlay's target: the `gameId` and `program` of its state.
    pub overlay_state: Arc<dyn Fn() -> PeerPartyOverlayTarget + Send + Sync>,
    /// PlayOut's PeerParty data folder (peerparty-data, portable mode).
    pub data_dir: PathBuf,
    /// PlayOutIngame64.exe: is it there, and its `peerparty-invite`.
    pub helper: Arc<dyn PeerPartyOverlayHelper>,
    /// Run the invite with the game the overlay paused running for that moment (its thread answers the invite).
    pub while_game_runs: WhileGameRuns,
    pub io: Option<Arc<dyn BoardIo>>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

struct OverlayInner {
    deps: PeerPartyOverlayDeps,
    io: Arc<dyn BoardIo>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    peers_dir: PathBuf,
    /// One invite at a time: a second press while one waits for its answer shares it.
    inviting: Mutex<Option<Shared<BoxFuture<'static, PeerPartyInviteResult>>>>,
}

/// The TS `finally` of an invite: once it is over (or failed badly), the next press starts a new one.
struct InviteOver(Arc<OverlayInner>);

impl Drop for InviteOver {
    fn drop(&mut self) {
        // Taken out under the lock, dropped after it.
        let ended = self.0.inviting.lock().take();
        drop(ended);
    }
}

fn invite_failed() -> PeerPartyInviteResult {
    PeerPartyInviteResult {
        result: PeerPartyInviteResultResult::Error,
        message: Some(t_main("mainPeerParty.invite.failed", None)),
    }
}

impl OverlayInner {
    fn active(&self) -> Option<PeerPartySession> {
        let session = (self.deps.session)()?;
        peer_party_for_overlay(Some(&session), &(self.deps.overlay_state)()).then_some(session)
    }

    async fn ask(&self) -> anyhow::Result<PeerPartyInviteResult> {
        let deps = &self.deps;
        let present = deps.helper.available().await?;
        if !present {
            return Ok(invite_result(None, false));
        }
        let helper = deps.helper.clone();
        let log = deps.log.clone();
        let work: InviteWork = async move {
            match helper.peer_party_invite().await {
                Ok(answer) => answer,
                Err(err) => {
                    log.warn(format!("PeerParty invite: {err}"));
                    None
                }
            }
        }
        .boxed();
        let answer = (deps.while_game_runs)(work).await?;
        let result = invite_result(answer.as_ref(), true);
        // An empty message is left out (JS truthiness).
        let said = match result.message.as_deref().filter(|m| !m.is_empty()) {
            Some(message) => format!(" ({message})"),
            None => String::new(),
        };
        deps.log.info(format!(
            "PeerParty invite: {}{said}",
            result.result.as_str()
        ));
        Ok(result)
    }

    async fn send_invite(&self) -> PeerPartyInviteResult {
        // A split-screen session's copies are all on this PC: there is no one on the network to invite.
        match self.active() {
            Some(session) if session.mode != Some(PeerPartySessionMode::Split) => {}
            _ => {
                return PeerPartyInviteResult {
                    result: PeerPartyInviteResultResult::None,
                    message: Some(INVITE_MESSAGES.no_session()),
                }
            }
        }
        match self.ask().await {
            Ok(result) => result,
            Err(err) => {
                self.deps
                    .log
                    .warn(format!("PeerParty invite failed: {err}"));
                invite_failed()
            }
        }
    }
}

/// The overlay's PeerParty tab: its status and its "Invite everyone on the LAN".
#[derive(Clone)]
pub struct PeerPartyOverlay {
    inner: Arc<OverlayInner>,
}

impl PeerPartyOverlay {
    pub async fn status(&self) -> PeerPartyOverlayStatus {
        let inner = &self.inner;
        let board = match inner.active() {
            Some(session) if session.mode != Some(PeerPartySessionMode::Split) => {
                Some(read_board(&inner.peers_dir, inner.io.as_ref()).await)
            }
            _ => None,
        };
        overlay_status(OverlayStatusOptions {
            session: (inner.deps.session)(),
            target: (inner.deps.overlay_state)(),
            board,
            now: (inner.now)(),
        })
    }

    pub async fn invite(&self) -> PeerPartyInviteResult {
        let shared = {
            let mut inviting = self.inner.inviting.lock();
            match inviting.as_ref() {
                Some(running) => running.clone(),
                None => {
                    let inner = self.inner.clone();
                    // A task of its own: like the TS promise, it runs to its end whether or not anyone still waits.
                    let task = crate::main_process::spawn_awaited(async move {
                        let over = InviteOver(inner);
                        over.0.send_invite().await
                    });
                    let log = self.inner.deps.log.clone();
                    let work: BoxFuture<'static, PeerPartyInviteResult> = async move {
                        match task.await {
                            Ok(result) => result,
                            Err(err) => {
                                log.warn(format!("PeerParty invite failed: {err}"));
                                invite_failed()
                            }
                        }
                    }
                    .boxed();
                    let shared = work.shared();
                    *inviting = Some(shared.clone());
                    shared
                }
            }
        };
        shared.await
    }
}

pub fn create_peer_party_overlay(deps: PeerPartyOverlayDeps) -> PeerPartyOverlay {
    let io = deps.io.clone().unwrap_or_else(node_board_io);
    let now = deps
        .now
        .clone()
        .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis()));
    let peers_dir = deps.data_dir.join(PEERS_DIR);
    PeerPartyOverlay {
        inner: Arc::new(OverlayInner {
            deps,
            io,
            now,
            peers_dir,
            inviting: Mutex::new(None),
        }),
    }
}
