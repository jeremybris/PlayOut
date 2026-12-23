use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{json, Value};

use crate::emulators::{
    effective_emulator_command, find_emulator_command, EffectiveEmulatorCommandOptions,
};
use crate::types::{EmulatorCommand, Game, SystemDefinition};

/// A system with these commands (the TS tests' `Pick<SystemDefinition, 'id' | 'emulators'>`).
fn system(id: &str, emulators: Value) -> SystemDefinition {
    serde_json::from_value(json!({
        "id": id,
        "name": id,
        "extensions": [],
        "platformKey": id,
        "emulators": emulators
    }))
    .expect("a system")
}

fn ps4() -> SystemDefinition {
    system(
        "ps4",
        json!([
            { "id": "shadps4-shortcut", "label": "shadPS4 (Shortcut)", "command": "%EMULATOR_SHADPS4% %ROM%" },
            {
                "id": "shadps4-eboot",
                "label": "shadPS4 (eboot.bin)",
                "command": "%EMULATOR_SHADPS4% %ROM%",
                "aliases": ["old-eboot"]
            },
            { "id": "shadps4-serial", "label": "shadPS4 (Serial)", "command": "%EMULATOR_SHADPS4% %ROM%" }
        ]),
    )
}

/// A game with this `user` and `launch` (the TS tests' `Pick<Game, 'user' | 'launch'>`).
fn game_of(user: Value, launch: Value) -> Game {
    serde_json::from_value(json!({
        "id": "rom:x",
        "source": "rom",
        "externalId": "x",
        "platformId": "ps4",
        "title": "X",
        "sortTitle": "x",
        "installed": true,
        "launch": launch,
        "tracking": { "mode": "spawned" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": user
    }))
    .expect("a game")
}

fn game(user: Value, scan: Option<&str>) -> Game {
    let mut launch = json!({ "kind": "emulator", "systemId": "ps4", "romPath": "C:\\x" });
    if let Some(scan) = scan {
        launch["emulatorId"] = json!(scan);
    }
    game_of(user, launch)
}

fn preferred(entries: &[(&str, &str)]) -> IndexMap<String, String> {
    entries
        .iter()
        .map(|(system, command)| (system.to_string(), command.to_string()))
        .collect()
}

fn id(command: Option<EmulatorCommand>) -> Option<String> {
    command.map(|command| command.id)
}

fn requested(name: &str) -> EffectiveEmulatorCommandOptions<'static> {
    EffectiveEmulatorCommandOptions {
        requested: Some(name.to_string()),
        on_unknown: None,
    }
}

fn none() -> EffectiveEmulatorCommandOptions<'static> {
    EffectiveEmulatorCommandOptions::default()
}

// findEmulatorCommand

#[test]
fn matches_ids_labels_and_aliases_exactly() {
    let ps4 = ps4();
    assert_eq!(
        id(find_emulator_command(&ps4, Some("shadPS4 (Serial)"))).as_deref(),
        Some("shadps4-serial")
    );
    assert_eq!(
        id(find_emulator_command(&ps4, Some("old-eboot"))).as_deref(),
        Some("shadps4-eboot")
    );
    assert_eq!(find_emulator_command(&ps4, Some("nope")), None);
    assert_eq!(find_emulator_command(&ps4, None), None);
}

// effectiveEmulatorCommand

#[test]
fn resolves_request_game_scan_preferred_then_the_first_command() {
    let ps4 = ps4();
    let preferred = preferred(&[("ps4", "shadps4-serial")]);
    assert_eq!(
        id(effective_emulator_command(
            &ps4,
            &game(json!({}), None),
            None,
            none()
        ))
        .as_deref(),
        Some("shadps4-shortcut")
    );
    assert_eq!(
        id(effective_emulator_command(
            &ps4,
            &game(json!({}), None),
            Some(&preferred),
            none()
        ))
        .as_deref(),
        Some("shadps4-serial")
    );
    assert_eq!(
        id(effective_emulator_command(
            &ps4,
            &game(json!({}), Some("old-eboot")),
            Some(&preferred),
            none()
        ))
        .as_deref(),
        Some("shadps4-eboot")
    );
    assert_eq!(
        id(effective_emulator_command(
            &ps4,
            &game(
                json!({ "emulatorId": "shadps4-shortcut" }),
                Some("old-eboot")
            ),
            Some(&preferred),
            none()
        ))
        .as_deref(),
        Some("shadps4-shortcut")
    );
    assert_eq!(
        id(effective_emulator_command(
            &ps4,
            &game(json!({ "emulatorId": "shadps4-shortcut" }), None),
            Some(&preferred),
            requested("shadPS4 (Serial)")
        ))
        .as_deref(),
        Some("shadps4-serial")
    );
}

