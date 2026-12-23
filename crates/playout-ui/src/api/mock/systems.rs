//! Emulated systems and emulators for the mock: a subset of ES-DE's Windows es_systems.xml / es_find_rules.xml
//! (docs/research/esde-systems.json, esde-find-rules.json) shaped exactly like the real emulation service's output.

use std::collections::HashSet;
use std::ops::Deref;
use std::sync::LazyLock;

use indexmap::IndexMap;
use playout_shared::emulators::{find_emulator_command, with_display_label};
use playout_shared::platforms::SYSTEM_SORT_BASE;
use playout_shared::types::{
    EmulatorCommand, EmulatorStatus, EmulatorStatusFoundBy, Platform, PlatformKind,
    SystemDefinition, SystemInfo,
};
use regex::Regex;

use super::data::strings;

/// Where PlayOut's find rules expand %ESPATH% (the app folder) and ~ (the user profile) on this fake machine.
const APP_DIR: &str = "C:\\Users\\Player\\AppData\\Local\\Programs\\PlayOut";
const USER_DATA_DIR: &str = "C:\\Users\\Player\\AppData\\Roaming\\PlayOut";
const HOME: &str = "C:\\Users\\Player";

/// PORT-NOTE: TS `interface MockSystem extends SystemDefinition`; the definition is a field here, and its fields are
/// read through it (`system.id`).
#[derive(Debug, Clone, PartialEq)]
pub struct MockSystem {
    pub definition: SystemDefinition,
    /// Position of the system in resources/systems/systems.json; sort_order = SYSTEM_SORT_BASE + position.
    pub position: i64,
    /// simple-icons slug of the manufacturer, or a lucide icon name when there is no brand glyph.
    pub icon: &'static str,
}

impl Deref for MockSystem {
    type Target = SystemDefinition;

    fn deref(&self) -> &SystemDefinition {
        &self.definition
    }
}

/// An emulator command, with its shown name as the real catalog gives it (the core's emulation systems): "PCSX2
/// (RetroArch)", "PCSX2".
fn command(id: &str, label: &str, command: &str) -> EmulatorCommand {
    with_display_label(&EmulatorCommand {
        id: id.to_string(),
        label: label.to_string(),
        command: command.to_string(),
        ..Default::default()
    })
}

/// A RetroArch core's command.
fn core(id: &str, label: &str, library: &str) -> EmulatorCommand {
    command(
        id,
        label,
        &format!("%EMULATOR_RETROARCH% -L %CORE_RETROARCH%\\{library}_libretro.dll %ROM%"),
    )
}

