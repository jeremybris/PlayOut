//! The real thing: downloads the 14 emulators and 7-Zip from their official hosts (RPCS3 from the user's Google
//! Drive), unpacks and configures them in PLAYOUT_E2E_DIR (a scratch folder), runs MAME once (-createconfig), then
//! checks every emulator's portable mode and folder links. Skipped unless PLAYOUT_E2E_DIR is set; the Visual C++ /
//! DirectX installers are never run here.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt;
use playout_shared::types::{EmulatorSetupItemState, EmulatorSetupProgress};
use regex::Regex;
use serde_json::Value;

use super::catalog::EMULATOR_CATALOG;
use super::service::{create_emulator_setup_service, EmulatorSetupDeps, EmulatorSetupModules};
use crate::logger::create_logger;
use crate::store::settings_store::SettingsStore;

fn same(a: &Path, b: &Path) -> bool {
    let real = |p: &Path| {
        std::fs::canonicalize(p)
            .unwrap()
            .to_string_lossy()
            .to_lowercase()
    };
    real(a) == real(b)
}

fn join(base: &Path, parts: &[&str]) -> PathBuf {
    parts
        .iter()
        .fold(base.to_path_buf(), |p, part| p.join(part))
}

fn read_utf8(file: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(file).unwrap()).into_owned()
}

/// A file as 'latin1' text; '' when it does not exist.
fn text(file: &Path) -> String {
    match std::fs::read(file) {
        Ok(bytes) => bytes.iter().map(|b| *b as char).collect(),
        Err(_) => String::new(),
    }
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap()
}

