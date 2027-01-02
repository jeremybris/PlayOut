//! Pure helpers for the games of paired hosts (Streaming, ARCHITECTURE.md §4.13) in the Library, Search and
//! the game page. The host-only games come already deduplicated from the core (RemoteLibrary): a game this PC has too
//! is never among them, so they only need appending to the local pools, never grouping with local copies. The port of
//! lib/streaming.ts.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use indexmap::IndexMap;
use playout_shared::recomp_play::{recomp_to_play, stale_stand_ins};
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, InstallQueueEntry, InstallState, RemoteGameInfo, RemoteLibrary, RomDownloadProgress,
    RomDownloadProgressState, SourceId, StreamSession, StreamSessionState, StreamingToolStatus,
    StreamingToolStatusState,
};
use regex::Regex;

use crate::i18n::{t, tv};
use crate::lib::copies::{
    collapse_copies, copy_key, release_year, CollapsedGames, CopyGroup, CopyOptions,
};
use crate::lib::format::format_bytes;
use crate::lib::format::intl::{date_parse, js_round};
use crate::lib::install_size::InstallSizeText;

/// The host-only games to show: none while Settings > Streaming hides them, and never a hidden one.
pub fn remote_games_shown(remote: Option<&RemoteLibrary>, show_host_games: bool) -> Vec<Game> {
    let Some(remote) = remote.filter(|_| show_host_games) else {
        return Vec::new();
    };
    remote
        .games
        .iter()
        .filter(|g| g.remote.is_some() && !g.hidden)
        .cloned()
        .collect()
}

/// This PC's games that are not installed here but a paired host can stream. The core folds a host
/// game into this PC's copy (no host card of its own), so with showUninstalled off these must still be shown, or a
/// game ready on the host would vanish. Hidden games stay hidden. Pass the result with the host-only games to
/// with_remote_games: an id visible_games already kept is not added twice.
pub fn local_on_host(
    games: &[Game],
    remote: Option<&RemoteLibrary>,
    show_host_games: bool,
) -> Vec<Game> {
    let Some(remote) = remote.filter(|_| show_host_games) else {
        return Vec::new();
    };
    // Never an old record its recompilation stands in for beside another copy on this PC (stale_stand_ins):
    // visible_games left it out so the game shows once, and a host having the game too must not bring it back as a
    // second card.
    let stale = stale_stand_ins(games);
    let streamable = |id: &str| {
        remote
            .also_on_host
            .get(id)
            .is_some_and(|hosts| hosts.iter().any(|i| i.streamable))
    };
    games
        .iter()
        .filter(|g| !g.installed && !g.hidden && !stale.contains(&g.id) && streamable(&g.id))
        .cloned()
        .collect()
}

/// What with_remote_games appends to visible_games: local_on_host, then the host-only games.
pub fn host_games_shown(
    games: &[Game],
    remote: Option<&RemoteLibrary>,
    show_host_games: bool,
) -> Vec<Game> {
    let mut shown = local_on_host(games, remote, show_host_games);
    shown.extend(remote_games_shown(remote, show_host_games));
    shown
}

/// The local pool (already filtered by visible_games) followed by the host-only games. Host games are not installed
/// here, but they are shown even when showUninstalled is off: hiding them is Streaming's own switch. An id this PC
/// already has wins (a stale remote list right after a ROM download lands).
///
/// PORT-NOTE: the TypeScript answered the very array it was given when there were no host games, so a memo of it saw
/// no change; memos compare the lists' contents here, and an equal list does the same.
pub fn with_remote_games(local: &[Game], remote: &[Game]) -> Vec<Game> {
    let ids: HashSet<&str> = local.iter().map(|g| g.id.as_str()).collect();
    let added = remote.iter().filter(|g| !ids.contains(g.id.as_str()));
    local.iter().chain(added).cloned().collect()
}

/// collapse_copies for a pool that may hold host-only games: the local games group as usual, each host game stays
/// its own card (the core already folded the ones this PC has), after the local groups. Except a host's copy of a game
/// this PC plays from its recompilation (SSX 2012: the host's Xbox 360 disc): it joins that card as one more copy, so
/// the game shows once, as the recompilation's copy. A ROM only when it is of the recompilation's own console (the
/// host's PS3 disc of SSX is another version: its own card). Same title and a release year within one of each other (both known: SSX 2000 is another game). The card then counts the
/// host copy's play: its last played is the later of the two.
pub fn collapse_with_remote<G: Borrow<Game>>(games: &[G], options: CopyOptions) -> Vec<CopyGroup> {
    let (remote, local): (Vec<&Game>, Vec<&Game>) = games
        .iter()
        .map(|game| game.borrow())
        .partition(|game| game.remote.is_some());
    let mut groups = collapse_copies(&local, options);
    // Indexes into `groups`, by copy key.
    let mut recomp_cards: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, group) in groups.iter().enumerate() {
        if recomp_to_play(&group.game).is_none() {
            continue;
        }
        if let Some(key) = copy_key(&group.game, options) {
            recomp_cards.entry(key).or_default().push(i);
        }
    }
    for game in remote {
        let home = copy_key(game, options)
            .zip(release_year(game))
            .and_then(|(key, year)| {
                recomp_cards.get(&key)?.iter().copied().find(|i| {
                    let card = &groups[*i].game;
                    let own_console =
                        card.source == SourceId::Rom && card.platform_id == game.platform_id;
                    (game.source != SourceId::Rom || own_console)
                        && release_year(&groups[*i].game)
                            .is_some_and(|known| (known - year).abs() <= 1)
                })
            });
        if let Some(home) = home {
            let home = &mut groups[home];
            home.copies.push(game.clone());
            // The card's last played is the latest of every copy (as merge_copies), the host's among them.
            if played_at(game) > played_at(&home.game) {
                home.game.last_played.clone_from(&game.last_played);
            }
        } else {
            groups.push(CopyGroup {
                game: game.clone(),
                copies: vec![game.clone()],
            });
        }
    }
    groups
}