pub static MOCK_SYSTEMS: LazyLock<Vec<MockSystem>> = LazyLock::new(|| {
    vec![
        MockSystem {
            definition: SystemDefinition {
                id: "snes".into(),
                name: "Nintendo SNES (Super Nintendo)".into(),
                aliases: Some(strings(&["sfc", "superfamicom"])),
                extensions: strings(&[
                    ".bin", ".bml", ".bs", ".bsx", ".fig", ".sfc", ".smc", ".swc", ".7z", ".zip",
                ]),
                platform_key: "snes".into(),
                manufacturer: Some("Nintendo".into()),
                release_year: Some(1992),
                emulators: vec![
                    core("retroarch-snes9x", "Snes9x - Current", "snes9x"),
                    core("retroarch-bsnes", "bsnes", "bsnes"),
                    command("snes9x", "Snes9x (Standalone)", "%EMULATOR_SNES9X% %ROM%"),
                ],
                dir_extensions: None,
            },
            position: 149,
            icon: "nintendo",
        },
        MockSystem {
            definition: SystemDefinition {
                id: "psx".into(),
                name: "Sony PlayStation".into(),
                aliases: Some(strings(&["ps1", "playstation"])),
                extensions: strings(&[
                    ".bin", ".chd", ".cue", ".ecm", ".img", ".iso", ".m3u", ".mdf", ".pbp", ".7z",
                    ".zip",
                ]),
                platform_key: "psx".into(),
                manufacturer: Some("Sony".into()),
                release_year: Some(1994),
                emulators: vec![
                    EmulatorCommand {
                        no_archives: Some(true),
                        ..command(
                            "duckstation",
                            "DuckStation (Standalone)",
                            "%EMULATOR_DUCKSTATION% -batch -fullscreen %ROM%",
                        )
                    },
                    core("retroarch-swanstation", "SwanStation", "swanstation"),
                    core(
                        "retroarch-beetle-psx-hw",
                        "Beetle PSX HW",
                        "mednafen_psx_hw",
                    ),
                ],
                dir_extensions: None,
            },
            position: 133,
            icon: "playstation",
        },
        MockSystem {
            definition: SystemDefinition {
                id: "n64".into(),
                name: "Nintendo 64".into(),
                aliases: Some(strings(&["nintendo64"])),
                extensions: strings(&[
                    ".bin", ".d64", ".n64", ".ndd", ".u1", ".v64", ".z64", ".7z", ".zip",
                ]),
                platform_key: "n64".into(),
                manufacturer: Some("Nintendo".into()),
                release_year: Some(1996),
                emulators: vec![
                    core(
                        "retroarch-mupen64plus-next",
                        "Mupen64Plus-Next",
                        "mupen64plus_next",
                    ),
                    core("retroarch-parallel-n64", "ParaLLEl N64", "parallel_n64"),
                ],
                dir_extensions: None,
            },
            position: 100,
            icon: "nintendo",
        },
        MockSystem {
            definition: SystemDefinition {
                id: "gba".into(),
                name: "Nintendo Game Boy Advance".into(),
                aliases: Some(strings(&["gameboyadvance"])),
                extensions: strings(&[
                    ".agb", ".bin", ".cgb", ".gb", ".gba", ".gbc", ".sgb", ".7z", ".zip",
                ]),
                platform_key: "gba".into(),
                manufacturer: Some("Nintendo".into()),
                release_year: Some(2001),
                emulators: vec![
                    command("mgba", "mGBA (Standalone)", "%EMULATOR_MGBA% -f %ROM%"),
                    core("retroarch-mgba", "mGBA", "mgba"),
                ],
                dir_extensions: None,
            },
            position: 65,
            icon: "nintendo",
        },
        MockSystem {
            definition: SystemDefinition {
                id: "switch".into(),
                name: "Nintendo Switch".into(),
                aliases: Some(strings(&["nsw"])),
                extensions: strings(&[".nca", ".nro", ".nso", ".nsp", ".xci"]),
                platform_key: "switch".into(),
                manufacturer: Some("Nintendo".into()),
                release_year: Some(2017),
                emulators: vec![
                    command(
                        "ryujinx",
                        "Ryujinx (Standalone)",
                        "%EMULATOR_RYUJINX% %ROM%",
                    ),
                    command("eden", "Eden (Standalone)", "%EMULATOR_EDEN% -f -g %ROM%"),
                ],
                dir_extensions: None,
            },
            position: 159,
            icon: "nintendo",
        },
        // The mock's Burnout Revenge (an ISO): its Play menu's Convert lists the Xbox 360 conversions.
        MockSystem {
            definition: SystemDefinition {
                id: "xbox360".into(),
                name: "Microsoft Xbox 360".into(),
                aliases: Some(strings(&["x360"])),
                extensions: strings(&[".", ".iso", ".lnk", ".xex", ".zar"]),
                platform_key: "xbox360".into(),
                manufacturer: Some("Microsoft".into()),
                release_year: Some(2005),
                emulators: vec![command(
                    "xenia",
                    "Xenia (Standalone)",
                    "%EMULATOR_XENIA% %ROM%",
                )],
                dir_extensions: None,
            },
            position: 200,
            icon: "microsoft",
        },
        MockSystem {
            definition: SystemDefinition {
                id: "dreamcast".into(),
                name: "Sega Dreamcast".into(),
                aliases: Some(strings(&["dc"])),
                extensions: strings(&[
                    ".cdi", ".chd", ".cue", ".gdi", ".iso", ".m3u", ".7z", ".zip",
                ]),
                platform_key: "dreamcast".into(),
                manufacturer: Some("Sega".into()),
                release_year: Some(1998),
                emulators: vec![
                    core("retroarch-flycast", "Flycast", "flycast"),
                    command(
                        "flycast",
                        "Flycast (Standalone)",
                        "%EMULATOR_FLYCAST% %ROM%",
                    ),
                    command(
                        "redream",
                        "Redream (Standalone)",
                        "%EMULATOR_REDREAM% %ROM%",
                    ),
                ],
                dir_extensions: None,
            },
            position: 47,
            icon: "sega",
        },
        MockSystem {
            definition: SystemDefinition {
                id: "genesis".into(),
                name: "Sega Genesis".into(),
                aliases: Some(strings(&["megadrive", "md"])),
                extensions: strings(&[
                    ".32x", ".bin", ".chd", ".cue", ".gen", ".iso", ".md", ".sg", ".smd", ".7z",
                    ".zip",
                ]),
                platform_key: "genesis".into(),
                manufacturer: Some("Sega".into()),
                release_year: Some(1989),
                emulators: vec![
                    core(
                        "retroarch-genesis-plus-gx",
                        "Genesis Plus GX",
                        "genesis_plus_gx",
                    ),
                    core("retroarch-blastem", "BlastEm", "blastem"),
                ],
                dir_extensions: None,
            },
            position: 68,
            icon: "sega",
        },
        MockSystem {
            definition: SystemDefinition {
                id: "arcade".into(),
                name: "Arcade".into(),
                aliases: Some(strings(&["mame", "fba", "fbneo"])),
                extensions: strings(&[".7z", ".zip"]),
                platform_key: "arcade".into(),
                manufacturer: None,
                release_year: None,
                emulators: vec![
                    core("retroarch-mame", "MAME - Current", "mame"),
                    core("retroarch-fbneo", "FinalBurn Neo", "fbneo"),
                    command("mame", "MAME (Standalone)", "%EMULATOR_MAME% %BASENAME%"),
                ],
                dir_extensions: None,
            },
            position: 13,
            icon: "gamepad-2",
        },
    ]
});

