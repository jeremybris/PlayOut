// Port of src/main/emulation/index.test.ts

use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{Game, LaunchErrorKind, PlatformKind, Settings};
use serde_json::{json, Value};

use super::{create_emulation_service, EmulationServiceDeps, EmulationServiceWithCache};
use crate::host::host;
use crate::host::testing::TempDir;
use crate::logger::Logger;
use crate::providers::types::ScanContext;
use crate::store::settings_store::SettingsStore;

fn resources() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("resources")
        .join("systems")
}

/// Where the launch commands and find rules of this platform are, below a resources folder (index.ts: Linux has
/// its own).
fn platform_dir(resources: &Path) -> PathBuf {
    if cfg!(target_os = "linux") {
        resources.join("linux")
    } else {
        resources.to_path_buf()
    }
}

/// A settings store holding `settings` (the TS faked the store's get and onChange). Its file is in `dir` and is
/// never loaded.
fn settings_store(dir: &Path, settings: Option<Settings>) -> Arc<SettingsStore> {
    let store = SettingsStore::new(dir.join(format!(
        "settings-{}.json",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    )));
    if let Some(settings) = settings {
        store.mutate(|current| *current = settings);
    }
    Arc::new(store)
}

fn service_at(dir: &Path, resources_dir: &Path) -> anyhow::Result<EmulationServiceWithCache> {
    create_emulation_service(EmulationServiceDeps {
        settings: settings_store(dir, None),
        resources_dir: resources_dir.to_path_buf(),
        log: Logger::silent(),
        managed: None,
    })
}

fn service(dir: &Path) -> EmulationServiceWithCache {
    service_at(dir, &resources()).expect("the bundled data loads")
}

fn error_of(result: anyhow::Result<EmulationServiceWithCache>) -> String {
    match result {
        Ok(_) => panic!("the service was created"),
        Err(err) => err.to_string(),
    }
}

// --- createEmulationService ------------------------------------------------------------------------------------

#[tokio::test]
async fn loads_the_bundled_data_and_exposes_the_catalog() {
    let dir = TempDir::new("playout-emulation-");
    let service = service(dir.path());
    assert!(service.systems().len() > 150);
    assert!(service
        .find_system("snes")
        .is_some_and(|s| s.name.contains("SNES")));
    assert_eq!(
        service.find_system_for_folder("GameCube").map(|s| s.id),
        Some("gc".to_string())
    );
    let platforms = service.platforms_for_systems(&["snes".to_string(), "psx".to_string()]);
    assert_eq!(
        platforms.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
        vec!["psx", "snes"]
    );
    assert!(platforms.iter().all(|p| p.kind == PlatformKind::System));
}

#[tokio::test]
async fn throws_a_clear_error_when_the_data_files_are_missing_or_malformed() {
    let dir = TempDir::new("playout-emulation-");
    let broken = dir.path().join("broken");
    let broken_platform = platform_dir(&broken);
    let bundled = platform_dir(&resources());
    std::fs::create_dir_all(&broken_platform).unwrap();
    assert!(
        error_of(service_at(dir.path(), &broken)).contains("Cannot read the system definitions")
    );
    std::fs::write(
        broken_platform.join("systems.json"),
        "{\"systems\": [{\"id\": \"x\"}]}",
    )
    .unwrap();
    assert!(error_of(service_at(dir.path(), &broken)).contains("systems.json is malformed"));
    std::fs::copy(
        bundled.join("systems.json"),
        broken_platform.join("systems.json"),
    )
    .unwrap();
    assert!(
        error_of(service_at(dir.path(), &broken)).contains("Cannot read the emulator find rules")
    );
    std::fs::copy(
        bundled.join("find-rules.json"),
        broken_platform.join("find-rules.json"),
    )
    .unwrap();
    assert!(
        error_of(service_at(dir.path(), &broken)).contains("Cannot read the MAME BIOS/device list")
    );
}

