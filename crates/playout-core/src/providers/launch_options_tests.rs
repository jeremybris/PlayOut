// Port of src/main/providers/launch-options.test.ts.
//
// Launch options from the stores and the folder scan: GOG `.info` tasks, Xbox applications with MicrosoftGame.config,
// a PC game's other programs (shared launch_options; ARCHITECTURE.md §4.3).
//
// PORT-NOTE: the tests that compare `C:\...` paths are Windows-only (`#[cfg(windows)]`): the TS tests held on
// Windows only as well (they join and resolve Windows paths with the platform's `path`).

use std::sync::Arc;

use playout_shared::types::{Game, LaunchOption, LaunchOptionSource, LaunchSpec};
use serde_json::{json, Value};

use super::gog::{
    gog_games_from_registry, gog_launch_options, parse_gog_info, read_gog_info, GogLaunchContext,
    GogScanContext,
};
use super::manual::{
    create_manual_provider, scan_launch_options, too_broad_to_search, ExeCandidate,
    ManualProviderDeps, MAX_SCAN_OPTIONS,
};
use super::xbox::{
    build_scanned_game, build_scanned_game_with_options, parse_microsoft_game_config,
    xbox_launch_options, AppxPackageRecord,
};
use crate::host::testing::TempDir;
use crate::logger::Logger;
use crate::system::registry::RegistryKey;

const NV_INFO: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/providers/__fixtures__/launch-options/goggame-1454587428.info"
));
const MCC_CONFIG: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/providers/__fixtures__/launch-options/MicrosoftGame.mcc.config"
));
const NV_DIR: &str = "C:\\GOG Games\\Fallout New Vegas";

fn quiet() -> Logger {
    Logger::silent()
}

/// `join(NV_DIR, name)`.
#[cfg(windows)]
fn in_nv_dir(name: &str) -> String {
    format!("{NV_DIR}\\{name}")
}

fn names(options: &[LaunchOption]) -> Vec<&str> {
    options.iter().map(|o| o.name.as_str()).collect()
}