struct MockEmulator {
    id: &'static str,
    name: &'static str,
    /// Where the find rules locate it on this fake machine; None = not installed.
    rule_path: Option<String>,
    searched_paths: Vec<String>,
    cores_dir: Option<&'static str>,
    download_url: &'static str,
}

fn emulators_dir(relative: &str) -> [String; 2] {
    [
        format!("{APP_DIR}\\Emulators\\{relative}"),
        format!("{USER_DATA_DIR}\\Emulators\\{relative}"),
    ]
}

/// The fixed places the find rules look, then the Emulators folders' `relatives`.
fn searched(fixed: &[&str], relatives: &[&str]) -> Vec<String> {
    let mut paths = strings(fixed);
    paths.extend(
        relatives
            .iter()
            .flat_map(|relative| emulators_dir(relative)),
    );
    paths
}

static MOCK_EMULATORS: LazyLock<Vec<MockEmulator>> = LazyLock::new(|| {
    vec![
        MockEmulator {
            id: "RETROARCH",
            name: "RetroArch",
            rule_path: Some("C:\\RetroArch-Win64\\retroarch.exe".into()),
            cores_dir: Some("C:\\RetroArch-Win64\\cores"),
            searched_paths: strings(&[
                "HKLM\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths\\retroarch.exe",
                "%PATH%\\retroarch.exe",
                "C:\\RetroArch-Win64\\retroarch.exe",
            ]),
            download_url: "https://www.retroarch.com/?page=platforms",
        },
        MockEmulator {
            id: "SNES9X",
            name: "Snes9x",
            rule_path: Some(format!("{APP_DIR}\\Emulators\\snes9x\\snes9x-x64.exe")),
            cores_dir: None,
            searched_paths: searched(&["%PATH%\\snes9x-x64.exe"], &["snes9x\\snes9x-x64.exe"]),
            download_url: "https://github.com/snes9xgit/snes9x/releases",
        },
        MockEmulator {
            id: "DUCKSTATION",
            name: "DuckStation",
            rule_path: None,
            cores_dir: None,
            searched_paths: searched(
                &[
                    "%PATH%\\duckstation-qt-x64-ReleaseLTCG.exe",
                    "%PATH%\\duckstation-qt-x64-ReleaseLTCG-SSE2.exe",
                    "%PATH%\\duckstation-nogui-x64-ReleaseLTCG.exe",
                ],
                &[
                    "duckstation\\duckstation-qt-x64-ReleaseLTCG.exe",
                    "duckstation\\duckstation-qt-x64-ReleaseLTCG-SSE2.exe",
                    "duckstation\\duckstation-nogui-x64-ReleaseLTCG.exe",
                ],
            ),
            download_url: "https://github.com/stenzel/duckstation/releases",
        },
        MockEmulator {
            id: "MGBA",
            name: "mGBA",
            rule_path: Some("C:\\Program Files\\mGBA\\mGBA.exe".into()),
            cores_dir: None,
            searched_paths: strings(&[
                "HKLM\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\mGBA_is1\\InstallLocation",
                "%PATH%\\mGBA.exe",
                "C:\\Program Files\\mGBA\\mGBA.exe",
            ]),
            download_url: "https://mgba.io/downloads.html",
        },
        MockEmulator {
            id: "RYUJINX",
            name: "Ryujinx",
            rule_path: None,
            cores_dir: None,
            searched_paths: {
                let mut paths = searched(
                    &["%PATH%\\Ryujinx.exe", "%PATH%\\Ryujinx.Ava.exe"],
                    &["ryujinx\\Ryujinx.exe", "ryujinx\\Ryujinx.Ava.exe"],
                );
                paths.push(format!("{HOME}\\Desktop\\ryujinx\\Ryujinx.exe"));
                paths
            },
            download_url: "https://git.ryujinx.app/ryubing/ryujinx/-/releases",
        },
        MockEmulator {
            id: "FLYCAST",
            name: "Flycast",
            rule_path: Some(format!("{APP_DIR}\\Emulators\\flycast\\flycast.exe")),
            cores_dir: None,
            searched_paths: searched(&["%PATH%\\flycast.exe"], &["flycast\\flycast.exe"]),
            download_url: "https://github.com/flyinghead/flycast/releases",
        },
        MockEmulator {
            id: "MAME",
            name: "MAME",
            rule_path: Some(format!("{USER_DATA_DIR}\\Emulators\\mame\\mame.exe")),
            cores_dir: None,
            searched_paths: searched(&["%PATH%\\mame.exe"], &["mame\\mame.exe"]),
            download_url: "https://www.mamedev.org/release.html",
        },
    ]
});