/// When a game was last played (ms), 0 for never or no date.
fn played_at(game: &Game) -> i64 {
    game.last_played
        .as_deref()
        .and_then(date_parse)
        .map_or(0, |at| at.timestamp_millis())
}

/// collapsed_games (lib/copies.rs) over a pool that may hold host-only games.
pub fn collapsed_with_remote<G: Borrow<Game>>(games: &[G], options: CopyOptions) -> CollapsedGames {
    let mut copies = HashMap::new();
    let mut shown = Vec::new();
    for group in collapse_with_remote(games, options) {
        if group.copies.len() > 1 {
            copies.insert(group.game.id.clone(), group.copies.len());
        }
        shown.push(group.game);
    }
    CollapsedGames {
        games: shown,
        copies,
    }
}

/// A game by id among this PC's games, else among the host-only ones (the game page opens either).
pub fn find_game(
    game_id: &str,
    by_id: &IndexMap<String, Game>,
    remote: Option<&RemoteLibrary>,
) -> Option<Game> {
    by_id
        .get(game_id)
        .or_else(|| remote?.games.iter().find(|g| g.id == game_id))
        .cloned()
}

/// True for a game only a paired host has (id `remote:<hostId>:<hostGameId>`).
pub fn is_remote_game(game: &Game) -> bool {
    game.remote.is_some()
}

static REMOTE_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^remote:([^:]+):(.+)$").expect("static regex"));

/// This PC's game that a host-only game (`remote:<hostId>:<hostGameId>`) became: the local game the host also has that
/// very game for (RemoteLibrary.also_on_host), and that is in the library (`in_library`, when given). A game downloaded
/// from a host stops being a host-only game, so a page opened on its `remote:` id turns into this one. `None` for any
/// other id, or none.
pub fn local_copy_of_host_game(
    remote_id: &str,
    also_on_host: Option<&IndexMap<String, Vec<RemoteGameInfo>>>,
    in_library: Option<&dyn Fn(&str) -> bool>,
) -> Option<String> {
    let found = REMOTE_ID.captures(remote_id)?;
    let (host_id, host_game_id) = (&found[1], &found[2]);
    also_on_host?
        .iter()
        .find(|(local_id, infos)| {
            in_library.is_none_or(|in_library| in_library(local_id))
                && infos
                    .iter()
                    .any(|i| i.host_id == host_id && i.host_game_id == host_game_id)
        })
        .map(|(local_id, _)| local_id.clone())
}

/// What the Play slot does for a host-only game ('stream' or 'download').
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RemotePrimaryAction {
    Stream,
    Download,
}

/// What the Play slot does for a host-only game: a ROM the host lets this PC copy is downloaded (Stream moves to the
/// menu); everything else streams. `None` for this PC's own games and for a host game it can do neither with.
pub fn remote_primary_action(game: &Game) -> Option<RemotePrimaryAction> {
    let info = game.remote.as_ref()?;
    if game.source == SourceId::Rom && info.downloadable {
        return Some(RemotePrimaryAction::Download);
    }
    info.streamable.then_some(RemotePrimaryAction::Stream)
}

/// The hosts a game can be streamed from: every host that has it. A host-only game found on several hosts is one card
/// (from the first host) with all of them under its id in also_on_host; one host's game has just its own.
pub fn stream_hosts(
    game: &Game,
    also_on_host: Option<&IndexMap<String, Vec<RemoteGameInfo>>>,
) -> Vec<RemoteGameInfo> {
    let hosts = match also_on_host.and_then(|also| also.get(&game.id)) {
        Some(also) if !also.is_empty() => also.as_slice(),
        _ => game
            .remote
            .as_ref()
            .map_or(&[] as &[RemoteGameInfo], std::slice::from_ref),
    };
    hosts
        .iter()
        .filter(|info| info.streamable)
        .cloned()
        .collect()
}

/// Connecting to the host (the Play slot says "Connecting…" and cannot be pressed again).
pub fn stream_busy(session: Option<&StreamSession>) -> bool {
    session.is_some_and(|session| {
        matches!(
            session.state,
            StreamSessionState::Preparing
                | StreamSessionState::Pairing
                | StreamSessionState::Connecting
        )
    })
}

