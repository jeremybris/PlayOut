use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use indexmap::IndexMap;
use parking_lot::Mutex;

use super::pcsx2_memory_cards::{
    fix_shared_memory_card, game_settings_name, separate_slots, FixSharedMemoryCardOptions,
};
use crate::logger::create_logger;

const GLOBAL: [&str; 4] = [
    "Slot1_Enable = true",
    "Slot1_Filename = Mcd001.ps2",
    "Slot2_Enable = true",
    "Slot2_Filename = Mcd002.ps2",
];

fn lines(items: &[&str]) -> Vec<String> {
    items.iter().map(|l| l.to_string()).collect()
}

fn change(key: &str, value: &str) -> Option<IndexMap<String, String>> {
    Some(IndexMap::from([(key.to_string(), value.to_string())]))
}

#[test]
fn gives_the_other_slot_the_card_the_chosen_slot_would_have_used_the_two_cards_trade_places() {
    let global = lines(&GLOBAL);
    // This PC: 007's Game Properties put its save card, Mcd002, in slot 1; slot 2 uses Mcd002 for every game.
    assert_eq!(
        separate_slots(
            Some(&global),
            Some(&lines(&["Slot1_Filename = Mcd002.ps2"]))
        ),
        change("Slot2_Filename", "Mcd001.ps2")
    );
    assert_eq!(
        separate_slots(
            Some(&global),
            Some(&lines(&["Slot2_Filename = mcd001.ps2"]))
        ),
        change("Slot1_Filename", "Mcd002.ps2")
    );
}

#[test]
fn switches_the_other_slot_off_when_there_is_no_other_card_to_give_it() {
    let global = lines(&GLOBAL);
    assert_eq!(
        separate_slots(
            Some(&global),
            Some(&lines(&[
                "Slot1_Filename = X.ps2",
                "Slot2_Filename = X.ps2"
            ]))
        ),
        change("Slot2_Enable", "false")
    );
    let same_global = lines(&["Slot1_Filename = A.ps2", "Slot2_Filename = A.ps2"]);
    assert_eq!(
        separate_slots(Some(&same_global), None),
        change("Slot2_Enable", "false")
    );
}

#[test]
fn leaves_slots_that_already_use_different_cards_or_a_switched_off_slot_alone() {
    let global = lines(&GLOBAL);
    assert_eq!(separate_slots(Some(&global), None), None);
    assert_eq!(
        separate_slots(
            Some(&global),
            Some(&lines(&["Slot1_Filename = Mcd003.ps2"]))
        ),
        None
    );
    assert_eq!(
        separate_slots(
            Some(&global),
            Some(&lines(&[
                "Slot1_Filename = Mcd002.ps2",
                "Slot2_Enable = false"
            ]))
        ),
        None
    );
    // PCSX2's defaults when PCSX2.ini names no cards.
    assert_eq!(separate_slots(None, None), None);
    assert_eq!(
        separate_slots(None, Some(&lines(&["Slot2_Filename = Mcd001.ps2"]))),
        change("Slot1_Filename", "Mcd002.ps2")
    );
}

#[test]
fn names_a_game_settings_file_as_pcsx2_does() {
    assert_eq!(
        game_settings_name("SLUS-21282", 0x22dc8eac),
        "SLUS-21282_22DC8EAC.ini"
    );
    assert_eq!(game_settings_name("", 0xab), "000000AB.ini");
}

// --- fix_shared_memory_card ----------------------------------------------------------------------------------

const ROM: &str = "C:\\Games\\ps2\\007 - From Russia with Love (USA).chd";

/// The lines logged on this thread (the test's runtime runs on it alone), with their level.
#[derive(Clone, Default)]
pub(super) struct LogLines(Arc<Mutex<Vec<(tracing::Level, String)>>>);

impl LogLines {
    pub(super) fn has(&self, level: tracing::Level, part: &str) -> bool {
        self.0
            .lock()
            .iter()
            .any(|(l, text)| *l == level && text.contains(part))
    }
}

struct MessageOf(String);