/// Where PlayOut installs its own emulators on this fake machine (the Emulators folder next to PlayOut.exe).
pub const MOCK_SETUP_ROOT: &str = "C:\\Users\\Player\\AppData\\Local\\Programs\\PlayOut\\Emulators";

/// One of [`SETUP_EMULATORS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupEmulator {
    pub id: &'static str,
    pub name: &'static str,
    pub folder: &'static str,
    pub exe: &'static str,
}

const fn setup(
    id: &'static str,
    name: &'static str,
    folder: &'static str,
    exe: &'static str,
) -> SetupEmulator {
    SetupEmulator {
        id,
        name,
        folder,
        exe,
    }
}

/// The emulators PlayOut downloads and sets up itself (the core's emulator_setup catalog): id, name, folder, exe.
pub const SETUP_EMULATORS: &[SetupEmulator] = &[
    setup(
        "DUCKSTATION",
        "DuckStation",
        "DuckStation",
        "duckstation-qt-x64-ReleaseLTCG.exe",
    ),
    setup("PCSX2", "PCSX2", "PCSX2", "pcsx2-qt.exe"),
    setup("RPCS3", "RPCS3", "RPCS3", "rpcs3.exe"),
    setup("DOLPHIN", "Dolphin", "Dolphin", "Dolphin.exe"),
    setup("PPSSPP", "PPSSPP", "PPSSPP", "PPSSPPWindows64.exe"),
    setup("FLYCAST", "Flycast", "Flycast", "flycast.exe"),
    setup("AZAHAR", "Azahar", "Azahar", "azahar.exe"),
    setup("MELONDS", "melonDS", "melonDS", "melonDS.exe"),
    setup("MGBA", "mGBA", "mGBA", "mGBA.exe"),
    setup("RYUJINX", "Ryujinx", "Ryujinx", "Ryujinx.exe"),
    setup("M2EMULATOR", "Model 2 Emulator", "Model2", "EMULATOR.EXE"),
    setup("SCUMMVM", "ScummVM", "ScummVM", "scummvm.exe"),
    setup("MAME", "MAME", "MAME", "mame.exe"),
    setup("RETROARCH", "RetroArch", "RetroArch", "retroarch.exe"),
];

/// The exe a set-up emulator runs from on this fake machine.
pub fn setup_exe_of(id: &str) -> Option<String> {
    SETUP_EMULATORS
        .iter()
        .find(|e| e.id == id)
        .map(|spec| format!("{MOCK_SETUP_ROOT}\\{}\\{}", spec.folder, spec.exe))
}

