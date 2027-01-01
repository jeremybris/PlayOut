use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use playout_shared::platforms::SYSTEM_SORT_BASE;
use playout_shared::types::{EmulatorCommand, PlatformKind, SystemDefinition};
use regex::Regex;
use serde_json::Value;

use super::systems::{
    create_system_catalog, emulator_ids_in_command, load_system_catalog, parse_system_catalog,
    platform_icon_for, SystemCatalog, FALLBACK_ICON,
};

/// The workspace's root (the TS repository's root: `resources/` is the original folder).
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn systems_file() -> PathBuf {
    root()
        .join("resources")
        .join("systems")
        .join("systems.json")
}

fn platform_ids() -> Value {
    let file = root()
        .join("resources")
        .join("systems")
        .join("platform-ids.json");
    serde_json::from_str(&std::fs::read_to_string(file).expect("platform-ids.json"))
        .expect("platform-ids.json as JSON")
}

static CATALOG: LazyLock<SystemCatalog> =
    LazyLock::new(|| load_system_catalog(systems_file()).expect("the bundled systems.json"));

fn find(id: &str) -> &'static SystemDefinition {
    CATALOG
        .find_system(id)
        .unwrap_or_else(|| panic!("system {id}"))
}

fn folder_id(folder: &str) -> Option<&'static str> {
    CATALOG
        .find_system_for_folder(folder)
        .map(|s| s.id.as_str())
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| (*v).to_string()).collect()
}

fn error_of<T>(result: anyhow::Result<T>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(err) => err.to_string(),
    }
}

// ---- resources/systems/systems.json ----

#[test]
fn carries_the_es_de_attribution_and_a_non_trivial_number_of_systems() {
    let raw: Value =
        serde_json::from_str(&std::fs::read_to_string(systems_file()).expect("systems.json"))
            .expect("systems.json as JSON");
    let license = raw["_license"].as_str().expect("_license");
    assert!(license.contains("ES-DE"));
    assert!(license.contains("MIT"));
    assert!(license.contains("gitlab.com/es-de/emulationstation-de"));
    let systems = raw["systems"].as_array().expect("systems");
    assert!(systems.len() > 150);
    assert_eq!(CATALOG.systems.len(), systems.len());
}

#[test]
fn gives_every_system_an_id_a_name_extensions_and_at_least_one_command() {
    let id = Regex::new(r"^[a-z0-9-]+$").expect("regex");
    let extension = Regex::new(r"^\.[a-z0-9]*$").expect("regex");
    for system in &CATALOG.systems {
        assert!(id.is_match(&system.id), "id {}", system.id);
        assert!(!system.name.is_empty(), "{} name", system.id);
        assert!(!system.extensions.is_empty(), "{} extensions", system.id);
        for ext in &system.extensions {
            assert!(extension.is_match(ext), "{} extension {ext}", system.id);
        }
        assert!(!system.emulators.is_empty(), "{} emulators", system.id);
        for e in &system.emulators {
            assert!(id.is_match(&e.id), "{} command id {}", system.id, e.id);
            assert!(!e.label.is_empty());
            assert!(!e.command.is_empty());
        }
        assert!(!system.platform_key.is_empty(), "{} platformKey", system.id);
        for ext in system.dir_extensions.as_deref().unwrap_or_default() {
            assert!(
                system.extensions.contains(ext),
                "{} dirExtension {ext}",
                system.id
            );
        }
    }
}

#[test]
fn has_unique_ids_and_aliases_case_insensitively_across_all_systems() {
    let mut seen: HashMap<String, &str> = HashMap::new();
    for system in &CATALOG.systems {
        let names =
            std::iter::once(&system.id).chain(system.aliases.as_deref().unwrap_or_default().iter());
        for name in names {
            let key = name.to_lowercase();
            assert!(
                !seen.contains_key(&key),
                "{name} already used by {:?}",
                seen.get(&key)
            );
            seen.insert(key, &system.id);
        }
    }
}

#[test]
fn uses_platform_keys_that_platform_ids_json_knows() {
    let platform_ids = platform_ids();
    let known = platform_ids.as_object().expect("an object");
    let unknown: Vec<String> = CATALOG
        .systems
        .iter()
        .filter(|s| !known.contains_key(&s.platform_key))
        .map(|s| format!("{} -> {}", s.id, s.platform_key))
        .collect();
    assert_eq!(unknown, Vec::<String>::new());
}

