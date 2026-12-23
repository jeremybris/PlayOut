//! The port of downloads.test.ts.

use indexmap::IndexMap;
use playout_shared::types::{
    InstallProgress, InstallQueueEntry, InstallQueueEntryKind, InstallQueueEntrySource,
    InstallQueueEntryState, InstallState, RomDownloadProgress, RomDownloadProgressState,
    StoreSourceId,
};

use super::downloads::{
    card_download_of, download_ranks, downloading_ids, downloading_key_ids, CardDownload,
    CardDownloadKind, CardDownloadState,
};

const TIME: &str = "2026-12-01T00:00:00.000Z";

fn install(game_id: &str, state: InstallState) -> InstallProgress {
    InstallProgress {
        game_id: game_id.to_string(),
        source: StoreSourceId::Steam,
        state,
        percent: Some(40.0),
        bytes_done: None,
        bytes_total: None,
        message: None,
        stalled: None,
        started_at: TIME.to_string(),
        updated_at: TIME.to_string(),
    }
}

fn rom(game_id: &str, state: RomDownloadProgressState) -> RomDownloadProgress {
    RomDownloadProgress {
        game_id: game_id.to_string(),
        host_id: "host".to_string(),
        state,
        bytes_done: 50,
        bytes_total: 100,
        percent: 50.0,
        message: None,
        host_offline: None,
        installed_game_id: None,
    }
}

fn entry(game_id: &str, state: InstallQueueEntryState) -> InstallQueueEntry {
    InstallQueueEntry {
        game_id: game_id.to_string(),
        title: game_id.to_string(),
        kind: InstallQueueEntryKind::Store,
        source: InstallQueueEntrySource::Steam,
        from: "Steam".to_string(),
        state,
        added_at: TIME.to_string(),
        waiting_for: None,
        paused: None,
    }
}

fn paused(entry: InstallQueueEntry) -> InstallQueueEntry {
    InstallQueueEntry {
        paused: Some(true),
        ..entry
    }
}

fn by_id<T>(items: Vec<(&str, T)>) -> IndexMap<String, T> {
    items
        .into_iter()
        .map(|(id, item)| (id.to_string(), item))
        .collect()
}

fn state_of(download: Option<CardDownload>) -> Option<CardDownloadState> {
    download.map(|download| download.state)
}

// describe('cardDownloadOf')

#[test]
fn reads_a_store_install_starting_states_as_starting_failed_as_none() {
    let of = |install: &InstallProgress| card_download_of("g", false, Some(install), None, None);
    let download = of(&install("g", InstallState::Downloading)).expect("a bar");
    assert_eq!(download.kind, CardDownloadKind::Store);
    assert_eq!(download.state, CardDownloadState::Downloading);
    assert_eq!(download.percent, Some(40.0));
    assert_eq!(
        state_of(of(&install("g", InstallState::Queued))),
        Some(CardDownloadState::Starting)
    );
    let unknown = of(&InstallProgress {
        percent: None,
        ..install("g", InstallState::Downloading)
    });
    assert_eq!(unknown.expect("a bar").percent, None);
    assert_eq!(of(&install("g", InstallState::Failed)), None);
    assert_eq!(
        state_of(of(&InstallProgress {
            percent: Some(100.0),
            ..install("g", InstallState::Done)
        })),
        Some(CardDownloadState::Done)
    );
}

#[test]
fn has_none_for_a_game_installed_here() {
    assert_eq!(
        card_download_of(
            "g",
            true,
            Some(&install("g", InstallState::Downloading)),
            None,
            Some(&entry("g", InstallQueueEntryState::Active)),
        ),
        None
    );
}

