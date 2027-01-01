// Port of src/main/emulator-setup/real-update.e2e.test.ts.
//
// The real thing for Update all emulators: installs melonDS and Flycast (zips: no 7-Zip, nothing run) from their
// stable releases into PLAYOUT_E2E_DIR, then updates them to their nightly / dev builds from the live feeds, and
// checks the user's settings stayed. Skipped unless PLAYOUT_E2E_DIR is set. No downloaded program is ever started
// (only tasklist runs).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt;
use indexmap::IndexMap;
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    EmulatorSetupItemState, EmulatorSetupProgress, EmulatorUpdateItemResult,
};

use super::catalog::EMULATOR_CATALOG;
use super::run::run_process;
use super::runtimes::{EnsureRuntimesFn, RuntimesMissingFn};
use super::service::{create_emulator_setup_service, EmulatorSetupDeps, EmulatorSetupModules};
use super::service_tests::PlainSettings;
use super::types::Runner;
use crate::logger::create_logger;

fn only_tasklist() -> Runner {
    Arc::new(|file, args, options| {
        if file != "tasklist" {
            let file = file.to_string();
            return async move { Err(anyhow::anyhow!("refusing to run {file} in this test")) }
                .boxed();
        }
        run_process(file, args, options)
    })
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[tokio::test]
async fn updates_melon_ds_and_flycast_keeping_their_settings() {
    // describe.skipIf(!ROOT)
    let Some(root) = std::env::var_os("PLAYOUT_E2E_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    else {
        return;
    };
    let work = async {
        let exe_dir = root.join("app");
        let user_data = root.join("userData");
        tokio::fs::create_dir_all(&exe_dir).await.unwrap();
        tokio::fs::create_dir_all(user_data.join("Emulation").join("bios"))
            .await
            .unwrap();
        let settings = PlainSettings::new(default_settings());
        let runtimes_missing: RuntimesMissingFn =
            Arc::new(|_needs, _deps| async { Vec::new() }.boxed());
        let ensure_runtimes: EnsureRuntimesFn =
            Arc::new(|_needs, _deps| async { Vec::new() }.boxed());
        let service = create_emulator_setup_service(EmulatorSetupDeps {
            settings,
            user_data,
            exe_dir: exe_dir.clone(),
            previous_exe_dirs: None,
            emit: Arc::new(|p: EmulatorSetupProgress| {
                if p.total != 0 {
                    println!(
                        "progress {} {}/{} {}",
                        p.stage.map(|s| s.as_str().to_string()).unwrap_or_default(),
                        p.done,
                        p.total,
                        p.current.map(|c| c.join(", ")).unwrap_or_default()
                    );
                }
            }),
            log: create_logger("e2e"),
            on_installed: None,
            on_ps3_games_moved: None,
            is_game_running: None,
            pcsx2_roms: None,
            catalog: Some(
                EMULATOR_CATALOG
                    .iter()
                    .filter(|s| s.id == "MELONDS" || s.id == "FLYCAST")
                    .cloned()
                    .collect(),
            ),
            fetch: None,
            run: Some(only_tasklist()),
            run_elevated: None,
            read_registry: None,
            modules: Some(EmulatorSetupModules {
                runtimes_missing: Some(runtimes_missing),
                ensure_runtimes: Some(ensure_runtimes),
                ..Default::default()
            }),
            concurrency: None,
            presets: Some(IndexMap::new()),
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
        let installed = service.setup(None).await;
        let e = |folder: &str| exe_dir.join("Emulators").join(folder);
        assert!(installed
            .items
            .iter()
            .all(|i| i.state == EmulatorSetupItemState::Installed));
        let stable: IndexMap<String, Option<String>> = installed
            .items
            .iter()
            .map(|i| (i.id.clone(), i.version.clone()))
            .collect();
        let toml = e("melonDS").join("melonDS.toml");
        {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&toml)
                .unwrap();
            file.write_all(b"\n# my own setting\n").unwrap();
        }
        let toml_before = read(&toml);
        let cfg_before = read(e("Flycast").join("emu.cfg"));
        let exe_before = std::fs::metadata(e("melonDS").join("melonDS.exe"))
            .unwrap()
            .len();

        let after = service.update().await;
        let last_update = after.last_update.clone().expect("lastUpdate");
        println!("{}", serde_json::to_string_pretty(&last_update).unwrap());
        for item in &last_update.items {
            assert_eq!(
                item.result,
                EmulatorUpdateItemResult::Updated,
                "{}: {}",
                item.name,
                item.error.clone().unwrap_or_default()
            );
            assert_ne!(item.to, stable.get(&item.id).cloned().flatten());
        }
        assert_eq!(
            after
                .items
                .iter()
                .find(|i| i.id == "MELONDS")
                .and_then(|i| i.channel.clone())
                .as_deref(),
            Some("nightly")
        );
        assert!(read(&toml).contains("# my own setting"));
        // `.length` is in UTF-16 units.
        assert!(
            read(&toml).encode_utf16().count()
                >= toml_before.encode_utf16().count().saturating_sub(1)
        );
        assert!(read(e("Flycast").join("emu.cfg")).contains("Dreamcast.BiosPath"));
        assert!(cfg_before.contains("Dreamcast.BiosPath"));
        println!(
            "melonDS.exe {exe_before} -> {} bytes",
            std::fs::metadata(e("melonDS").join("melonDS.exe"))
                .unwrap()
                .len()
        );
        assert!(
            tokio::fs::metadata(e(".playout").join("update-backup").join("melonDS"))
                .await
                .is_err()
        );

        // A second press finds nothing newer.
        let again = service.update().await;
        assert_eq!(
            again
                .last_update
                .expect("lastUpdate")
                .items
                .iter()
                .map(|i| i.result)
                .collect::<Vec<_>>(),
            vec![
                EmulatorUpdateItemResult::Current,
                EmulatorUpdateItemResult::Current
            ]
        );
        service.dispose().await;
    };
    // { timeout: 20 * 60 * 1000 }
    tokio::time::timeout(std::time::Duration::from_secs(20 * 60), work)
        .await
        .expect("the test took longer than 20 minutes");
}