#[test]
fn fills_manufacturer_and_release_year_for_the_best_known_systems() {
    let expectations: &[(&str, &str, i64)] = &[
        ("nes", "Nintendo", 1985),
        ("snes", "Nintendo", 1991),
        ("n64", "Nintendo", 1996),
        ("gc", "Nintendo", 2001),
        ("switch", "Nintendo", 2017),
        ("switch2", "Nintendo", 2025),
        ("psx", "Sony", 1994),
        ("ps2", "Sony", 2000),
        ("ps5", "Sony", 2020),
        ("psp", "Sony", 2004),
        ("megadrive", "Sega", 1988),
        ("genesis", "Sega", 1989),
        ("dreamcast", "Sega", 1998),
        ("xbox", "Microsoft", 2001),
        ("atari2600", "Atari", 1977),
        ("c64", "Commodore", 1982),
        ("pcengine", "NEC", 1987),
        ("neogeo", "SNK", 1990),
    ];
    for (id, manufacturer, year) in expectations {
        let system = CATALOG.find_system(id);
        assert!(system.is_some(), "{id}");
        let system = system.expect("the system");
        assert_eq!(system.manufacturer.as_deref(), Some(*manufacturer), "{id}");
        assert_eq!(system.release_year, Some(*year), "{id}");
    }
    let with_manufacturer = CATALOG
        .systems
        .iter()
        .filter(|s| s.manufacturer.as_deref().is_some_and(|m| !m.is_empty()))
        .count();
    assert!(with_manufacturer > 150);
}

fn index_of(id: &str) -> usize {
    CATALOG
        .systems
        .iter()
        .position(|s| s.id == id)
        .unwrap_or_else(|| panic!("system {id}"))
}

fn command_ids(system: &SystemDefinition) -> Vec<&str> {
    system.emulators.iter().map(|e| e.id.as_str()).collect()
}

#[test]
fn adds_nintendo_switch_2_next_to_the_switch_with_its_dump_formats_and_no_emulator_but_shortcuts() {
    assert_eq!(index_of("switch2"), index_of("switch") + 1);
    let switch2 = find("switch2");
    assert_eq!(switch2.name, "Nintendo Switch 2");
    assert_eq!(
        switch2.extensions,
        strings(&[".lnk", ".nup", ".nx", ".nsp", ".xci"])
    );
    assert_eq!(switch2.platform_key, "switch2");
    assert_eq!(switch2.manufacturer.as_deref(), Some("Nintendo"));
    assert_eq!(switch2.release_year, Some(2025));
    assert_eq!(command_ids(switch2), vec!["shortcut"]);
    for folder in ["switch2", "Switch 2", "switch-2", "NintendoSwitch2"] {
        assert_eq!(folder_id(folder), Some("switch2"), "{folder}");
    }
    assert_eq!(folder_id("switch"), Some("switch"));
    let ids = platform_ids();
    assert_eq!(ids["switch2"]["igdb"], 508);
    assert_eq!(ids["switch2"]["screenscraper"], 296);
    assert_eq!(ids["switch2"]["thegamesdb"], 5021);
}

#[test]
fn adds_sony_playstation_5_next_to_the_ps4_with_its_dump_formats_and_no_emulator_but_shortcuts() {
    assert_eq!(index_of("ps5"), index_of("ps4") + 1);
    let ps5 = find("ps5");
    assert_eq!(ps5.name, "Sony PlayStation 5");
    assert_eq!(
        ps5.extensions,
        strings(&[".lnk", ".ffpkg", ".ffpfs", ".ffpfsc", ".exfat", ".pkg"])
    );
    assert_eq!(ps5.platform_key, "ps5");
    assert_eq!(ps5.manufacturer.as_deref(), Some("Sony"));
    assert_eq!(ps5.release_year, Some(2020));
    assert_eq!(command_ids(ps5), vec!["shortcut"]);
    for folder in [
        "ps5",
        "PS5",
        "PlayStation 5",
        "playstation5",
        "playstation-5",
    ] {
        assert_eq!(folder_id(folder), Some("ps5"), "{folder}");
    }
    assert_eq!(folder_id("ps4"), Some("ps4"));
    let ids = platform_ids();
    assert_eq!(ids["ps5"]["igdb"], 167);
    assert_eq!(ids["ps5"]["screenscraper"], 284);
    assert_eq!(ids["ps5"]["thegamesdb"], 4980);
}

