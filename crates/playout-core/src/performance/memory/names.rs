// Image names the memory cleanup never trims, as lower-case base names without ".exe" (what normalize_image gives).
// Free of other dependencies, so the C# of both tiers (trim_cs) is generated from the same lists: HARD_NEVER_NAMES
// and HARD_NEVER_PREFIXES are checked again there, against the name of the process that was actually opened.

use std::collections::HashSet;
use std::sync::LazyLock;

use crate::overlay::overlay_logic::ANTI_CHEAT;

/// A line terminator of a JavaScript regular expression: what `.` never matches.
fn is_js_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// What JavaScript's `String.prototype.trim` removes (white space and line terminators).
fn is_js_white_space(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// 'C:\\x\\Game.EXE' -> 'game' (the same rule as process_monitor's normalize_process_name).
pub fn normalize_image(name: &str) -> String {
    // `/^.*[\\/]/`: everything up to the last separator of the first line ('.' stops at a line terminator).
    let first_line_end = name.find(is_js_line_terminator).unwrap_or(name.len());
    let base = match name[..first_line_end].rfind(['\\', '/']) {
        Some(separator) => &name[separator + 1..],
        None => name,
    };
    let lower = base.trim_matches(is_js_white_space).to_lowercase();
    match lower.strip_suffix(".exe") {
        Some(stem) => stem.to_string(),
        None => lower,
    }
}

/// Windows' kernel-side and session processes: trimming one stalls the whole desktop, sound or sign-in.
pub const CRITICAL_NAMES: &[&str] = &[
    "system",
    "system idle process",
    "idle",
    "secure system",
    "registry",
    "memory compression",
    "memcompression",
    "smss",
    "csrss",
    "wininit",
    "winlogon",
    "services",
    "lsass",
    "lsaiso",
    "svchost",
    "dwm",
    "fontdrvhost",
    "audiodg",
    "sihost",
    "ctfmon",
    "wudfhost",
    "vmmem",
    "vmmemwsl",
    "vmwp",
    "vmcompute",
];

/// Security software: Microsoft Defender's processes and the common third-party engines' services.
pub const SECURITY_NAMES: &[&str] = &[
    "msmpeng",
    "nissrv",
    "securityhealthservice",
    "securityhealthsystray",
    "mpdefendercoreservice",
    "mpcmdrun",
    "smartscreen",
    "sgrmbroker",
    "mssense",
    "avp",
    "avpui",
    "avgsvc",
    "avastsvc",
    "mbamservice",
    "ekrn",
    "bdservicehost",
    "vsserv",
    "mcshield",
    "mfemms",
    "nortonsecurity",
    "wrsa",
    "savservice",
    "csfalconservice",
    "csfalconcontainer",
    "sentinelagent",
    "sentinelservicehost",
    "bdagent",
    "avastui",
    "avgui",
    "egui",
    "nswscsvc",
    // Riot Vanguard's tray program (its service, vgc, is in the anti-cheat list).
    "vgtray",
];

/// Name prefixes of security software (Defender for Endpoint: SenseNdr, SenseCncProxy, SenseIR, SenseTVM ...).
pub const SECURITY_PREFIXES: &[&str] = &["sense"];

/// Game streaming hosts and clients: a trimmed encoder or decoder drops frames.
pub const STREAMING_NAMES: &[&str] = &[
    "sunshine",
    "sunshinesvc",
    "moonlight",
    "apollo",
    "nvstreamer",
    "steam_monitor",
];

/// Anti-cheat services (overlay_logic's ANTI_CHEAT, the list the overlay's pause and Enhanced Sleep/Wake use).
pub static ANTI_CHEAT_NAMES: LazyLock<Vec<String>> = LazyLock::new(|| {
    ANTI_CHEAT
        .iter()
        .map(|name| normalize_image(name))
        .collect()
});

/// The names both tiers' C# refuses whatever pid list it is given: Windows' critical processes, security software,
/// anti-cheat and streaming.
pub static HARD_NEVER_NAMES: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut seen: HashSet<String> = HashSet::new();
    let mut names: Vec<String> = Vec::new();
    let all = CRITICAL_NAMES
        .iter()
        .chain(SECURITY_NAMES)
        .map(|name| name.to_string())
        .chain(ANTI_CHEAT_NAMES.iter().cloned())
        .chain(STREAMING_NAMES.iter().map(|name| name.to_string()));
    for name in all {
        if seen.insert(name.clone()) {
            names.push(name);
        }
    }
    names
});
pub const HARD_NEVER_PREFIXES: &[&str] = SECURITY_PREFIXES;