#[test]
fn reads_a_host_rom_download_paused_part_way_and_done_only_while_queued() {
    let of = |rom: &RomDownloadProgress, entry: Option<&InstallQueueEntry>| {
        card_download_of("r", false, None, Some(rom), entry)
    };
    let download = of(&rom("r", RomDownloadProgressState::Downloading), None).expect("a bar");
    assert_eq!(download.kind, CardDownloadKind::HostRom);
    assert_eq!(download.state, CardDownloadState::Downloading);
    assert_eq!(download.percent, Some(50.0));
    let unknown = RomDownloadProgress {
        bytes_total: 0,
        ..rom("r", RomDownloadProgressState::Downloading)
    };
    assert_eq!(of(&unknown, None).expect("a bar").percent, None);
    let stopped = rom("r", RomDownloadProgressState::Paused);
    let download = of(
        &stopped,
        Some(&paused(entry("r", InstallQueueEntryState::Waiting))),
    )
    .expect("a bar");
    assert_eq!(download.state, CardDownloadState::Paused);
    assert_eq!(download.percent, Some(50.0));
    // Resumed: its turn came again before the host's first bytes.
    assert_eq!(
        state_of(of(
            &stopped,
            Some(&entry("r", InstallQueueEntryState::Active))
        )),
        Some(CardDownloadState::Starting)
    );
    let nothing_yet = RomDownloadProgress {
        bytes_done: 0,
        ..stopped
    };
    assert_eq!(of(&nothing_yet, None), None);
    let done = rom("r", RomDownloadProgressState::Done);
    assert_eq!(
        state_of(of(&done, Some(&entry("r", InstallQueueEntryState::Active)))),
        Some(CardDownloadState::Done)
    );
    assert_eq!(of(&done, None), None);
    assert_eq!(
        of(&rom("r", RomDownloadProgressState::Cancelled), None),
        None
    );
}

#[test]
fn shows_the_active_queue_entry_with_no_progress_as_starting_or_paused_never_a_waiting_one() {
    let of = |entry: &InstallQueueEntry| card_download_of("g", false, None, None, Some(entry));
    let active = entry("g", InstallQueueEntryState::Active);
    let download = of(&active).expect("a bar");
    assert_eq!(download.state, CardDownloadState::Starting);
    assert_eq!(download.percent, None);
    assert_eq!(
        state_of(of(&paused(active.clone()))),
        Some(CardDownloadState::Paused)
    );
    assert_eq!(of(&entry("g", InstallQueueEntryState::Waiting)), None);
    // A failed attempt the queue started again reads as starting.
    assert_eq!(
        state_of(card_download_of(
            "g",
            false,
            Some(&install("g", InstallState::Failed)),
            None,
            Some(&active),
        )),
        Some(CardDownloadState::Starting)
    );
}

// describe('downloadingIds')

#[test]
fn is_empty_with_empty_stores_android() {
    assert!(downloading_ids(&IndexMap::new(), &[], &IndexMap::new(), None).is_empty());
    assert!(downloading_key_ids("").is_empty());
}

#[test]
fn lists_the_downloads_first_then_the_waiting_queue_in_its_order() {
    let installs = by_id(vec![
        ("active", install("active", InstallState::Downloading)),
        ("tracked", install("tracked", InstallState::Installing)),
        ("failed", install("failed", InstallState::Failed)),
    ]);
    let entries = [
        entry("active", InstallQueueEntryState::Active),
        entry("w2", InstallQueueEntryState::Waiting),
        InstallQueueEntry {
            kind: InstallQueueEntryKind::HostRom,
            ..paused(entry("paused-rom", InstallQueueEntryState::Waiting))
        },
        entry("w1", InstallQueueEntryState::Waiting),
    ];
    let roms = by_id(vec![
        (
            "paused-rom",
            rom("paused-rom", RomDownloadProgressState::Paused),
        ),
        ("gone", rom("gone", RomDownloadProgressState::Cancelled)),
    ]);
    let ids = downloading_ids(&installs, &entries, &roms, None);
    assert_eq!(ids, ["active", "paused-rom", "tracked", "w2", "w1"]);
    assert_eq!(download_ranks(&ids).get("w1"), Some(&4));
    // A game installed here is left out.
    assert_eq!(
        downloading_ids(&installs, &entries, &roms, Some(&|id: &str| id == "w2")),
        ["active", "paused-rom", "tracked", "w1"]
    );
}

#[test]
fn keeps_a_done_store_install_until_the_library_shows_it_installed() {
    let installs = by_id(vec![(
        "done",
        InstallProgress {
            percent: Some(100.0),
            ..install("done", InstallState::Done)
        },
    )]);
    assert_eq!(
        downloading_ids(&installs, &[], &IndexMap::new(), None),
        ["done"]
    );
}
