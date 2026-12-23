//! One definition of "this game is being downloaded" for the Library: the cover's progress bar (components/game_card.rs)
//! and the playable-first order's Downloads part at the top (lib/library_view.rs playable_first_order,
//! lib/library_sections.rs) read it from the three stores that already exist (store installs, the install queue, host
//! ROM downloads). No calls of its own, so it behaves the same on Windows, Linux (store installs only) and Android
//! (every store empty: nothing moves). The port of state/downloads.ts.

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use playout_shared::types::{
    InstallProgress, InstallQueueEntry, InstallQueueEntryKind, InstallQueueEntryState,
    InstallState, RomDownloadProgress, RomDownloadProgressState,
};

use super::install_queue::{use_install_queue_store, use_queue_entry, INSTALL_QUEUE_STORE};
use super::installs::{install_percent, use_install_progress, use_installs_store, INSTALLS_STORE};
use super::streaming::{
    recomp_source_remote_id, use_rom_download, use_streaming_store, STREAMING_STORE,
};
use crate::lib::library_view::DownloadRanks;
use crate::react::use_memo_with;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CardDownloadState {
    Starting,
    Downloading,
    Installing,
    Paused,
    Done,
}

/// `CardDownload.kind`: a store install, or a ROM from another PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CardDownloadKind {
    Store,
    HostRom,
}