/// `/^<prefix>:[0-9a-f]{10}$/`.
fn is_hash_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix(':'))
        .is_some_and(|hash| {
            hash.len() == 10
                && hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

// describe('GOG .info tasks')

#[test]
fn reads_play_and_support_tasks_bad_json_is_null() {
    let info = parse_gog_info(NV_INFO).expect("the info file");
    assert_eq!(info.play_tasks.len(), 5);
    assert!(info.play_tasks[0].is_primary);
    assert_eq!(info.play_tasks[0].category.as_deref(), Some("launcher"));
    assert_eq!(
        info.play_tasks[0].path.as_deref(),
        Some("FalloutNVLauncher.exe")
    );
    assert_eq!(info.support_tasks[0].name.as_deref(), Some("G.E.C.K."));
    assert_eq!(info.support_tasks[0].arguments.as_deref(), Some("-editor"));
    assert_eq!(parse_gog_info("{ nope"), None);
    assert_eq!(parse_gog_info("[]"), None);
}

#[cfg(windows)]
#[test]
fn with_galaxy_the_default_stays_galaxy_named_by_the_primary_task_the_game_exe_is_a_play_option() {
    let context = GogLaunchContext {
        galaxy: true,
        registry_launch: LaunchSpec::Exec {
            file: "C:\\GOG Galaxy\\GalaxyClient.exe".to_string(),
            args: vec!["/command=runGame".to_string()],
            cwd: Some("C:\\GOG Galaxy".to_string()),
        },
        arch64: Some(true),
    };
    let info = parse_gog_info(NV_INFO).expect("the info file");
    let found = gog_launch_options(&info, NV_DIR, &context);
    assert_eq!(found.launch_name.as_deref(), Some("Fallout: New Vegas"));
    assert_eq!(
        found
            .options
            .iter()
            .map(|o| (o.name.as_str(), o.is_play))
            .collect::<Vec<_>>(),
        vec![
            ("Fallout: New Vegas (game only)", true),
            ("G.E.C.K.", false)
        ]
    );
    assert_eq!(found.options[0].source, LaunchOptionSource::Store);
    assert_eq!(
        found.options[0].spec,
        LaunchSpec::Exec {
            file: in_nv_dir("FalloutNV.exe"),
            args: Vec::new(),
            cwd: Some(NV_DIR.to_string()),
        }
    );
    assert_eq!(found.options[0].exe_path, Some(in_nv_dir("FalloutNV.exe")));
    assert!(matches!(
        &found.options[1].spec,
        LaunchSpec::Exec { args, .. } if *args == vec!["-editor".to_string()]
    ));
    // No document, no link, no path leaving the folder.
    assert!(!found.options.iter().any(|o| {
        let name = o.name.to_lowercase();
        name.contains("manual") || name.contains("evil") || name.contains("support")
    }));
    for o in &found.options {
        assert!(is_hash_id(&o.id, "gog"), "{}", o.id);
    }
    // The ids do not change from one scan to the next.
    let again = gog_launch_options(
        &parse_gog_info(NV_INFO).expect("the info file"),
        NV_DIR,
        &context,
    );
    assert_eq!(
        again.options.iter().map(|o| &o.id).collect::<Vec<_>>(),
        found.options.iter().map(|o| &o.id).collect::<Vec<_>>()
    );
}

#[cfg(windows)]
#[test]
fn without_galaxy_the_registry_exe_the_launcher_is_not_listed_twice_the_game_exe_remains() {
    let found = gog_launch_options(
        &parse_gog_info(NV_INFO).expect("the info file"),
        NV_DIR,
        &GogLaunchContext {
            galaxy: false,
            registry_launch: LaunchSpec::Exec {
                file: in_nv_dir("FalloutNVLauncher.exe"),
                args: Vec::new(),
                cwd: Some(NV_DIR.to_string()),
            },
            arch64: Some(true),
        },
    );
    assert_eq!(
        names(&found.options),
        vec!["Fallout: New Vegas (game only)", "G.E.C.K."]
    );
}

#[test]
fn drops_a_32_bit_task_when_a_64_bit_one_of_the_same_kind_exists() {
    let text = json!({
        "playTasks": [
            {
                "isPrimary": true,
                "category": "game",
                "name": "Game",
                "path": "x64\\game.exe",
                "type": "FileTask",
                "osBitness": ["64"]
            },
            {
                "category": "game",
                "name": "Game 32",
                "path": "x86\\game.exe",
                "type": "FileTask",
                "osBitness": ["32"]
            },
            { "category": "tool", "name": "Settings", "path": "settings.exe", "type": "FileTask" }
        ]
    })
    .to_string();
    let info = parse_gog_info(&text).expect("the info");
    let found = gog_launch_options(
        &info,
        NV_DIR,
        &GogLaunchContext {
            galaxy: true,
            registry_launch: LaunchSpec::Uri {
                uri: "x".to_string(),
            },
            arch64: Some(true),
        },
    );
    assert_eq!(names(&found.options), vec!["Settings"]);
}

// describe('scan with the .info file')

#[cfg(windows)]
#[tokio::test]
async fn fills_launch_options_and_launch_name_on_the_scanned_game_and_reads_the_file_again_only_when_it_changed(
) {
    let dir = TempDir::new("gog-options");
    for f in ["FalloutNVLauncher.exe", "FalloutNV.exe", "GECK.exe"] {
        std::fs::write(dir.path().join(f), "x").expect("a file");
    }
    let path = dir.path().join("goggame-1454587428.info");
    std::fs::write(&path, NV_INFO).expect("a file");

    let games: RegistryKey = serde_json::from_value(json!({
        "name": "HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\GOG.com\\Games",
        "leaf": "Games",
        "values": {},
        "subkeys": [
            {
                "name": "HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\GOG.com\\Games\\1454587428",
                "leaf": "1454587428",
                "values": {
                    "gameName": "Fallout: New Vegas",
                    "path": dir.path().to_string_lossy(),
                    "exe": dir.path().join("FalloutNVLauncher.exe").to_string_lossy()
                },
                "subkeys": []
            }
        ]
    }))
    .expect("a registry key");
    let found = gog_games_from_registry(
        &games,
        None,
        &GogScanContext {
            log: quiet(),
            progress: None,
        },
    )
    .await;
    let game = found.first().expect("a game");
    assert_eq!(game.launch_name.as_deref(), Some("Fallout: New Vegas"));
    assert_eq!(
        names(game.launch_options.as_deref().expect("launch options")),
        vec!["Fallout: New Vegas (game only)", "G.E.C.K."]
    );
    let first = read_gog_info(&path).await.expect("the info");
    assert!(Arc::ptr_eq(
        &read_gog_info(&path).await.expect("the info"),
        &first
    ));
    std::fs::write(&path, format!("{NV_INFO} ")).expect("a file");
    let later = std::time::SystemTime::now() + std::time::Duration::from_millis(5000);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .and_then(|file| file.set_modified(later))
        .expect("a later time");
    assert!(!Arc::ptr_eq(
        &read_gog_info(&path).await.expect("the info"),
        &first
    ));
}

// describe('Xbox applications')

/// Halo: MCC's package record, with `patch` applied to its JSON form (`{ ...MCC, ... }`).
fn mcc_with(patch: impl FnOnce(&mut serde_json::Map<String, Value>)) -> AppxPackageRecord {
    let mut record = json!({
        "name": "Microsoft.Chelan",
        "packageFamilyName": "Microsoft.Chelan_8wekyb3d8bbwe",
        "packageFullName": "Microsoft.Chelan_1.3528.0.0_x64__8wekyb3d8bbwe",
        "publisher": "CN=Microsoft Corporation",
        "installLocation": "C:\\Program Files\\WindowsApps\\Microsoft.Chelan_1.3528.0.0_x64__8wekyb3d8bbwe",
        "realInstallLocation": "C:\\XboxGames\\Halo- The Master Chief Collection\\Content",
        "signatureKind": "Store",
        "hasGameConfig": true,
        "displayName": "Halo: The Master Chief Collection",
        "appId": "Game",
        "protocols": ["ms-xbl-5a3f2b7c"],
        "apps": [
            { "id": "Game", "displayName": null, "executable": "mcclauncher.exe" },
            {
                "id": "NoAntiCheat",
                "displayName": "Halo: MCC (Anti-Cheat Disabled)",
                "executable": "MCC\\Binaries\\Win64\\MCC-Win64-Shipping.exe"
            }
        ]
    });
    if let Some(record) = record.as_object_mut() {
        patch(record);
    }
    serde_json::from_value(record).expect("a package record")
}

fn mcc() -> AppxPackageRecord {
    mcc_with(|_| {})
}

#[test]
fn reads_every_executable_of_microsoft_game_config() {
    let config = parse_microsoft_game_config(MCC_CONFIG).expect("the config");
    assert_eq!(
        config
            .executables
            .iter()
            .map(|e| e.id.as_str())
            .collect::<Vec<_>>(),
        vec!["Game", "NoAntiCheat", "Unlisted"]
    );
    assert_eq!(
        config.executables[1].name,
        "MCC\\Binaries\\Win64\\MCC-Win64-Shipping.exe"
    );
    assert_eq!(
        config.executables[1].override_display_name.as_deref(),
        Some("Halo: MCC (Anti-Cheat Disabled)")
    );
    assert_eq!(
        config.display_name.as_deref(),
        Some("Halo: The Master Chief Collection")
    );
    assert_eq!(parse_microsoft_game_config("<nope"), None);
}

#[test]
fn makes_every_further_application_a_launch_option_config_executables_without_one_are_left_out() {
    let config = parse_microsoft_game_config(MCC_CONFIG);
    let found = xbox_launch_options(&mcc(), config.as_ref());
    assert_eq!(
        found.launch_name.as_deref(),
        Some("Halo: The Master Chief Collection")
    );
    assert_eq!(
        found.options,
        vec![LaunchOption {
            id: "xbox:NoAntiCheat".to_string(),
            name: "Halo: MCC (Anti-Cheat Disabled)".to_string(),
            spec: LaunchSpec::Uwp {
                aumid: "Microsoft.Chelan_8wekyb3d8bbwe!NoAntiCheat".to_string(),
            },
            is_play: true,
            source: LaunchOptionSource::Store,
            exe_path: Some(
                "C:\\XboxGames\\Halo- The Master Chief Collection\\Content\\MCC\\Binaries\\Win64\\MCC-Win64-Shipping.exe"
                    .to_string()
            ),
            suggested: None,
        }]
    );
    let game = build_scanned_game_with_options(&mut mcc(), None, config.as_ref());
    assert_eq!(
        game.launch,
        LaunchSpec::Uwp {
            aumid: "Microsoft.Chelan_8wekyb3d8bbwe!Game".to_string()
        }
    );
    assert_eq!(game.launch_options.as_ref().map(Vec::len), Some(1));
}

#[test]
fn keeps_the_default_record_app_id_out_of_the_options_when_the_first_application_is_unlisted() {
    // Manifest: Helper (AppListEntry none), Game, GameNoAC: Play starts Helper; Game and GameNoAC are options.
    let patch = |app_id: &'static str| {
        move |record: &mut serde_json::Map<String, Value>| {
            record.insert("appId".to_string(), json!(app_id));
            record.insert("appDisplayName".to_string(), json!("Helper"));
            record.insert(
                "apps".to_string(),
                json!([
                    { "id": "Game", "displayName": "Game", "executable": "game.exe" },
                    { "id": "GameNoAC", "displayName": "GameNoAC", "executable": "game-noac.exe" }
                ]),
            );
        }
    };
    let found = xbox_launch_options(&mcc_with(patch("Helper")), None);
    assert_eq!(found.launch_name.as_deref(), Some("Helper"));
    assert_eq!(
        found
            .options
            .iter()
            .map(|o| o.id.as_str())
            .collect::<Vec<_>>(),
        vec!["xbox:Game", "xbox:GameNoAC"]
    );
    // The listed default is still left out.
    let listed = xbox_launch_options(&mcc_with(patch("Game")), None);
    assert_eq!(listed.launch_name.as_deref(), Some("Game"));
    assert_eq!(
        listed
            .options
            .iter()
            .map(|o| o.id.as_str())
            .collect::<Vec<_>>(),
        vec!["xbox:GameNoAC"]
    );
}

#[test]
fn gives_a_one_application_package_no_options_and_a_record_without_apps_no_fields_at_all() {
    let mut single = mcc_with(|record| {
        record.insert(
            "apps".to_string(),
            json!([{ "id": "Game", "displayName": null, "executable": "mcclauncher.exe" }]),
        );
    });
    let game = build_scanned_game_with_options(&mut single, None, None);
    assert_eq!(game.launch_options, Some(Vec::new()));
    assert_eq!(game.launch_name.as_deref(), Some(""));
    let mut old = mcc_with(|record| {
        record.remove("apps");
    });
    let plain = build_scanned_game(&old, None);
    assert_eq!(build_scanned_game_with_options(&mut old, None, None), plain);
}

// describe('PC game folder programs')

fn candidate(relative_path: &str, size: u64) -> ExeCandidate {
    let name = relative_path.rsplit('\\').next().unwrap_or(relative_path);
    ExeCandidate {
        path: format!("C:\\Games\\Fallout New Vegas\\{relative_path}"),
        relative_path: relative_path.to_string(),
        name: name.to_string(),
        size,
        depth: relative_path.split('\\').count() - 1,
    }
}

#[cfg(windows)]
#[test]
fn keeps_the_other_ranked_programs_as_suggestions_never_anti_cheat_ones() {
    let all = vec![
        candidate("FalloutNV.exe", 15_000_000),
        candidate("FalloutNVLauncher.exe", 4_000_000),
        candidate("EasyAntiCheat_Setup.exe", 900_000),
    ];
    let options = scan_launch_options("Fallout New Vegas", &all, &all[0].path);
    assert_eq!(options.len(), 1);
    assert!(is_hash_id(&options[0].id, "scan"), "{}", options[0].id);
    assert_eq!(
        options[0],
        LaunchOption {
            id: options[0].id.clone(),
            name: "FalloutNVLauncher".to_string(),
            spec: LaunchSpec::Exec {
                file: "C:\\Games\\Fallout New Vegas\\FalloutNVLauncher.exe".to_string(),
                args: Vec::new(),
                cwd: Some("C:\\Games\\Fallout New Vegas".to_string()),
            },
            is_play: true,
            source: LaunchOptionSource::Scan,
            exe_path: None,
            suggested: Some(true),
        }
    );
    assert_eq!(
        scan_launch_options("Fallout New Vegas", &all, &all[0].path)[0].id,
        options[0].id
    );
}

#[test]
fn keeps_at_most_a_few() {
    let many: Vec<ExeCandidate> = (0..12)
        .map(|i| candidate(&format!("tool{i}.exe"), 1000))
        .collect();
    assert_eq!(
        scan_launch_options("X", &many, &many[0].path).len(),
        MAX_SCAN_OPTIONS
    );
}

/// A library game with `installDir` and an exec `launch`, the fields `findPrograms` reads.
fn game_in(install_dir: &str, file: &str) -> Game {
    serde_json::from_value(json!({
        "id": "manual:x",
        "source": "manual",
        "externalId": "x",
        "platformId": "pc",
        "title": "",
        "sortTitle": "",
        "installed": true,
        "installDir": install_dir,
        "launch": { "kind": "exec", "file": file, "args": [] },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    }))
    .expect("a game")
}

#[cfg(windows)]
#[tokio::test]
async fn refuses_to_search_a_drive_root_or_the_profile() {
    assert!(too_broad_to_search("C:\\"));
    let profile = std::env::var("USERPROFILE")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var("HOME").ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "/".to_string());
    assert!(too_broad_to_search(&profile));
    assert!(!too_broad_to_search("C:\\Games\\Fallout New Vegas"));
    let provider = create_manual_provider(ManualProviderDeps {
        library: Arc::new(Vec::<Game>::new),
        log: quiet(),
        icon_dir: None,
    });
    let root = if cfg!(windows) { "C:\\" } else { "/" };
    let file = std::path::Path::new(root).join("a.exe");
    assert!(provider
        .find_programs(&game_in(root, &file.to_string_lossy()))
        .await
        .is_err());
}