/// Store clients, their overlays and the tools that draw into a game (RivaTuner, PresentMon): left alone while a
/// game runs, because one of them owns the game's licence check, overlay, cloud saves or controller support.
pub const LAUNCHER_NAMES: &[&str] = &[
    "steam",
    "steamwebhelper",
    "steamservice",
    "gameoverlayui",
    "gameoverlayui64",
    "epicgameslauncher",
    "epicwebhelper",
    "epiconlineservicesuserhelper",
    "eosoverlayrenderer-win64-shipping",
    "eosoverlayrenderer-win32-shipping",
    "galaxyclient",
    "galaxyclient helper",
    "galaxyclientservice",
    "galaxycommunication",
    "galaxyoverlay",
    "battle.net",
    "agent",
    "eadesktop",
    "eabackgroundservice",
    "ealocalhostsvc",
    "origin",
    "originwebhelperservice",
    "ubisoftconnect",
    "upc",
    "uplaywebcore",
    "ubisoftgamelauncher",
    "ubisoftgamelauncher64",
    "gamingservices",
    "gamingservicesnet",
    "xboxpcapp",
    "xboxpcappft",
    "xboxapp",
    "gamebar",
    "gamebarftserver",
    "gamebarpresencewriter",
    "rockstarservice",
    "socialclubhelper",
    "amazon games",
    "itch",
    "playnite.desktopapp",
    "playnite.fullscreenapp",
    "rtss",
    "rtsshooksloader64",
    "encoderserver",
    "encoderserver64",
    "msiafterburner",
    "presentmon",
];

/// Emulators: never trimmed, whether PlayOut started them or not (an emulator's whole memory is the game).
pub const EMULATOR_NAMES: &[&str] = &[
    "retroarch",
    "rpcs3",
    "cemu",
    "ryujinx",
    "ryujinx.ava",
    "yuzu",
    "eden",
    "citron",
    "sudachi",
    "suyu",
    "azahar",
    "lime3ds",
    "xemu",
    "mame",
    "melonds",
    "mgba",
    "mgba-sdl",
    "flycast",
    "redream",
    "vita3k",
    "shadps4",
    "mesen",
    "bsnes",
    "ares",
    "desmume",
    "project64",
    "simple64-gui",
    "rmg",
    "scummvm",
    "fs-uae",
    "winuae",
    "winuae64",
    "bigpemu",
    "supermodel",
    "cxbx",
    "cxbxr-ldr",
    "visualboyadvance-m",
    "stella",
    "hatari",
    "openmsx",
    "vice",
    "x64sc",
    "play",
    "gopher64",
    "model2",
    "emulator_multicpu",
    "demul",
    "nulldc",
    "ruffle",
];

/// Emulators whose file name carries a build suffix (pcsx2-qtx64-avx2, duckstation-qt-x64-ReleaseLTCG, ...).
pub const EMULATOR_PREFIXES: &[&str] = &[
    "pcsx2",
    "duckstation",
    "dolphin",
    "ppsspp",
    "xenia",
    "snes9x",
    "citra",
    "mupen64plus",
    "dosbox",
    "primehack",
    "mednafen",
];

fn starts_with_any(name: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|p| name.starts_with(p))
}

fn set_of(names: &'static [&'static str]) -> HashSet<&'static str> {
    names.iter().copied().collect()
}

static CRITICAL: LazyLock<HashSet<&'static str>> = LazyLock::new(|| set_of(CRITICAL_NAMES));
static SECURITY: LazyLock<HashSet<&'static str>> = LazyLock::new(|| set_of(SECURITY_NAMES));
static STREAMING: LazyLock<HashSet<&'static str>> = LazyLock::new(|| set_of(STREAMING_NAMES));
static ANTI: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| ANTI_CHEAT_NAMES.iter().map(String::as_str).collect());
static LAUNCHERS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| set_of(LAUNCHER_NAMES));
static EMULATORS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| set_of(EMULATOR_NAMES));

pub fn is_critical_name(name: &str) -> bool {
    CRITICAL.contains(name)
}
pub fn is_security_name(name: &str) -> bool {
    SECURITY.contains(name) || starts_with_any(name, SECURITY_PREFIXES)
}
pub fn is_streaming_name(name: &str) -> bool {
    STREAMING.contains(name)
}
pub fn is_anti_cheat_name(name: &str) -> bool {
    ANTI.contains(name)
}
pub fn is_launcher_name(name: &str) -> bool {
    LAUNCHERS.contains(name)
}
pub fn is_emulator_name(name: &str) -> bool {
    EMULATORS.contains(name) || starts_with_any(name, EMULATOR_PREFIXES)
}