#[tokio::test]
async fn lists_a_command_without_emulator_x_as_available_when_its_program_is_found_as_a_launch_would(
) {
    let dir = TempDir::new("playout-emulation-");
    let resources_dir = dir.path().join("bare");
    let platform = platform_dir(&resources_dir);
    std::fs::create_dir_all(&platform).unwrap();
    let mut rules: Value = serde_json::from_str(
        &std::fs::read_to_string(platform_dir(&resources()).join("find-rules.json")).unwrap(),
    )
    .unwrap();
    // Only cmd.exe's rule: the test looks for no emulator on this PC.
    let kept: Vec<Value> = rules["emulators"]
        .as_array()
        .expect("emulators")
        .iter()
        .filter(|e| e["id"] == "OS-SHELL")
        .cloned()
        .collect();
    rules["emulators"] = Value::Array(kept);
    std::fs::write(platform.join("find-rules.json"), rules.to_string()).unwrap();
    std::fs::copy(
        resources().join("mame-assets.json"),
        resources_dir.join("mame-assets.json"),
    )
    .unwrap();
    // PlayOut's own folder is searched before PATH: here the folder of the running program (the TS used node's).
    let program = host().exe_path();
    let program_name = program
        .file_name()
        .expect("the program has a name")
        .to_string_lossy()
        .into_owned();
    let system = json!({
        "id": "scripts",
        "name": "Scripts",
        "extensions": [".js"],
        "platformKey": "pc",
        "emulators": [
            { "id": "bare-name", "label": "By name", "command": format!("%HIDEWINDOW% {program_name} %ROM%") },
            { "id": "bare-path", "label": "By path", "command": format!("\"{}\" %ROM%", program.display()) },
            { "id": "bare-missing", "label": "Missing", "command": "playout-no-such-program %ROM%" },
            { "id": "placeholder", "label": "Placeholder", "command": "PLACEHOLDER %ROM%" },
            { "id": "unknown-emulator", "label": "Unknown", "command": "%EMULATOR_NOPE% %ROM%" }
        ]
    });
    std::fs::write(
        platform.join("systems.json"),
        json!({ "systems": [system] }).to_string(),
    )
    .unwrap();
    let bare = service_at(dir.path(), &resources_dir).expect("the service is created");
    let infos = bare
        .system_infos(&IndexMap::from([("scripts".to_string(), 2)]))
        .await;
    let info = infos.first().expect("one system");
    assert_eq!(info.game_count, 2);
    assert_eq!(info.available_emulators, vec!["bare-name", "bare-path"]);
}

#[tokio::test]
async fn scans_nothing_without_a_rom_root_and_scans_a_temp_root_otherwise() {
    let dir = TempDir::new("playout-emulation-");
    let service = service(dir.path());
    let settings = default_settings();
    let progress: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
    let context = |settings: Settings| -> ScanContext {
        let progress = progress.clone();
        ScanContext {
            settings,
            log: Logger::silent(),
            resources_dir: resources(),
            progress: Arc::new(move |found: usize, _message: Option<&str>| {
                progress.lock().push(found)
            }),
        }
    };
    let nothing = service.scan_roms(&context(settings.clone())).await;
    assert!(nothing.games.is_empty());
    assert!(nothing.unknown_folders.is_empty());

    let roms_root = dir.path().join("ROMs");
    std::fs::create_dir_all(roms_root.join("n64")).unwrap();
    std::fs::create_dir_all(roms_root.join("mystery")).unwrap();
    std::fs::write(roms_root.join("n64").join("Mario Kart 64 (USA).z64"), "rom").unwrap();
    let mut scoped = settings.clone();
    scoped.library.roms_root = Some(roms_root.to_string_lossy().into_owned());
    let result = service.scan_roms(&context(scoped)).await;
    assert_eq!(result.unknown_folders, vec!["mystery"]);
    assert_eq!(
        result
            .games
            .iter()
            .map(|g| g.external_id.as_str())
            .collect::<Vec<_>>(),
        vec!["n64/Mario Kart 64 (USA).z64"]
    );
    assert!(!progress.lock().is_empty());
}

#[tokio::test]
async fn rejects_launches_for_unknown_systems_without_touching_the_find_rules() {
    let dir = TempDir::new("playout-emulation-");
    let service = service(dir.path());
    let game: Game = serde_json::from_value(json!({
        "id": "rom:nope:1",
        "source": "rom",
        "externalId": "nope/x.bin",
        "platformId": "nope",
        "title": "x",
        "sortTitle": "x",
        "installed": true,
        "romPath": "C:\\nope\\x.bin",
        "launch": { "kind": "emulator", "systemId": "nope", "romPath": "C:\\nope\\x.bin" },
        "tracking": { "mode": "spawned" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    }))
    .expect("a valid game record");
    let result = service.resolve_launch(&game, None).await;
    let error = result.expect_err("an unknown system does not launch");
    assert_eq!(error.kind, LaunchErrorKind::Failed);
    assert!(
        error.message.contains("Unknown system 'nope'"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn imports_nothing_from_an_es_de_home_that_does_not_exist() {
    let dir = TempDir::new("playout-emulation-");
    let mut scoped_settings = default_settings();
    scoped_settings.library.esde_home = Some(
        dir.path()
            .join("no-esde-here")
            .to_string_lossy()
            .into_owned(),
    );
    let scoped = create_emulation_service(EmulationServiceDeps {
        settings: settings_store(dir.path(), Some(scoped_settings)),
        resources_dir: resources(),
        log: Logger::silent(),
        managed: None,
    })
    .expect("the bundled data loads");
    let result = scoped.import_esde(&[]).await;
    assert!(result.updates.is_empty());
    // Auto-detection falls back to %USERPROFILE%\ES-DE, which this machine may or may not have.
    assert!(result
        .esde_home
        .as_deref()
        .is_none_or(|home| home.ends_with("ES-DE")));
}

// describe('scripts/build-systems.mjs') > 'regenerates exactly the committed systems.json, find-rules.json and
// mame-assets.json' tests the generator, which is crates/xtask/src/build_systems.rs here: its test is in
// crates/xtask/src/build_systems_tests.rs.
