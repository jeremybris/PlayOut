use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::types::{string_enum, EmulatorCommand, Game, LaunchSpec, SystemDefinition};

/// The system's command named by `name`: its id or label, or an id or label it replaced (`aliases`, e.g. the three
/// RPCS3 commands PlayOut merged into one). Exact matches only; None when nothing matches.
pub fn find_emulator_command(
    system: &SystemDefinition,
    name: Option<&str>,
) -> Option<EmulatorCommand> {
    let name = name.filter(|name| !name.is_empty())?;
    let emulators = &system.emulators;
    emulators
        .iter()
        .find(|e| e.id == name)
        // ES-DE's own label before the shown one: ES-DE's "Dolphin" is the RetroArch core, shown "Dolphin
        // (RetroArch)", while the standalone Dolphin is shown "Dolphin".
        .or_else(|| {
            emulators
                .iter()
                .find(|e| e.esde_label.as_deref() == Some(name))
        })
        .or_else(|| emulators.iter().find(|e| e.label == name))
        .or_else(|| {
            emulators.iter().find(|e| {
                e.aliases
                    .as_ref()
                    .is_some_and(|aliases| aliases.iter().any(|alias| alias == name))
            })
        })
        .cloned()
}

const STANDALONE: &str = " (Standalone)";

/// `text` holds `needle` (ASCII, lower case), letter case ignored: a JS `/needle/i` test.
fn contains_ignore_ascii_case(text: &str, needle: &str) -> bool {
    text.to_ascii_lowercase().contains(needle)
}

/// The name an emulator command is shown by (Settings › Emulators, the Edit sheet): ES-DE calls a RetroArch core by
/// the core's name ("PCSX2") and the program by its name plus "(Standalone)" ("PCSX2 (Standalone)"), which reads the
/// wrong way round. PlayOut shows "PCSX2 (RetroArch)" and "PCSX2"; ES-DE's label stays in `esdeLabel`.
pub fn display_emulator_label(label: &str, command: &str) -> String {
    if contains_ignore_ascii_case(command, "%emulator_retroarch%") {
        return if contains_ignore_ascii_case(label, "(retroarch)") {
            label.to_string()
        } else {
            format!("{label} (RetroArch)")
        };
    }
    label.strip_suffix(STANDALONE).unwrap_or(label).to_string()
}

/// A command with its shown name (display_emulator_label), keeping ES-DE's label in `esdeLabel` when it changed.
pub fn with_display_label(e: &EmulatorCommand) -> EmulatorCommand {
    if e.esde_label.is_some() {
        return e.clone();
    }
    let label = display_emulator_label(&e.label, &e.command);
    if label == e.label {
        return e.clone();
    }
    let mut shown = e.clone();
    shown.esde_label = Some(std::mem::replace(&mut shown.label, label));
    shown
}

string_enum! {
    /// Where effective_emulator_command found its command (for logs).
    EmulatorChoiceOrigin {
        Request => "request",
        Game => "game",
        Scan => "scan",
        Preferred => "preferred",
    }
}

/// The options of effective_emulator_command.
#[derive(Default)]
pub struct EffectiveEmulatorCommandOptions<'a> {
    /// The emulator asked for explicitly (this launch).
    pub requested: Option<String>,
    /// Told about each name that names no command of the system.
    pub on_unknown: Option<Box<dyn Fn(&str, EmulatorChoiceOrigin) + Send + Sync + 'a>>,
}

/// The command a launch of `game` runs: the explicitly requested emulator, then the game's own choice
/// (game.user.emulatorId), then the scan's choice for the ROM (launch.emulatorId), then the preferred emulator for the
/// system (settings.emulators.preferred), then the system's default (first) command; for the last two an archived ROM
/// the command's emulator cannot open runs RetroArch instead (for_archive). Each name goes through
/// find_emulator_command; one that names no command is skipped (reported through `on_unknown`). Shared by the launch
/// (selectCommand) and the game menus, so what the menus show is what runs.
pub fn effective_emulator_command(
    system: &SystemDefinition,
    game: &Game,
    preferred: Option<&IndexMap<String, String>>,
    options: EffectiveEmulatorCommandOptions<'_>,
) -> Option<EmulatorCommand> {
    let EffectiveEmulatorCommandOptions {
        requested,
        on_unknown,
    } = options;
    let scan: Option<&str> = match &game.launch {
        LaunchSpec::Emulator { emulator_id, .. } => emulator_id.as_deref(),
        _ => None,
    };
    let choices: [(Option<&str>, EmulatorChoiceOrigin); 4] = [
        (requested.as_deref(), EmulatorChoiceOrigin::Request),
        (game.user.emulator_id.as_deref(), EmulatorChoiceOrigin::Game),
        (scan, EmulatorChoiceOrigin::Scan),
        (
            preferred
                .and_then(|preferred| preferred.get(&system.id))
                .map(String::as_str),
            EmulatorChoiceOrigin::Preferred,
        ),
    ];
    for (name, origin) in choices {
        let Some(name) = name.filter(|name| !name.is_empty()) else {
            continue;
        };
        if let Some(found) = find_emulator_command(system, Some(name)) {
            return Some(if origin == EmulatorChoiceOrigin::Preferred {
                for_archive(system, game, found)
            } else {
                found
            });
        }
        if let Some(on_unknown) = &on_unknown {
            on_unknown(name, origin);
        }
    }
    let fallback = system.emulators.first()?.clone();
    Some(for_archive(system, game, fallback))
}

/// A system-wide command (the default, or the system's choice in Settings) whose emulator cannot open a .zip / .7z
/// (DuckStation, Dolphin, Azahar, PPSSPP: `noArchives`) gives an archived ROM to the system's first RetroArch command,
/// which unpacks it. A choice made for the game itself or for this launch is never replaced.
fn for_archive(
    system: &SystemDefinition,
    game: &Game,
    command: EmulatorCommand,
) -> EmulatorCommand {
    let LaunchSpec::Emulator { rom_path, .. } = &game.launch else {
        return command;
    };
    if command.no_archives != Some(true) {
        return command;
    }
    if !is_archive_rom(rom_path) {
        return command;
    }
    system
        .emulators
        .iter()
        .find(|e| e.command.contains("%EMULATOR_RETROARCH%"))
        .cloned()
        .unwrap_or(command)
}

/// A ROM file inside a .zip or .7z archive (what RetroArch unpacks and most standalone emulators cannot open).
pub fn is_archive_rom(rom_path: &str) -> bool {
    let lower = rom_path.to_ascii_lowercase();
    lower.ends_with(".zip") || lower.ends_with(".7z")
}