/// The game is on screen through Moonlight right now.
pub fn stream_active(session: Option<&StreamSession>) -> bool {
    session.is_some_and(|session| session.state == StreamSessionState::Streaming)
}

/// The busy label of the Play slot while a stream starts. `moonlight`: this PC's Moonlight, downloaded during the
/// first stream's 'preparing' step (the slot then says so, with its progress).
pub fn stream_busy_label(
    session: &StreamSession,
    moonlight: Option<&StreamingToolStatus>,
) -> String {
    let downloading =
        moonlight.filter(|moonlight| moonlight.state == StreamingToolStatusState::Downloading);
    match (session.state, downloading) {
        (StreamSessionState::Preparing, Some(moonlight)) => match moonlight.percent {
            Some(percent) => tv(
                "lib.streaming.moonlightPercent",
                translate_vars! { "percent" => js_round(percent) },
            ),
            None => t("lib.streaming.moonlight"),
        },
        (StreamSessionState::Pairing, _) => t("lib.streaming.pairing"),
        (StreamSessionState::Preparing, None) => tv(
            "lib.streaming.starting",
            translate_vars! { "host" => &session.host_name },
        ),
        _ => t("lib.streaming.connecting"),
    }
}

/// A source of a recompilation-only game (state/streaming.rs, use_recomp_sources): a host's ROM by its `remote:` id.
pub trait HasRemoteId {
    fn remote_id(&self) -> &str;
}

/// Of a recompilation-only game's sources (use_recomp_sources), the one with a ROM download or a queue place already,
/// in the sources' order; `None` when none is busy.
pub fn busy_recomp_source<'a, T: HasRemoteId, D>(
    sources: &'a [T],
    downloads: &IndexMap<String, D>,
    entries: &[InstallQueueEntry],
) -> Option<&'a T> {
    sources.iter().find(|src| {
        let id = src.remote_id();
        downloads.contains_key(id) || entries.iter().any(|e| e.game_id == id)
    })
}

/// A ROM download in progress (not yet done, failed or cancelled).
pub fn download_running(progress: Option<&RomDownloadProgress>) -> bool {
    progress.is_some_and(|progress| progress.state == RomDownloadProgressState::Downloading)
}

/// The message of a ROM download whose host went offline mid-download ("Waiting for <host> to come back online", the
/// core's host_offline_message, flagged `host_offline`): the core sends it once as a 'failed' event, but the game keeps
/// its place in the install queue and restarts when the host answers again. `None` for any other progress (a real
/// failure among them). Goes by the flag, never by the words, which are translated.
pub fn host_offline_wait(progress: Option<&RomDownloadProgress>) -> Option<String> {
    let progress = progress?;
    if progress.state != RomDownloadProgressState::Failed || progress.host_offline != Some(true) {
        return None;
    }
    progress.message.clone().filter(|text| !text.is_empty())
}

/// The parts of an InstallProgress the Play slot's progress block reads.
#[derive(Debug, Clone, PartialEq)]
pub struct ProgressView {
    pub state: InstallState,
    pub percent: Option<f64>,
    pub bytes_done: Option<i64>,
    pub bytes_total: Option<i64>,
    pub message: Option<String>,
    pub stalled: Option<bool>,
}

/// A ROM download shaped like a tracked install, for the same progress block (percent and "X of Y"). A paused one
/// (pause_install) reads as 'queued' with "Paused": it waits its turn again once resumed.
pub fn rom_download_progress_view(progress: &RomDownloadProgress) -> ProgressView {
    let known = progress.bytes_total > 0;
    let message = progress.message.clone().unwrap_or_else(|| {
        if progress.state == RomDownloadProgressState::Paused {
            t("lib.streaming.paused")
        } else {
            t("lib.streaming.downloading")
        }
    });
    ProgressView {
        state: match progress.state {
            RomDownloadProgressState::Downloading => InstallState::Downloading,
            RomDownloadProgressState::Paused => InstallState::Queued,
            RomDownloadProgressState::Done => InstallState::Done,
            RomDownloadProgressState::Failed | RomDownloadProgressState::Cancelled => {
                InstallState::Failed
            }
        },
        percent: known.then_some(progress.percent),
        bytes_done: known.then_some(progress.bytes_done),
        bytes_total: known.then_some(progress.bytes_total),
        message: Some(message),
        stalled: None,
    }
}

/// "On Living Room PC" (the game page's chip for a host-only game).
pub fn host_chip_label(info: &RemoteGameInfo) -> String {
    tv(
        "lib.streaming.onHost",
        translate_vars! { "host" => &info.host_name },
    )
}

/// The size stat beside the Play slot for a host game: a downloadable ROM's whole file set ("Download size"); `None`
/// otherwise (install_size_text's store estimate then applies, as for any game that is not installed).
pub fn remote_size_text(game: &Game) -> Option<InstallSizeText> {
    let info = game.remote.as_ref().filter(|info| info.downloadable)?;
    let size = info.size_bytes.filter(|size| *size != 0)?;
    Some(InstallSizeText {
        label: t("lib.streaming.downloadSize"),
        value: format_bytes(size),
        estimate: false,
    })
}