impl From<InstallQueueEntryKind> for CardDownloadKind {
    fn from(kind: InstallQueueEntryKind) -> Self {
        match kind {
            InstallQueueEntryKind::Store => CardDownloadKind::Store,
            InstallQueueEntryKind::HostRom => CardDownloadKind::HostRom,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CardDownload {
    /// The id the progress is keyed by (a store game id, or a host game's `remote:` id).
    pub game_id: String,
    pub kind: CardDownloadKind,
    pub state: CardDownloadState,
    /// 0-100; None = indeterminate.
    pub percent: Option<f64>,
    pub bytes_done: Option<i64>,
    pub bytes_total: Option<i64>,
    /// A store install's own text (InstallProgress.message).
    pub message: Option<String>,
    pub stalled: Option<bool>,
}

fn clamp_percent(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 100.0)
    } else {
        0.0
    }
}

/// A game's download for its cover bar, or `None` (no bar). In order: a game installed here has none; a host ROM that
/// downloads (or paused part-way, or done while the queue still holds it); a tracked store install that has not failed
/// (starting / queued / unknown read as starting, done stays until the library shows it installed); else the active
/// queue entry with no live progress yet (starting, or paused). A waiting queue entry that never started has no bar:
/// its card keeps the queue marker.
pub fn card_download_of(
    game_id: &str,
    installed_here: bool,
    install: Option<&InstallProgress>,
    rom: Option<&RomDownloadProgress>,
    entry: Option<&InstallQueueEntry>,
) -> Option<CardDownload> {
    if installed_here {
        return None;
    }
    let entry_active = entry.is_some_and(|e| e.state == InstallQueueEntryState::Active);
    let entry_paused = entry.is_some_and(|e| e.paused.unwrap_or(false));
    if let Some(rom) = rom {
        let percent = (rom.bytes_total > 0).then(|| clamp_percent(rom.percent));
        let download = |state: CardDownloadState, percent: Option<f64>| {
            Some(CardDownload {
                game_id: game_id.to_string(),
                kind: CardDownloadKind::HostRom,
                state,
                percent,
                bytes_done: Some(rom.bytes_done),
                bytes_total: Some(rom.bytes_total),
                message: None,
                stalled: None,
            })
        };
        match rom.state {
            RomDownloadProgressState::Downloading => {
                return download(CardDownloadState::Downloading, percent);
            }
            RomDownloadProgressState::Paused if rom.bytes_done > 0 => {
                // Resumed: its turn came again and it waits for the host's first bytes (queue_starting).
                let resumed = entry_active && !entry_paused;
                let state = if resumed {
                    CardDownloadState::Starting
                } else {
                    CardDownloadState::Paused
                };
                return download(state, percent);
            }
            RomDownloadProgressState::Done if entry.is_some() => {
                return download(CardDownloadState::Done, Some(100.0));
            }
            _ => {}
        }
    }
    if let Some(install) = install.filter(|install| install.state != InstallState::Failed) {
        let state = match install.state {
            InstallState::Done => CardDownloadState::Done,
            InstallState::Downloading => CardDownloadState::Downloading,
            InstallState::Installing => CardDownloadState::Installing,
            _ => CardDownloadState::Starting,
        };
        let percent = install_percent(Some(install));
        return Some(CardDownload {
            game_id: game_id.to_string(),
            kind: CardDownloadKind::Store,
            state,
            percent: if state == CardDownloadState::Done {
                percent.or(Some(100.0))
            } else {
                percent
            },
            bytes_done: install.bytes_done,
            bytes_total: install.bytes_total,
            message: install.message.clone().filter(|text| !text.is_empty()),
            stalled: install.stalled.filter(|stalled| *stalled),
        });
    }
    let entry = entry.filter(|_| entry_active)?;
    Some(CardDownload {
        game_id: game_id.to_string(),
        kind: entry.kind.into(),
        state: if entry_paused {
            CardDownloadState::Paused
        } else {
            CardDownloadState::Starting
        },
        percent: None,
        bytes_done: None,
        bytes_total: None,
        message: None,
        stalled: None,
    })
}

/// Sort the way JavaScript's `sort()` does: by UTF-16 code unit.
fn sort_strings(strings: &mut [String]) {
    strings.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
}

/// The ids of the Library's Downloads part, in the order it shows them: first every game card_download_of gives a bar
/// (the active download, a paused one part-way, a tracked store install) in queue order, those the queue does not list
/// after them by id; then the waiting queue entries in queue order (they keep their "Queued · Nth" marker, no bar).
/// `installed_here`: ids to leave out (a game installed on this PC; default none). Empty stores give [] (Android).
pub fn downloading_ids(
    installs: &IndexMap<String, InstallProgress>,
    entries: &[InstallQueueEntry],
    roms: &IndexMap<String, RomDownloadProgress>,
    installed_here: Option<&dyn Fn(&str) -> bool>,
) -> Vec<String> {
    let installed = |id: &str| installed_here.is_some_and(|installed| installed(id));
    let mut entry_of: HashMap<&str, &InstallQueueEntry> = HashMap::new();
    for entry in entries {
        entry_of.entry(&entry.game_id).or_insert(entry);
    }
    let live = |id: &str| {
        !installed(id)
            && card_download_of(
                id,
                false,
                installs.get(id),
                roms.get(id),
                entry_of.get(id).copied(),
            )
            .is_some()
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut ids: Vec<String> = Vec::new();
    for entry in entries {
        if seen.contains(&entry.game_id) || !live(&entry.game_id) {
            continue;
        }
        seen.insert(entry.game_id.clone());
        ids.push(entry.game_id.clone());
    }
    let mut others: Vec<String> = Vec::new();
    for id in installs.keys().chain(roms.keys()) {
        if !seen.contains(id) && live(id) {
            seen.insert(id.clone());
            others.push(id.clone());
        }
    }
    sort_strings(&mut others);
    ids.append(&mut others);
    for entry in entries {
        if seen.contains(&entry.game_id)
            || entry.state != InstallQueueEntryState::Waiting
            || installed(&entry.game_id)
        {
            continue;
        }
        seen.insert(entry.game_id.clone());
        ids.push(entry.game_id.clone());
    }
    ids
}

/// Each id's place in a downloading_ids list (0 = first), for the sort.
pub fn download_ranks(ids: &[String]) -> DownloadRanks {
    let mut ranks = DownloadRanks::new();
    for (index, id) in ids.iter().enumerate() {
        ranks.entry(id.clone()).or_insert(index);
    }
    ranks
}

/// Separates the ids of a use_downloading_key string (no game id holds a line break).
pub const DOWNLOADING_KEY_SEPARATOR: &str = "\n";

/// The ids of a use_downloading_key string, in order ([] for "").
pub fn downloading_key_ids(key: &str) -> Vec<String> {
    if key.is_empty() {
        return Vec::new();
    }
    key.split(DOWNLOADING_KEY_SEPARATOR)
        .map(str::to_string)
        .collect()
}

/// downloading_ids over the stores as they are now (App's start screens read it once).
pub fn current_downloading_ids() -> Vec<String> {
    downloading_ids(
        &INSTALLS_STORE.get_state().installs,
        &INSTALL_QUEUE_STORE.get_state().entries,
        &STREAMING_STORE.get_state().downloads,
        None,
    )
}

/// Hook: downloading_ids as one string (ids joined by DOWNLOADING_KEY_SEPARATOR). Each store is read through a
/// selector that only names which games download and in what state, never their percent, so a progress tick leaves the
/// string (compared by value) as it was: the Library re-sorts only when a download starts, ends, pauses, fails, or the
/// queue's order changes.
pub fn use_downloading_key() -> String {
    let installs_key = use_installs_store(|s| {
        let mut ids: Vec<String> = s
            .installs
            .iter()
            .filter(|(_, progress)| progress.state != InstallState::Failed)
            .map(|(id, _)| id.clone())
            .collect();
        sort_strings(&mut ids);
        ids.join(DOWNLOADING_KEY_SEPARATOR)
    });
    let roms_key = use_streaming_store(|s| {
        let mut roms: Vec<String> = s
            .downloads
            .iter()
            .filter(|(_, p)| match p.state {
                RomDownloadProgressState::Downloading | RomDownloadProgressState::Done => true,
                RomDownloadProgressState::Paused => p.bytes_done > 0,
                RomDownloadProgressState::Failed | RomDownloadProgressState::Cancelled => false,
            })
            .map(|(id, p)| format!("{id} {}", p.state))
            .collect();
        sort_strings(&mut roms);
        roms.join(DOWNLOADING_KEY_SEPARATOR)
    });
    let queue_key = use_install_queue_store(|s| {
        s.entries
            .iter()
            .map(|e| {
                let paused = if e.paused.unwrap_or(false) { "p" } else { "" };
                format!("{} {} {paused}", e.game_id, e.state)
            })
            .collect::<Vec<_>>()
            .join(DOWNLOADING_KEY_SEPARATOR)
    });
    // The three keys say when the stores' membership changed; the list is read from the stores themselves.
    use_memo_with((installs_key, roms_key, queue_key), |_| {
        current_downloading_ids().join(DOWNLOADING_KEY_SEPARATOR)
    })
}

fn use_slot_download(game_id: Option<&str>, installed_here: bool) -> Option<CardDownload> {
    let install = use_install_progress(game_id);
    let rom = use_rom_download(game_id);
    let entry = use_queue_entry(game_id);
    let game_id = game_id.filter(|id| !id.is_empty()).map(str::to_string);
    use_memo_with(
        (game_id, installed_here, install, rom, entry),
        |(game_id, installed_here, install, rom, entry)| {
            card_download_of(
                game_id.as_deref()?,
                *installed_here,
                install.as_ref(),
                rom.as_ref(),
                entry.as_ref(),
            )
        },
    )
}

/// Hook: a card's download (its cover bar), or `None`. Looked up by the card's own id, then `copy_id` (another copy of
/// the game the card stands for, which is the one downloading), then `source_id` (the host copy a recompilation-only
/// card downloads its original from). Each store is read by those ids only, so the card re-renders when its own
/// entries change, not on every other game's progress.
pub fn use_card_download(
    game_id: &str,
    installed_here: bool,
    copy_id: Option<&str>,
    source_id: Option<&str>,
) -> Option<CardDownload> {
    let own = use_slot_download(Some(game_id), installed_here);
    let copy = use_slot_download(copy_id.filter(|id| *id != game_id), false);
    let source = use_slot_download(source_id, false);
    own.or(copy).or(source)
}

/// Hook: for a recompilation-only card (`game_id`; `None` for any other card), the `remote:` id of the host copy it
/// downloads its original from, when one has a ROM download or a queue place (the pick the game page makes); else
/// `None`. Such a card is already playable (its recompilation), so it shows the bar without moving to the Downloads
/// part.
pub fn use_busy_recomp_source_id(game_id: Option<&str>) -> Option<String> {
    let game_id = game_id.filter(|id| !id.is_empty()).map(str::to_string);
    let ids: Vec<String> = use_streaming_store(move |s| {
        let sources = game_id
            .as_ref()
            .and_then(|id| s.remote.as_ref()?.recomp_sources.as_ref()?.get(id.as_str()));
        sources.map_or_else(Vec::new, |sources| {
            sources.iter().map(recomp_source_remote_id).collect()
        })
    });
    let downloading = use_streaming_store({
        let ids = ids.clone();
        move |s| ids.iter().position(|id| s.downloads.contains_key(id))
    });
    let queued = use_install_queue_store({
        let ids = ids.clone();
        move |s| {
            ids.iter()
                .position(|id| s.entries.iter().any(|e| e.game_id == *id))
        }
    });
    // The first of the two in the sources' order.
    let first = match (downloading, queued) {
        (Some(downloading), Some(queued)) => Some(downloading.min(queued)),
        (downloading, queued) => downloading.or(queued),
    };
    first.and_then(|index| ids.get(index).cloned())
}