#[test]
fn treats_directories_as_games_where_es_de_conventions_say_so() {
    // RPCS3 boots CHD images too, which ES-DE does not list. One is a file, never a folder.
    assert!(find("ps3").extensions.contains(&".chd".to_string()));
    assert_eq!(
        find("ps3").dir_extensions,
        Some(strings(&[".ps3", ".ps3dir"]))
    );
    assert_eq!(
        find("scummvm").dir_extensions,
        Some(strings(&[".scummvm", ".svm"]))
    );
    assert!(find("psx")
        .dir_extensions
        .as_deref()
        .unwrap_or_default()
        .contains(&".m3u".to_string()));
    assert_eq!(find("snes").dir_extensions, None);
}

#[test]
fn keeps_every_es_de_command_of_a_system_in_es_de_order_with_slugged_ids() {
    let snes = find("snes");
    assert_eq!(
        snes.emulators[0],
        EmulatorCommand {
            id: "snes9x-current".into(),
            label: "Snes9x - Current (RetroArch)".into(),
            esde_label: Some("Snes9x - Current".into()),
            command: "%EMULATOR_RETROARCH% -L %CORE_RETROARCH%\\snes9x_libretro.dll %ROM%".into(),
            aliases: None,
            no_archives: None,
        }
    );
    assert!(command_ids(snes).contains(&"bsnes-standalone"));
    assert!(find("gc")
        .emulators
        .iter()
        .any(|e| e.command.contains("%EMULATOR_DOLPHIN%")));
}

#[test]
fn puts_playouts_default_emulator_first_for_the_systems_it_chose_one_for() {
    let defaults: &[(&str, &str)] = &[
        ("ps3", "RPCS3"),
        ("ps2", "PCSX2"),
        ("psx", "DuckStation"),
        ("gba", "mGBA"),
        ("switch", "Ryujinx"),
        ("gbc", "Gambatte (RetroArch)"),
        ("gc", "Dolphin"),
        ("wii", "Dolphin"),
        ("n3ds", "Azahar"),
        ("psp", "PPSSPP"),
        ("nds", "melonDS DS (RetroArch)"),
        ("snes", "Snes9x - Current (RetroArch)"),
    ];
    for (id, label) in defaults {
        let system = find(id);
        assert_eq!(system.emulators[0].label, *label, "{id}");
        // Moving the default keeps every other command, once.
        let unique: HashSet<&str> = command_ids(system).into_iter().collect();
        assert_eq!(unique.len(), system.emulators.len(), "{id}");
    }
    // The RetroArch cores the standalone defaults replaced are still there to choose.
    assert!(command_ids(find("psx")).contains(&"beetle-psx"));
    assert_eq!(find("ps2").emulators[1].id, "pcee2");
    // Standalone defaults that cannot open .zip / .7z are marked where the system accepts archives.
    let mut marked: Vec<String> = CATALOG
        .systems
        .iter()
        .flat_map(|s| {
            s.emulators
                .iter()
                .filter(|e| e.no_archives == Some(true))
                .map(move |e| format!("{}:{}", s.id, e.id))
        })
        .collect();
    marked.sort();
    assert_eq!(
        marked,
        vec![
            "gc:dolphin-standalone",
            "n3ds:azahar-standalone",
            "psp:ppsspp-standalone",
            "psx:duckstation-standalone",
            "wii:dolphin-standalone",
        ]
    );
}

// ---- system catalog lookups ----

