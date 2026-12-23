//! PCSX2's memory cards for a game PlayOut is about to start (docs/emulator-setup.md, "PCSX2's memory cards").
//!
//! PCSX2 locks a memory card file while it uses it, so the two slots can never use the same card: the second one fails
//! with "Memory Card Read Failed ... Another instance of PCSX2 may be using this memory card". That happens when a
//! game's own settings (Big Picture's Game Properties) give one slot the card the other slot already uses. Before the
//! launch, such a game gets the other slot back on the card that slot would otherwise not use (the two cards trade
//! places for that game), or that slot switched off when there is no other card. Only the game's own settings file
//! changes; the chosen card, and the saves on it, stay where the user put them.

use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use indexmap::IndexMap;
use regex::Regex;

use super::ini::{read_ini_section, set_ini_values};
use super::pcsx2_game_list::{cached_record, pcsx2_cache_file};
use crate::logger::Logger;

/// PCSX2's defaults for the two slots (Pcsx2Config::McdOptions).
const DEFAULT_CARD: [&str; 2] = ["Mcd001.ps2", "Mcd002.ps2"];

struct Slot {
    enabled: bool,
    file: String,
}

/// What a game's own file says about a slot (each part only when the file names it).
struct OwnSlot {
    enabled: Option<bool>,
    file: Option<String>,
}

static KEY_VALUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*([^=;#]+?)\s*=\s*(.*?)\s*$").expect("valid regex"));
static TRUE_VALUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(true|1)$").expect("valid regex"));

/// One key of a section (the last one wins, as PCSX2 reads a plain value).
fn value(lines: Option<&[String]>, key: &str) -> Option<String> {
    let mut found: Option<String> = None;
    for line in lines.unwrap_or(&[]) {
        if let Some(m) = KEY_VALUE.captures(line) {
            if m[1].to_lowercase() == key.to_lowercase() {
                found = Some(m[2].to_string());
            }
        }
    }
    found
}

fn enabled(v: Option<String>) -> Option<bool> {
    v.map(|v| TRUE_VALUE.is_match(&v))
}

/// The file of a game's own settings (VMManager::GetGameSettingsPath: "SERIAL_CRC.ini", the CRC in 8 hex digits).
pub fn game_settings_name(serial: &str, crc: u32) -> String {
    let hex = format!("{crc:08X}");
    if serial.is_empty() {
        format!("{hex}.ini")
    } else {
        format!("{serial}_{hex}.ini")
    }
}

/// What to write into a game's settings so its two slots use different cards, or `None` when they already do.
/// `global` and `game` are the [MemoryCards] sections of PCSX2.ini and of the game's own file.
pub fn separate_slots(
    global: Option<&[String]>,
    game: Option<&[String]>,
) -> Option<IndexMap<String, String>> {
    let global_slot = |n: usize| Slot {
        enabled: enabled(value(global, &format!("Slot{n}_Enable"))).unwrap_or(true),
        file: value(global, &format!("Slot{n}_Filename"))
            .unwrap_or_else(|| DEFAULT_CARD[n - 1].to_string()),
    };
    let own = |n: usize| OwnSlot {
        enabled: enabled(value(game, &format!("Slot{n}_Enable"))),
        file: value(game, &format!("Slot{n}_Filename")),
    };
    let g = [global_slot(1), global_slot(2)];
    let o = [own(1), own(2)];
    let slot = |i: usize| Slot {
        enabled: o[i].enabled.unwrap_or(g[i].enabled),
        file: o[i].file.clone().unwrap_or_else(|| g[i].file.clone()),
    };
    let (s1, s2) = (slot(0), slot(1));
    if !s1.enabled || !s2.enabled || s1.file.to_lowercase() != s2.file.to_lowercase() {
        return None;
    }
    let card = s1.file.to_lowercase();
    let one = |key: &str, value: &str| -> Option<IndexMap<String, String>> {
        Some(IndexMap::from([(key.to_string(), value.to_string())]))
    };
    // The slot the game chose a card for keeps it; the other one gets the card the chosen slot would have used.
    if o[0].file.is_some() && o[1].file.is_none() {
        return if g[0].file.to_lowercase() != card {
            one("Slot2_Filename", &g[0].file)
        } else {
            one("Slot2_Enable", "false")
        };
    }
    if o[1].file.is_some() && o[0].file.is_none() {
        return if g[1].file.to_lowercase() != card {
            one("Slot1_Filename", &g[1].file)
        } else {
            one("Slot2_Enable", "false")
        };
    }
    one("Slot2_Enable", "false")
}

/// What [`fix_shared_memory_card`] gets.
#[derive(Clone)]
pub struct FixSharedMemoryCardOptions {
    pub emu_dir: PathBuf,
    pub rom: PathBuf,
    pub log: Logger,
    pub is_running: Option<Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>>,
}

/// Separates the two slots of the game PlayOut is about to start (see above). The check is read-only; `is_running`
/// is asked only when something must be written (a running PCSX2 writes its settings files when it exits), and
/// nothing is written while one runs. A game PCSX2 has not cached yet (no serial and CRC to name its file) is left
/// alone. Never fails.
pub async fn fix_shared_memory_card(deps: FixSharedMemoryCardOptions) -> bool {
    let log = deps.log.clone();
    match fix(&deps).await {
        Ok(changed) => changed,
        Err(err) => {
            log.warn(format!("PCSX2: memory card check failed: {err}"));
            false
        }
    }
}

async fn fix(deps: &FixSharedMemoryCardOptions) -> anyhow::Result<bool> {
    let emu_dir = &deps.emu_dir;
    let log = &deps.log;
    let rom = deps.rom.to_string_lossy();
    // A failure to find or read the cache (no PCSX2.ini answer, no cache yet) is "nothing to do", not an error.
    let cache = match pcsx2_cache_file(emu_dir).await {
        Ok(file) => match tokio::fs::read(&file).await {
            Ok(bytes) => bytes,
            Err(_) => return Ok(false),
        },
        Err(_) => return Ok(false),
    };
    let Some(record) = cached_record(Some(&cache), &deps.rom) else {
        log.info(format!(
            "PCSX2: memory cards not checked for {rom}: not in the game list cache yet"
        ));
        return Ok(false);
    };
    let file = emu_dir
        .join("gamesettings")
        .join(game_settings_name(&record.serial, record.crc));
    let global =
        read_ini_section(&emu_dir.join("inis").join("PCSX2.ini"), "MemoryCards", None).await?;
    let game = read_ini_section(&file, "MemoryCards", None).await?;
    let Some(change) = separate_slots(global.as_deref(), game.as_deref()) else {
        return Ok(false);
    };
    if let Some(is_running) = &deps.is_running {
        if is_running().await {
            log.info("PCSX2 is running: its shared memory card is separated at a later launch");
            return Ok(false);
        }
    }
    set_ini_values(&file, "MemoryCards", &change, None).await?;
    let serial = if record.serial.is_empty() {
        "the game"
    } else {
        record.serial.as_str()
    };
    log.info(format!(
        "PCSX2: both memory card slots of {serial} used one card; {}",
        change
            .iter()
            .map(|(k, v)| format!("{k} = {v}"))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    Ok(true)
}