impl tracing::field::Visit for MessageOf {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl tracing::Subscriber for LogLines {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut message = MessageOf(String::new());
        event.record(&mut message);
        self.0.lock().push((*event.metadata().level(), message.0));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

fn str_bytes(s: &str) -> Vec<u8> {
    let mut out = (s.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(s.as_bytes());
    out
}

/// PCSX2's cache with one record (GameList.cpp WriteEntryToCache).
fn cache(path: &str, serial: &str, crc: u32) -> Vec<u8> {
    let mut tail = vec![0u8; 23];
    tail[10..18].copy_from_slice(&1_000u64.to_le_bytes());
    tail[18..22].copy_from_slice(&crc.to_le_bytes());
    let mut out = vec![0x47, 0x4c, 0x43, 0x45, 34, 0, 0, 0];
    out.extend(str_bytes(path));
    out.extend(str_bytes(serial));
    out.extend(str_bytes("007"));
    out.extend(str_bytes(""));
    out.extend(str_bytes(""));
    out.extend(tail);
    out
}

struct Fixture {
    _tmp: tempfile::TempDir,
    emu: PathBuf,
    logs: LogLines,
    _capture: tracing::subscriber::DefaultGuard,
}

fn fixture() -> Fixture {
    let logs = LogLines::default();
    let capture = tracing::subscriber::set_default(logs.clone());
    let tmp = tempfile::Builder::new()
        .prefix("playout-pcsx2-cards-")
        .tempdir()
        .unwrap();
    let emu = tmp.path().to_path_buf();
    for d in ["inis", "cache", "gamesettings"] {
        std::fs::create_dir(emu.join(d)).unwrap();
    }
    std::fs::write(
        emu.join("inis").join("PCSX2.ini"),
        format!(
            "[Folders]\nCache = cache\n\n[MemoryCards]\n{}\n",
            GLOBAL.join("\n")
        ),
    )
    .unwrap();
    std::fs::write(
        emu.join("cache").join("gamelist.cache"),
        cache(ROM, "SLUS-21282", 0x22dc8eac),
    )
    .unwrap();
    Fixture {
        _tmp: tmp,
        emu,
        logs,
        _capture: capture,
    }
}

fn deps(emu: &Path, rom: &str) -> FixSharedMemoryCardOptions {
    FixSharedMemoryCardOptions {
        emu_dir: emu.to_path_buf(),
        rom: PathBuf::from(rom),
        log: create_logger("pcsx2-cards-test"),
        is_running: None,
    }
}

#[tokio::test]
async fn fixes_007s_settings_on_this_pc_keeping_its_card_and_the_rest_of_the_file() {
    let fx = fixture();
    let own = fx.emu.join("gamesettings").join("SLUS-21282_22DC8EAC.ini");
    std::fs::write(
        &own,
        "[MemoryCards]\nSlot1_Filename = Mcd002.ps2\n\n\n[Patches]\nEnable = Widescreen 16:9\n",
    )
    .unwrap();
    assert!(fix_shared_memory_card(deps(&fx.emu, ROM)).await);
    let text = std::fs::read_to_string(&own).unwrap();
    assert!(text.contains("Slot1_Filename = Mcd002.ps2\nSlot2_Filename = Mcd001.ps2\n"));
    assert!(text.contains("[Patches]\nEnable = Widescreen 16:9"));
    // Fixed: nothing more to do.
    assert!(!fix_shared_memory_card(deps(&fx.emu, ROM)).await);
}

#[tokio::test]
async fn does_nothing_for_a_game_pcsx2_has_not_listed_or_without_settings_of_its_own() {
    let fx = fixture();
    assert!(!fix_shared_memory_card(deps(&fx.emu, "C:\\Games\\other.iso")).await);
    // A first launch before PCSX2 scanned the game: no serial and CRC to name its file, which is logged.
    assert!(fx
        .logs
        .has(tracing::Level::INFO, "not in the game list cache yet"));
    assert!(!fix_shared_memory_card(deps(&fx.emu, ROM)).await);
}

#[tokio::test]
async fn asks_whether_pcsx2_runs_only_before_a_write_and_writes_nothing_while_it_does() {
    let fx = fixture();
    let calls = Arc::new(AtomicUsize::new(0));
    let running = Arc::new(AtomicBool::new(true));
    let with_is_running = |rom: &str| {
        let mut d = deps(&fx.emu, rom);
        let (calls, running) = (calls.clone(), running.clone());
        d.is_running = Some(Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            let running = running.load(Ordering::SeqCst);
            Box::pin(async move { running })
        }));
        d
    };
    // Nothing to change: no process list at all.
    assert!(!fix_shared_memory_card(with_is_running(ROM)).await);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let own = fx.emu.join("gamesettings").join("SLUS-21282_22DC8EAC.ini");
    let shared = "[MemoryCards]\nSlot1_Filename = Mcd002.ps2\n";
    std::fs::write(&own, shared).unwrap();
    assert!(!fix_shared_memory_card(with_is_running(ROM)).await);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::read_to_string(&own).unwrap(), shared);

    running.store(false, Ordering::SeqCst);
    assert!(fix_shared_memory_card(with_is_running(ROM)).await);
    assert!(std::fs::read_to_string(&own)
        .unwrap()
        .contains("Slot2_Filename = Mcd001.ps2"));
}