#[test]
fn matches_folder_names_by_id_or_alias_case_insensitively() {
    assert_eq!(folder_id("snes"), Some("snes"));
    assert_eq!(folder_id("SNES"), Some("snes"));
    assert_eq!(folder_id("  Super-Nintendo "), Some("snes"));
    assert_eq!(folder_id("PS1"), Some("psx"));
    assert_eq!(folder_id("PlayStation"), Some("psx"));
    assert_eq!(folder_id("GameCube"), Some("gc"));
    assert_eq!(folder_id("ngc"), Some("gc"));
    assert_eq!(folder_id("TurboGrafx16"), Some("pcengine"));
    assert_eq!(folder_id("tg16"), Some("tg16"));
    assert_eq!(folder_id("sfc"), Some("sfc"));
    assert_eq!(folder_id("famicom"), Some("famicom"));
    assert_eq!(folder_id("finalburnneo"), Some("fbneo"));
    assert_eq!(folder_id("MAME"), Some("mame"));
    assert_eq!(folder_id("nintendo64"), Some("n64"));
    assert_eq!(folder_id("mega-drive"), Some("megadrive"));
    assert_eq!(folder_id("whatever"), None);
}

#[test]
fn finds_systems_by_id_case_insensitively() {
    assert_eq!(
        CATALOG.find_system("psx").map(|s| s.name.as_str()),
        Some("Sony PlayStation")
    );
    assert_eq!(
        CATALOG.find_system("PSX").map(|s| s.id.as_str()),
        Some("psx")
    );
    assert!(CATALOG.find_system("nope").is_none());
}

#[test]
fn builds_platform_rows_ordered_by_catalog_position_with_manufacturer_icons() {
    let platforms = CATALOG.platforms_for_systems(&strings(&["psx", "snes", "nes", "nonexistent"]));
    assert_eq!(
        platforms.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
        vec!["nes", "psx", "snes"]
    );
    for platform in &platforms {
        assert_eq!(platform.kind, PlatformKind::System);
        let index = index_of(&platform.id);
        assert_eq!(platform.sort_order, SYSTEM_SORT_BASE + index as i64);
    }
    let psx = platforms.iter().find(|p| p.id == "psx").expect("psx");
    assert_eq!(psx.name, "Sony PlayStation");
    assert_eq!(psx.short_name.as_deref(), Some("PS1"));
    assert_eq!(psx.manufacturer.as_deref(), Some("Sony"));
    assert_eq!(psx.release_year, Some(1994));
    assert_eq!(psx.icon, "playstation");
    let snes = platforms.iter().find(|p| p.id == "snes").expect("snes");
    assert_eq!(snes.icon, FALLBACK_ICON);
    assert_eq!(snes.short_name.as_deref(), Some("SNES"));
}

// NOT-PORTED: the first half of this test checked every icon slug against the simple-icons npm package installed in
// node_modules (one .svg per slug), which this workspace does not have; see notes/not-ported/core_emulation_5.md.
#[test]
fn only_uses_simple_icons_slugs_that_exist_in_the_installed_package() {
    assert_eq!(platform_icon_for(find("megadrive")), "sega");
    assert_eq!(platform_icon_for(find("atari2600")), "atari");
    assert_eq!(platform_icon_for(find("c64")), "commodore");
    assert_eq!(platform_icon_for(find("ps2")), "playstation2");
}

#[test]
fn lists_the_emulator_x_ids_a_system_refers_to() {
    assert_eq!(
        emulator_ids_in_command("%EMULATOR_RETROARCH% -L %CORE_RETROARCH%\\x.dll %ROM%"),
        vec!["RETROARCH"]
    );
    assert_eq!(
        emulator_ids_in_command("%HIDEWINDOW% %EMULATOR_OS-SHELL% /C %ROM%"),
        vec!["OS-SHELL"]
    );
    assert_eq!(
        emulator_ids_in_command("PLACEHOLDER %ROM%"),
        Vec::<String>::new()
    );
    let ids = CATALOG.emulator_ids_for(find("gc"));
    assert!(ids.contains(&"RETROARCH".to_string()));
    assert!(ids.contains(&"DOLPHIN".to_string()));
    let unique: HashSet<&String> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len());
}

// ---- parseSystemCatalog ----

fn minimal() -> Vec<SystemDefinition> {
    vec![SystemDefinition {
        id: "snes".into(),
        name: "SNES".into(),
        aliases: None,
        extensions: vec![".sfc".into()],
        platform_key: "snes".into(),
        manufacturer: None,
        release_year: None,
        emulators: vec![EmulatorCommand {
            id: "a".into(),
            label: "A".into(),
            esde_label: None,
            command: "a %ROM%".into(),
            aliases: None,
            no_archives: None,
        }],
        dir_extensions: None,
    }]
}