// PORT-NOTE: `it(..., { timeout: 60 * 60 * 1000 })`: a Rust test has no time limit. The settings were an in-memory
// object in TypeScript; here they are a `SettingsStore` on a settings.json in the scratch folder's userData. The
// logger printed to the console there; this one is the app's ("emulator-setup-e2e" scope).
#[tokio::test]
async fn installs_and_configures_every_emulator() {
    let Some(root) = std::env::var_os("PLAYOUT_E2E_DIR").filter(|v| !v.is_empty()) else {
        // `describe.skipIf(!ROOT)`.
        return;
    };
    let root = PathBuf::from(root);
    let exe_dir = root.join("app");
    let user_data = root.join("userData");
    let d = user_data.join("Emulation");
    std::fs::create_dir_all(&exe_dir).unwrap();
    std::fs::create_dir_all(d.join("bios")).unwrap();
    let settings = Arc::new(SettingsStore::new(user_data.join("settings.json")));
    let service = create_emulator_setup_service(EmulatorSetupDeps {
        settings: settings.clone(),
        user_data: user_data.clone(),
        exe_dir: exe_dir.clone(),
        previous_exe_dirs: None,
        emit: Arc::new(|p: EmulatorSetupProgress| {
            if p.total != 0 {
                println!(
                    "progress {} {}/{} {}",
                    p.stage.map_or("undefined", |s| s.as_str()),
                    p.done,
                    p.total,
                    p.current.map(|c| c.join(", ")).unwrap_or_default()
                );
            }
        }),
        log: create_logger("emulator-setup-e2e"),
        on_installed: None,
        on_ps3_games_moved: None,
        is_game_running: None,
        pcsx2_roms: None,
        catalog: None,
        fetch: None,
        run: None,
        run_elevated: None,
        read_registry: None,
        modules: Some(EmulatorSetupModules {
            runtimes_missing: Some(Arc::new(|_needs, _deps| async { Vec::new() }.boxed())),
            ensure_runtimes: Some(Arc::new(|_needs, _deps| async { Vec::new() }.boxed())),
            ..Default::default()
        }),
        concurrency: None,
        presets: None,
        presets_version: None,
        configure_version_of: None,
        start_hidden: None,
        refresh_ryujinx_controllers: None,
        before_launch_timeout_ms: None,
        sleep: None,
        debounce_ms: None,
        progress_interval_ms: None,
        now: None,
        program_files_dirs: None,
        is_pid_alive: None,
        prewarm_delay_ms: None,
        prewarm_scan_timeout_ms: None,
        restore_check_ms: None,
    });
    let status = service.setup(None).await;
    println!("{}", serde_json::to_string_pretty(&status).unwrap());
    let e = |folder: &str| -> PathBuf { exe_dir.join("Emulators").join(folder) };
    for spec in EMULATOR_CATALOG.iter() {
        assert!(
            e(&spec.folder).join(&spec.exe).exists(),
            "{} exe",
            spec.name
        );
    }

    assert!(e("DuckStation").join("portable.txt").exists());
    assert!(same(&e("DuckStation").join("bios"), &d.join("bios")));
    assert!(e("PCSX2").join("portable.txt").exists());
    assert!(same(&e("PCSX2").join("bios"), &d.join("bios")));
    assert!(read_utf8(&join(&e("RPCS3"), &["config", "vfs.yml"])).contains("/dev_hdd0/:"));
    assert!(e("Dolphin").join("portable.txt").exists());
    assert!(
        read_utf8(&join(&e("Dolphin"), &["User", "Config", "Dolphin.ini"])).contains("ISOPath0")
    );
    assert!(!e("PPSSPP").join("installed.txt").exists());
    assert!(join(&e("PPSSPP"), &["memstick", "PSP", "SYSTEM", "ppsspp.ini"]).exists());
    assert!(read_utf8(&e("Flycast").join("emu.cfg")).contains("Dreamcast.BiosPath"));
    assert!(same(
        &join(&e("Azahar"), &["user", "sysdata"]),
        &join(&d, &["bios", "azahar", "keys"])
    ));
    assert!(read_utf8(&e("melonDS").join("melonDS.toml")).contains("[Instance0]"));
    assert!(!e("melonDS").join("portable").exists());
    assert!(e("mGBA").join("portable.ini").exists());
    assert!(read_utf8(&e("mGBA").join("config.ini")).contains("savegamePath"));
    assert!(e("Model2").join("EMULATOR.INI").exists());
    assert!(e("Ryujinx").join("portable").exists());
    assert!(read_utf8(&e("ScummVM").join("scummvm.ini")).contains("savepath="));
    let mame_ini = read_utf8(&e("MAME").join("mame.ini"));
    println!("mame.ini lines: {}", mame_ini.split('\n').count());
    assert!(re(r"(?m)^rompath\s+").is_match(&mame_ini));
    assert!(!e("MAME").join("mame.sym").exists());
    assert!(read_utf8(&e("RetroArch").join("retroarch.cfg")).contains("system_directory"));
    let cores = std::fs::read_dir(e("RetroArch").join("cores"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .ends_with("_libretro.dll")
        })
        .count();
    println!("RetroArch cores: {cores}");
    assert!(cores > 50);
    assert!(status
        .items
        .iter()
        .all(|i| i.state == EmulatorSetupItemState::Installed));

    // Fullscreen and controllers (presets): each emulator's own file, as written after setup.
    let duck = text(&e("DuckStation").join("settings.ini"));
    assert!(re(r"StartFullscreen = true").is_match(&duck));
    assert!(re(r"SDL-0/DPadUp").is_match(&duck));
    assert!(re(r"Keyboard/UpArrow").is_match(&duck));
    let pcsx2 = text(&join(&e("PCSX2"), &["inis", "PCSX2.ini"]));
    println!("PCSX2.ini lines: {}", pcsx2.split('\n').count());
    assert!(re(r"SettingsVersion = 1").is_match(&pcsx2));
    assert!(re(r"StartFullscreen = true").is_match(&pcsx2));
    assert!(re(r"SDL-0/").is_match(&pcsx2));
    // RPCS3 comes from the user's preconfigured Google Drive folder: its own settings, no presets.
    assert!(e("RPCS3").join(".playout-drive.json").exists());
    assert!(join(&e("RPCS3"), &["dev_flash", "vsh", "module", "vsh.self"]).exists());
    let ryujinx: Value =
        serde_json::from_str(&text(&join(&e("Ryujinx"), &["portable", "Config.json"]))).unwrap();
    println!(
        "Ryujinx config v{}, inputs: {}",
        ryujinx["version"],
        ryujinx["input_config"]
            .as_array()
            .map(|inputs| inputs
                .iter()
                .map(|i| i["backend"].as_str().unwrap_or_default().to_string())
                .collect::<Vec<_>>()
                .join(", "))
            .unwrap_or_default()
    );
    assert_eq!(ryujinx["start_fullscreen"], Value::Bool(true));
    assert!(!e("Ryujinx").join("Config.json").exists());
    assert!(
        text(&join(&e("Dolphin"), &["User", "Config", "GCPadNew.ini"]))
            .contains("XInput/0/Gamepad")
    );
    assert!(re(r"Fullscreen = True").is_match(&text(&join(
        &e("Dolphin"),
        &["User", "Config", "Dolphin.ini"]
    ))));
    assert!(re(r"FullScreen = True").is_match(&text(&join(
        &e("PPSSPP"),
        &["memstick", "PSP", "SYSTEM", "ppsspp.ini"]
    ))));
    assert!(
        re(r#"video_fullscreen = "true""#).is_match(&text(&e("RetroArch").join("retroarch.cfg")))
    );
    assert!(re(r"fullscreen=true").is_match(&text(&e("ScummVM").join("scummvm.ini"))));
    assert!(re(r"fullscreen=1").is_match(&text(&e("mGBA").join("config.ini"))));
    let interesting =
        re(r"(?i)fullscreen|full_screen|autofull|xinput|joystick|window\s|button_a|^Joy");
    for (name, file) in [
        (
            "Azahar",
            join(&e("Azahar"), &["user", "config", "qt-config.ini"]),
        ),
        ("melonDS", e("melonDS").join("melonDS.toml")),
        ("Flycast", e("Flycast").join("emu.cfg")),
        ("Model 2", e("Model2").join("EMULATOR.INI")),
        ("MAME", e("MAME").join("mame.ini")),
    ] {
        println!(
            "{name}: {}",
            text(&file)
                .split('\n')
                .map(|l| l.strip_suffix('\r').unwrap_or(l))
                .filter(|l| interesting.is_match(l))
                .collect::<Vec<_>>()
                .join(" | ")
        );
    }
    let manifest: Value = serde_json::from_str(&text(&join(
        &exe_dir,
        &["Emulators", ".playout", "emulators.json"],
    )))
    .unwrap();
    let mut applied: Vec<String> = manifest["presets"]
        .as_object()
        .map(|presets| presets.keys().cloned().collect())
        .unwrap_or_default();
    applied.sort();
    println!("presets applied: {}", applied.join(", "));
    println!(
        "notices: {}",
        serde_json::to_string(&service.status().await.notices).unwrap()
    );
    service.dispose().await;
}