/// Emulator statuses as get_emulators() reports them, honouring settings.emulators.overrides. `installed` holds the
/// ids PlayOut set up itself: after a user override and before the find rules, like the real resolver.
pub fn emulator_statuses(
    overrides: &IndexMap<String, String>,
    cores_dir_override: Option<&str>,
    installed: Option<&HashSet<String>>,
) -> Vec<EmulatorStatus> {
    MOCK_EMULATORS
        .iter()
        .map(|e| {
            let override_path = overrides.get(e.id);
            let managed = installed
                .is_some_and(|ids| ids.contains(e.id))
                .then(|| setup_exe_of(e.id))
                .flatten();
            // An empty override still hides the other paths, but nothing "found" it.
            let found_by = if override_path.is_some_and(|path| !path.is_empty()) {
                Some(EmulatorStatusFoundBy::Override)
            } else if managed.is_some() {
                Some(EmulatorStatusFoundBy::Playout)
            } else if e.rule_path.is_some() {
                Some(EmulatorStatusFoundBy::Rule)
            } else {
                None
            };
            let path = override_path
                .cloned()
                .or(managed)
                .or_else(|| e.rule_path.clone());
            let cores_dir = if e.id == "RETROARCH" {
                let found = path.as_deref().is_some_and(|path| !path.is_empty());
                cores_dir_override
                    .or_else(|| e.cores_dir.filter(|_| found))
                    .map(str::to_string)
            } else {
                None
            };
            EmulatorStatus {
                id: e.id.to_string(),
                name: e.name.to_string(),
                path,
                found_by,
                searched_paths: e.searched_paths.clone(),
                cores_dir,
                download_url: Some(e.download_url.to_string()),
                installable: Some(SETUP_EMULATORS.iter().any(|s| s.id == e.id)),
            }
        })
        .collect()
}

static EMULATOR_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"%EMULATOR_([A-Z0-9!._-]+)%").expect("static regex"));

/// Which %EMULATOR_X% names a command template needs.
pub fn emulators_referenced(command: &str) -> Vec<String> {
    EMULATOR_PLACEHOLDER
        .captures_iter(command)
        .map(|m| m[1].to_string())
        .collect()
}

/// SystemInfo rows for get_systems(): definitions plus game counts and the command ids whose emulator was found.
pub fn system_infos(
    game_counts: &IndexMap<String, i64>,
    emulators: &[EmulatorStatus],
) -> Vec<SystemInfo> {
    let found: HashSet<&str> = emulators
        .iter()
        .filter(|e| e.path.as_deref().is_some_and(|path| !path.is_empty()))
        .map(|e| e.id.as_str())
        .collect();
    MOCK_SYSTEMS
        .iter()
        .map(|s| {
            let available = s
                .emulators
                .iter()
                .filter(|c| {
                    emulators_referenced(&c.command)
                        .iter()
                        .all(|id| found.contains(id.as_str()))
                })
                .map(|c| c.id.clone())
                .collect();
            SystemInfo::from_definition(
                s.definition.clone(),
                game_counts.get(&s.id).copied().unwrap_or(0),
                available,
            )
        })
        .collect()
}

/// Platform rows (kind 'system') for the systems that have games, as the ROM provider registers them.
pub fn system_platforms<S: AsRef<str>>(system_ids: impl IntoIterator<Item = S>) -> Vec<Platform> {
    let wanted: HashSet<String> = system_ids
        .into_iter()
        .map(|id| id.as_ref().to_string())
        .collect();
    MOCK_SYSTEMS
        .iter()
        .filter(|s| wanted.contains(&s.id))
        .map(|s| Platform {
            id: s.id.clone(),
            name: s.name.clone(),
            short_name: short_name_of(&s.id).map(str::to_string),
            kind: PlatformKind::System,
            icon: s.icon.to_string(),
            sort_order: SYSTEM_SORT_BASE + s.position,
            manufacturer: s.manufacturer.clone(),
            release_year: s.release_year,
        })
        .collect()
}

fn short_name_of(system_id: &str) -> Option<&'static str> {
    Some(match system_id {
        "snes" => "SNES",
        "psx" => "PS1",
        "n64" => "N64",
        "gba" => "GBA",
        "switch" => "Switch",
        "dreamcast" => "Dreamcast",
        "genesis" => "Genesis",
        "arcade" => "Arcade",
        _ => return None,
    })
}

/// What [`primary_emulator_for`] answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrimaryEmulator {
    pub emulator_id: String,
    pub command_label: String,
}

/// The emulator a ROM launch needs for its system's preferred (first) command, e.g. 'RYUJINX' for switch.
pub fn primary_emulator_for(system_id: &str, command_id: Option<&str>) -> Option<PrimaryEmulator> {
    let system = MOCK_SYSTEMS.iter().find(|s| s.id == system_id)?;
    let command = find_emulator_command(&system.definition, command_id)
        .or_else(|| system.emulators.first().cloned())?;
    let emulator_id = emulators_referenced(&command.command).into_iter().next()?;
    Some(PrimaryEmulator {
        emulator_id,
        command_label: command.label,
    })
}