fn json(systems: &[SystemDefinition]) -> String {
    serde_json::to_string(systems).expect("JSON")
}

#[test]
fn accepts_a_bare_array_and_the_license_systems_wrapper() {
    assert_eq!(
        parse_system_catalog(&json(&minimal()), None)
            .expect("the catalog")
            .systems
            .len(),
        1
    );
    let wrapped = serde_json::json!({ "_license": "x", "systems": minimal() }).to_string();
    assert_eq!(
        parse_system_catalog(&wrapped, None)
            .expect("the catalog")
            .systems
            .len(),
        1
    );
}

#[test]
fn throws_a_clear_error_for_malformed_content() {
    let error = error_of(parse_system_catalog("{ not json", Some("x.json")));
    assert!(error.contains("x.json is not valid JSON"), "{error}");
    let error = error_of(parse_system_catalog("[]", Some("x.json")));
    assert!(error.contains("contains no systems"), "{error}");
    let mut no_command = minimal();
    no_command[0].emulators = Vec::new();
    let error = error_of(parse_system_catalog(&json(&no_command), Some("x.json")));
    assert!(
        error.contains("x.json is malformed: 0.emulators"),
        "{error}"
    );
    let mut duplicate = minimal();
    duplicate.push(SystemDefinition {
        id: "SNES".into(),
        ..minimal().remove(0)
    });
    let error = error_of(parse_system_catalog(&json(&duplicate), None));
    assert!(
        error.contains("id 'SNES' of system SNES collides"),
        "{error}"
    );
    let mut alias_clash = minimal();
    alias_clash.push(SystemDefinition {
        id: "sfc".into(),
        aliases: Some(vec!["Snes".into()]),
        ..minimal().remove(0)
    });
    let error = error_of(parse_system_catalog(&json(&alias_clash), None));
    assert!(error.contains("alias 'Snes'"), "{error}");
}

#[test]
fn throws_when_the_file_cannot_be_read() {
    let error = error_of(load_system_catalog(
        root()
            .join("resources")
            .join("systems")
            .join("does-not-exist.json"),
    ));
    assert!(
        error.contains("Cannot read the system definitions"),
        "{error}"
    );
}

#[test]
fn never_lets_an_alias_shadow_a_real_system_id() {
    let systems = vec![
        SystemDefinition {
            id: "a".into(),
            aliases: Some(vec!["b".into()]),
            ..minimal().remove(0)
        },
        SystemDefinition {
            id: "b".into(),
            ..minimal().remove(0)
        },
    ];
    let cat = create_system_catalog(systems);
    assert_eq!(
        cat.find_system_for_folder("b").map(|s| s.id.as_str()),
        Some("b")
    );
}

// ---- emulator names ----

#[test]
fn calls_retroarch_cores_retroarch_and_standalone_emulators_by_their_own_name() {
    let catalog = load_system_catalog(systems_file()).expect("the bundled systems.json");
    let ps2 = catalog.find_system("ps2").expect("ps2");
    let labels: Vec<&str> = ps2.emulators.iter().map(|e| e.label.as_str()).collect();
    assert!(labels.contains(&"PCSX2"));
    assert!(labels.contains(&"PCSX2 (RetroArch)"));
    assert!(!labels.iter().any(|l| l.contains("(Standalone)")));
    let ra = ps2
        .emulators
        .iter()
        .find(|e| e.label == "PCSX2 (RetroArch)")
        .expect("the RetroArch core");
    assert_eq!(ra.esde_label.as_deref(), Some("PCSX2"));
    assert_eq!(
        ps2.emulators
            .iter()
            .find(|e| e.label == "PCSX2")
            .expect("the standalone emulator")
            .esde_label
            .as_deref(),
        Some("PCSX2 (Standalone)")
    );
}

#[test]
fn leaves_no_two_commands_of_a_system_with_the_same_name() {
    let catalog = load_system_catalog(systems_file()).expect("the bundled systems.json");
    for system in &catalog.systems {
        let labels: Vec<String> = system
            .emulators
            .iter()
            .map(|e| e.label.to_lowercase())
            .collect();
        let unique: HashSet<&String> = labels.iter().collect();
        assert_eq!(unique.len(), labels.len(), "{}", system.id);
    }
}