#[test]
fn skips_names_that_resolve_to_nothing_and_reports_them() {
    let ps4 = ps4();
    let unknown: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let command = effective_emulator_command(
        &ps4,
        &game(json!({ "emulatorId": "gone" }), Some("also-gone")),
        Some(&preferred(&[("ps4", "old-eboot")])),
        EffectiveEmulatorCommandOptions {
            requested: Some("missing".to_string()),
            on_unknown: Some(Box::new(|name, origin| {
                unknown.lock().push(format!("{origin}:{name}"));
            })),
        },
    );
    assert_eq!(id(command).as_deref(), Some("shadps4-eboot"));
    assert_eq!(
        *unknown.lock(),
        ["request:missing", "game:gone", "scan:also-gone"]
    );
}

#[test]
fn ignores_the_scan_choice_of_a_non_emulator_launch() {
    let exec = game_of(
        json!({}),
        json!({ "kind": "exec", "file": "C:\\g.exe", "args": [] }),
    );
    assert_eq!(
        id(effective_emulator_command(&ps4(), &exec, None, none())).as_deref(),
        Some("shadps4-shortcut")
    );
}

// effectiveEmulatorCommand with archived ROMs

fn psx() -> SystemDefinition {
    system(
        "psx",
        json!([
            {
                "id": "duckstation-standalone",
                "label": "DuckStation (Standalone)",
                "command": "%EMULATOR_DUCKSTATION% -batch %ROM%",
                "noArchives": true
            },
            {
                "id": "beetle-psx",
                "label": "Beetle PSX",
                "command": "%EMULATOR_RETROARCH% -L %CORE_RETROARCH%\\mednafen_psx_libretro.dll %ROM%"
            },
            { "id": "swanstation", "label": "SwanStation", "command": "%EMULATOR_RETROARCH% -L x %ROM%" }
        ]),
    )
}

fn rom(rom_path: &str, user: Value) -> Game {
    game_of(
        user,
        json!({ "kind": "emulator", "systemId": "psx", "romPath": rom_path }),
    )
}

#[test]
fn runs_a_zip_or_7z_through_the_first_retro_arch_command_when_the_default_cannot_open_it() {
    let psx = psx();
    assert_eq!(
        id(effective_emulator_command(
            &psx,
            &rom("D:\\psx\\Game.ZIP", json!({})),
            None,
            none()
        ))
        .as_deref(),
        Some("beetle-psx")
    );
    assert_eq!(
        id(effective_emulator_command(
            &psx,
            &rom("D:\\psx\\Game.7z", json!({})),
            Some(&IndexMap::new()),
            none()
        ))
        .as_deref(),
        Some("beetle-psx")
    );
    assert_eq!(
        id(effective_emulator_command(
            &psx,
            &rom("D:\\psx\\Game.chd", json!({})),
            None,
            none()
        ))
        .as_deref(),
        Some("duckstation-standalone")
    );
}

#[test]
fn treats_the_system_choice_in_settings_like_the_default_for_an_archive() {
    let psx = psx();
    let zip = "D:\\psx\\Game.zip";
    assert_eq!(
        id(effective_emulator_command(
            &psx,
            &rom(zip, json!({})),
            Some(&preferred(&[("psx", "duckstation-standalone")])),
            none()
        ))
        .as_deref(),
        Some("beetle-psx")
    );
    assert_eq!(
        id(effective_emulator_command(
            &psx,
            &rom(zip, json!({})),
            Some(&preferred(&[("psx", "swanstation")])),
            none()
        ))
        .as_deref(),
        Some("swanstation")
    );
    assert_eq!(
        id(effective_emulator_command(
            &psx,
            &rom("D:\\psx\\Game.cue", json!({})),
            Some(&preferred(&[("psx", "duckstation-standalone")])),
            none()
        ))
        .as_deref(),
        Some("duckstation-standalone")
    );
}

#[test]
fn keeps_a_choice_made_for_the_game_or_the_launch_for_an_archive() {
    let psx = psx();
    let zip = "D:\\psx\\Game.zip";
    assert_eq!(
        id(effective_emulator_command(
            &psx,
            &rom(zip, json!({ "emulatorId": "duckstation-standalone" })),
            None,
            none()
        ))
        .as_deref(),
        Some("duckstation-standalone")
    );
    assert_eq!(
        id(effective_emulator_command(
            &psx,
            &rom(zip, json!({})),
            None,
            requested("swanstation")
        ))
        .as_deref(),
        Some("swanstation")
    );
}

#[test]
fn falls_back_to_the_default_when_the_system_has_no_retro_arch_command() {
    let mut only = psx();
    only.emulators.truncate(1);
    assert_eq!(
        id(effective_emulator_command(
            &only,
            &rom("D:\\psx\\Game.zip", json!({})),
            None,
            none()
        ))
        .as_deref(),
        Some("duckstation-standalone")
    );
}
